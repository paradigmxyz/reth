//! Implementation of the [`jsonrpsee`] generated [`EthApiServer`](crate::EthApi) trait
//! Handles RPC requests for the `eth_` namespace.

use std::{sync::Arc, time::Duration};

use super::pubsub::{SharedFeed, PER_BLOCK_FEED_CAPACITY};
use crate::{eth::helpers::types::EthRpcConverter, EthApiBuilder};
use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumberOrTag;
use alloy_network::Ethereum;
use alloy_primitives::{Bytes, U256};
use alloy_rpc_client::RpcClient;
use derive_more::Deref;
use reth_chain_state::CanonStateNotification;
use reth_chainspec::{ChainSpec, ChainSpecProvider};
use reth_evm_ethereum::EthEvmConfig;
use reth_network_api::noop::NoopNetwork;
use reth_rpc_convert::{RpcConvert, RpcConverter};
use reth_rpc_eth_api::{
    helpers::{pending_block::PendingEnvBuilder, spec::SignersForRpc, SpawnBlocking},
    node::{RpcNodeCoreAdapter, RpcNodeCoreExt},
    EthApiTypes, RpcNodeCore,
};
use reth_rpc_eth_types::{
    builder::config::PendingBlockKind, receipt::EthReceiptConverter, EthApiError, EthApiSettings,
    EthStateCache, FeeHistoryCache, GasPriceOracle, PendingBlock,
};
use reth_storage_api::{noop::NoopProvider, BlockReaderIdExt, ProviderHeader};
use reth_tasks::{
    pool::{BlockingTaskGuard, BlockingTaskPool},
    Runtime,
};
use reth_transaction_pool::{
    blobstore::BlobSidecarConverter, noop::NoopTransactionPool, AddedTransactionOutcome,
    BatchTxProcessor, BatchTxSender, TransactionPool,
};
use tokio::sync::{broadcast, Mutex, Semaphore};

const DEFAULT_BROADCAST_CAPACITY: usize = 2000;

/// `Eth` API implementation.
///
/// This type provides the functionality for handling `eth_` related requests.
/// These are implemented two-fold: Core functionality is implemented as
/// [`EthApiSpec`](reth_rpc_eth_api::helpers::EthApiSpec) trait. Additionally, the required server
/// implementations (e.g. [`EthApiServer`](reth_rpc_eth_api::EthApiServer)) are implemented
/// separately in submodules. The rpc handler implementation can then delegate to the main impls.
/// This way [`EthApi`] is not limited to [`jsonrpsee`] and can be used standalone or in other
/// network handlers (for example ipc).
///
/// ## Trait requirements
///
/// While this type requires various unrestricted generic components, trait bounds are enforced when
/// additional traits are implemented for this type.
#[derive(Deref)]
pub struct EthApi<N: RpcNodeCore, Rpc: RpcConvert> {
    /// All nested fields bundled together.
    #[deref]
    pub(super) inner: Arc<EthApiInner<N, Rpc>>,
}

impl<N, Rpc> Clone for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl
    EthApi<
        RpcNodeCoreAdapter<NoopProvider, NoopTransactionPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    >
{
    /// Convenience fn to obtain a new [`EthApiBuilder`] instance with mandatory components.
    ///
    /// Creating an [`EthApi`] requires a few mandatory components:
    ///  - provider: The type responsible for fetching requested data from disk.
    ///  - transaction pool: To interact with the pool, submitting new transactions (e.g.
    ///    `eth_sendRawTransactions`).
    ///  - network: required to handle requests related to network state (e.g. `eth_syncing`).
    ///  - evm config: Knows how create a new EVM instance to transact,estimate,call,trace.
    ///
    /// # Create an instance with noop ethereum implementations
    ///
    /// ```no_run
    /// use alloy_network::Ethereum;
    /// use reth_evm_ethereum::EthEvmConfig;
    /// use reth_network_api::noop::NoopNetwork;
    /// use reth_provider::noop::NoopProvider;
    /// use reth_rpc::EthApi;
    /// use reth_transaction_pool::noop::NoopTransactionPool;
    /// let eth_api = EthApi::builder(
    ///     NoopProvider::default(),
    ///     NoopTransactionPool::default(),
    ///     NoopNetwork::default(),
    ///     EthEvmConfig::mainnet(),
    /// )
    /// .build();
    /// ```
    #[expect(clippy::type_complexity)]
    pub fn builder<Provider, Pool, Network, EvmConfig, ChainSpec>(
        provider: Provider,
        pool: Pool,
        network: Network,
        evm_config: EvmConfig,
    ) -> EthApiBuilder<
        RpcNodeCoreAdapter<Provider, Pool, Network, EvmConfig>,
        RpcConverter<Ethereum, EvmConfig, EthReceiptConverter<ChainSpec>>,
    >
    where
        RpcNodeCoreAdapter<Provider, Pool, Network, EvmConfig>:
            RpcNodeCore<Provider: ChainSpecProvider<ChainSpec = ChainSpec>, Evm = EvmConfig>,
    {
        EthApiBuilder::new(provider, pool, network, evm_config)
    }
}

impl<N, Rpc> EthApiTypes for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Error = EthApiError>,
{
    type Error = EthApiError;
    type NetworkTypes = Rpc::Network;
    type RpcConvert = Rpc;

    fn eth_api_settings(&self) -> &EthApiSettings {
        self.inner.eth_api_settings()
    }

    fn converter(&self) -> &Self::RpcConvert {
        &self.converter
    }
}

impl<N, Rpc> RpcNodeCore for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    type Primitives = N::Primitives;
    type Provider = N::Provider;
    type Pool = N::Pool;
    type Evm = N::Evm;
    type Network = N::Network;

    fn pool(&self) -> &Self::Pool {
        self.inner.pool()
    }

    fn evm_config(&self) -> &Self::Evm {
        self.inner.evm_config()
    }

    fn network(&self) -> &Self::Network {
        self.inner.network()
    }

    fn provider(&self) -> &Self::Provider {
        self.inner.provider()
    }
}

impl<N, Rpc> RpcNodeCoreExt for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    #[inline]
    fn cache(&self) -> &EthStateCache<N::Primitives> {
        self.inner.cache()
    }
}

impl<N, Rpc> std::fmt::Debug for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EthApi").finish_non_exhaustive()
    }
}

impl<N, Rpc> SpawnBlocking for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Error = EthApiError>,
{
    #[inline]
    fn io_task_spawner(&self) -> &Runtime {
        self.inner.task_spawner()
    }

    #[inline]
    fn tracing_task_pool(&self) -> &BlockingTaskPool {
        self.inner.blocking_task_pool()
    }

    #[inline]
    fn tracing_task_guard(&self) -> &BlockingTaskGuard {
        self.inner.blocking_task_guard()
    }

    #[inline]
    fn blocking_io_task_guard(&self) -> &std::sync::Arc<tokio::sync::Semaphore> {
        self.inner.blocking_io_request_semaphore()
    }
}

/// Container type `EthApi`
#[expect(missing_debug_implementations)]
pub struct EthApiInner<N: RpcNodeCore, Rpc: RpcConvert> {
    /// The components of the node.
    components: N,
    /// All configured Signers
    signers: SignersForRpc<N::Provider, Rpc::Network>,
    /// The async cache frontend for eth related data
    eth_cache: EthStateCache<N::Primitives>,
    /// The async gas oracle frontend for gas price suggestions
    gas_oracle: GasPriceOracle<N::Provider>,
    /// Settings shared by the `eth` RPC helpers.
    settings: EthApiSettings,
    /// The block number at which the node started
    starting_block: U256,
    /// The type that can spawn tasks which would otherwise block.
    task_spawner: Runtime,
    /// Cached pending block if any
    pending_block: Mutex<Option<PendingBlock<N::Primitives>>>,
    /// A pool dedicated to CPU heavy blocking tasks.
    blocking_task_pool: BlockingTaskPool,
    /// Cache for block fees history
    fee_history_cache: FeeHistoryCache<ProviderHeader<N::Provider>>,

    /// Guard for getproof calls
    blocking_task_guard: BlockingTaskGuard,

    /// Semaphore to limit concurrent blocking IO requests (`eth_call`, `eth_estimateGas`, etc.)
    blocking_io_request_semaphore: Arc<Semaphore>,

    /// Transaction broadcast channel
    raw_tx_sender: broadcast::Sender<Bytes>,

    /// Raw transaction forwarder
    raw_tx_forwarder: Option<RpcClient>,

    /// Converter for RPC types.
    converter: Rpc,

    /// Builder for pending block environment.
    next_env_builder: Box<dyn PendingEnvBuilder<N::Evm>>,

    /// Transaction batch sender for batching tx insertions
    tx_batch_sender: BatchTxSender<<N::Pool as TransactionPool>::Transaction>,

    /// Blob sidecar converter
    blob_sidecar_converter: BlobSidecarConverter,

    /// RPC listeners share one upstream canonical state subscription.
    pub(super) canonical_state_feed: SharedFeed<CanonStateNotification<N::Primitives>>,
}

impl<N, Rpc> EthApiInner<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    /// Creates a new, shareable instance using the default tokio task spawner.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        components: N,
        eth_cache: EthStateCache<N::Primitives>,
        gas_oracle: GasPriceOracle<N::Provider>,
        settings: EthApiSettings,
        blocking_task_pool: BlockingTaskPool,
        fee_history_cache: FeeHistoryCache<ProviderHeader<N::Provider>>,
        task_spawner: Runtime,
        converter: Rpc,
        next_env: impl PendingEnvBuilder<N::Evm>,
        raw_tx_forwarder: Option<RpcClient>,
    ) -> Self {
        let signers = parking_lot::RwLock::new(Default::default());
        // get the block number of the latest block
        let starting_block = U256::from(
            components
                .provider()
                .header_by_number_or_tag(BlockNumberOrTag::Latest)
                .ok()
                .flatten()
                .map(|header| header.number())
                .unwrap_or_default(),
        );

        let (raw_tx_sender, _) = broadcast::channel(DEFAULT_BROADCAST_CAPACITY);

        // Create tx pool insertion batcher
        let (processor, tx_batch_sender) = BatchTxProcessor::new(
            components.pool().clone(),
            settings.max_batch_size,
            settings.tx_admission_limits,
        );
        task_spawner.spawn_critical_task("tx-batcher", processor);

        Self {
            components,
            signers,
            eth_cache,
            gas_oracle,
            starting_block,
            task_spawner,
            pending_block: Default::default(),
            blocking_task_pool,
            fee_history_cache,
            blocking_task_guard: BlockingTaskGuard::new(settings.proof_permits),
            blocking_io_request_semaphore: Arc::new(Semaphore::new(
                settings.max_blocking_io_requests,
            )),
            settings,
            raw_tx_sender,
            raw_tx_forwarder,
            converter,
            next_env_builder: Box::new(next_env),
            tx_batch_sender,
            blob_sidecar_converter: BlobSidecarConverter::new(),
            canonical_state_feed: SharedFeed::new(PER_BLOCK_FEED_CAPACITY),
        }
    }
}

impl<N, Rpc> EthApiInner<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert,
{
    /// Returns a handle to data on disk.
    #[inline]
    pub fn provider(&self) -> &N::Provider {
        self.components.provider()
    }

    /// Returns a handle to the transaction response builder.
    #[inline]
    pub const fn converter(&self) -> &Rpc {
        &self.converter
    }

    /// Returns a handle to data in memory.
    #[inline]
    pub const fn cache(&self) -> &EthStateCache<N::Primitives> {
        &self.eth_cache
    }

    /// Returns a handle to the pending block.
    #[inline]
    pub const fn pending_block(&self) -> &Mutex<Option<PendingBlock<N::Primitives>>> {
        &self.pending_block
    }

    /// Returns a type that knows how to build a [`reth_evm::ConfigureEvm::NextBlockEnvCtx`] for a
    /// pending block.
    #[inline]
    pub const fn pending_env_builder(&self) -> &dyn PendingEnvBuilder<N::Evm> {
        &*self.next_env_builder
    }

    /// Returns a handle to the task spawner.
    #[inline]
    pub const fn task_spawner(&self) -> &Runtime {
        &self.task_spawner
    }

    /// Returns a handle to the blocking thread pool.
    ///
    /// This is intended for tasks that are CPU bound.
    #[inline]
    pub const fn blocking_task_pool(&self) -> &BlockingTaskPool {
        &self.blocking_task_pool
    }

    /// Returns a handle to the EVM config.
    #[inline]
    pub fn evm_config(&self) -> &N::Evm {
        self.components.evm_config()
    }

    /// Returns a handle to the transaction pool.
    #[inline]
    pub fn pool(&self) -> &N::Pool {
        self.components.pool()
    }

    /// Returns the settings shared by the `eth` RPC helpers.
    #[inline]
    pub const fn eth_api_settings(&self) -> &EthApiSettings {
        &self.settings
    }

    /// Returns the gas cap.
    #[inline]
    pub const fn gas_cap(&self) -> u64 {
        self.settings.gas_cap
    }

    /// Returns the `max_simulate_blocks`.
    #[inline]
    pub const fn max_simulate_blocks(&self) -> u64 {
        self.settings.max_simulate_blocks
    }

    /// Returns whether state roots are computed for `eth_simulateV1`.
    #[inline]
    pub const fn compute_state_root_for_eth_simulate(&self) -> bool {
        self.settings.compute_state_root_for_eth_simulate
    }

    /// Returns a handle to the gas oracle.
    #[inline]
    pub const fn gas_oracle(&self) -> &GasPriceOracle<N::Provider> {
        &self.gas_oracle
    }

    /// Returns a handle to the fee history cache.
    #[inline]
    pub const fn fee_history_cache(&self) -> &FeeHistoryCache<ProviderHeader<N::Provider>> {
        &self.fee_history_cache
    }

    /// Returns a handle to the signers.
    #[inline]
    pub const fn signers(&self) -> &SignersForRpc<N::Provider, Rpc::Network> {
        &self.signers
    }

    /// Returns the starting block.
    #[inline]
    pub const fn starting_block(&self) -> U256 {
        self.starting_block
    }

    /// Returns the inner `Network`
    #[inline]
    pub fn network(&self) -> &N::Network {
        self.components.network()
    }

    /// The maximum number of blocks into the past for generating state proofs.
    #[inline]
    pub const fn eth_proof_window(&self) -> u64 {
        self.settings.eth_proof_window
    }

    /// Returns reference to [`BlockingTaskGuard`].
    #[inline]
    pub const fn blocking_task_guard(&self) -> &BlockingTaskGuard {
        &self.blocking_task_guard
    }

    /// Returns [`broadcast::Receiver`] of new raw transactions
    #[inline]
    pub fn subscribe_to_raw_transactions(&self) -> broadcast::Receiver<Bytes> {
        self.raw_tx_sender.subscribe()
    }

    /// Broadcasts raw transaction if there are active subscribers.
    #[inline]
    pub fn broadcast_raw_transaction(&self, raw_tx: Bytes) {
        let _ = self.raw_tx_sender.send(raw_tx);
    }

    /// Returns the transaction batch sender
    #[inline]
    pub const fn tx_batch_sender(
        &self,
    ) -> &BatchTxSender<<N::Pool as TransactionPool>::Transaction> {
        &self.tx_batch_sender
    }

    /// Adds an _unvalidated_ transaction into the pool via the transaction batch sender.
    #[inline]
    pub async fn add_pool_transaction(
        &self,
        origin: reth_transaction_pool::TransactionOrigin,
        transaction: <N::Pool as TransactionPool>::Transaction,
    ) -> Result<AddedTransactionOutcome, EthApiError> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let request = reth_transaction_pool::BatchTxRequest::new(origin, transaction, response_tx);

        self.tx_batch_sender().send(request)?;

        Ok(response_rx.await??)
    }

    /// Returns the pending block kind
    #[inline]
    pub const fn pending_block_kind(&self) -> PendingBlockKind {
        self.settings.pending_block_kind
    }

    /// Returns a handle to the raw transaction forwarder.
    #[inline]
    pub const fn raw_tx_forwarder(&self) -> Option<&RpcClient> {
        self.raw_tx_forwarder.as_ref()
    }

    /// Returns the timeout duration for `send_raw_transaction_sync` RPC method.
    #[inline]
    pub const fn send_raw_transaction_sync_timeout(&self) -> Duration {
        self.settings.send_raw_transaction_sync_timeout
    }

    /// Returns a handle to the blob sidecar converter.
    #[inline]
    pub const fn blob_sidecar_converter(&self) -> &BlobSidecarConverter {
        &self.blob_sidecar_converter
    }

    /// Returns the EVM memory limit.
    #[inline]
    pub const fn evm_memory_limit(&self) -> u64 {
        self.settings.evm_memory_limit
    }

    /// Returns a reference to the blocking IO request semaphore.
    #[inline]
    pub const fn blocking_io_request_semaphore(&self) -> &Arc<Semaphore> {
        &self.blocking_io_request_semaphore
    }

    /// Returns whether to force upcasting EIP-4844 blob sidecars to EIP-7594 format.
    #[inline]
    pub const fn force_blob_sidecar_upcasting(&self) -> bool {
        self.settings.force_blob_sidecar_upcasting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::{
        sim_bundle::{EthSimBundle, EthSimBundleError},
        EthBundle,
    };
    use alloy_consensus::{Block, BlockBody, Header, TxEip1559, TxLegacy, TxType};
    use alloy_eips::{
        eip2718::Encodable2718,
        eip2930::AccessListItem,
        eip4788::{BEACON_ROOTS_ADDRESS, BEACON_ROOTS_CODE},
        eip4844::DATA_GAS_PER_BLOB,
        eip7702::Authorization,
        BlockId, BlockNumberOrTag,
    };
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_network::TransactionBuilder;
    use alloy_primitives::{Address, Bytes, Signature, TxKind, B256, U256, U64};
    use alloy_rpc_types::FeeHistory;
    use alloy_rpc_types_eth::{
        error::EthRpcErrorCode,
        simulate::{SimBlock, SimulatePayload},
        state::{AccountOverride, EvmOverrides, StateOverride},
        AccessList, AccessListItem, AccessListResult, BlockOverrides, Bundle, TransactionRequest,
    };
    use alloy_rpc_types_mev::{
        BundleItem, EthCallBundle, Inclusion, MevSendBundle, ProtocolVersion, SimBundleOverrides,
    };
    use alloy_rpc_types_trace::{parity::TraceType, tracerequest::TraceCallRequest};
    use evm2::{evm::CacheDB, interpreter::opcode::op, AccountInfo};
    use jsonrpsee_types::error::{INTERNAL_ERROR_CODE, INVALID_PARAMS_CODE, SERVER_IS_BUSY_CODE};
    use rand::Rng;
    use reth_chain_state::{CanonStateSubscriptions, CanonicalInMemoryStateWriter};
    use reth_chainspec::{ChainSpec, ChainSpecBuilder, ChainSpecProvider, EthChainSpec, MAINNET};
    use reth_concurrency::_async::time;
    use reth_db_api::{tables, transaction::DbTxMut};
    use reth_db_common::init::{init_genesis, init_genesis_with_settings};
    use reth_ethereum_primitives::{Receipt, TransactionSigned};
    use reth_evm::{ConfigureEvm, EvmEnvFor, TxEnvFor};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_execution_types::Chain;
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::{
        crypto::secp256k1::sign_message, RecoveredBlock, SealedBlock, SealedHeader,
        SignerRecoverable,
    };
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{
            create_test_provider_factory_with_chain_spec,
            create_test_provider_factory_with_in_memory_state_writer, ExtendedAccount,
            MockEthProvider, MockNodeTypesWithDB, NoopProvider,
        },
        BlockWriter, ExecutionOutcome, PruneCheckpointReader, PruneCheckpointWriter,
        StageCheckpointReader, StageCheckpointWriter, StaticFileProviderFactory, StaticFileSegment,
        StaticFileWriter,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode, PruneModes, PruneSegment};
    use reth_rpc_api::MevSimApiServer;
    use reth_rpc_convert::{EthTxEnvError, TryIntoTxEnv};
    use reth_rpc_eth_api::{
        helpers::{
            Call, EthBlocks, EthCall, EthTransactions, GetBlockAccessList, LoadFee,
            LoadPendingBlock, SpawnBlocking,
        },
        node::RpcNodeCoreAdapter,
        EthApiServer,
    };
    use reth_rpc_eth_types::{
        receipt::EthReceiptConverter, simulate::EthSimulateError, EthConfig, EthStateCacheConfig,
        GasPriceOracleConfig, RpcInvalidTransactionError,
    };
    use reth_rpc_server_types::constants::{
        gas_oracle::MAX_REWARD_PERCENTILE_COUNT, DEFAULT_MAX_CALL_MANY_CALLS,
    };
    use reth_storage_api::{
        BalProvider, BlockReaderIdExt, NodePrimitivesProvider, StateProviderFactory,
        StorageSettings, TransactionsProvider,
    };
    use reth_tasks::cancel::{is_cancelled, CancelOnDrop};
    use reth_testing_utils::generators::{
        self, generate_key, random_block, random_receipt, sign_tx_with_key_pair, BlockParams,
    };
    use reth_transaction_pool::{
        test_utils::{testing_pool, MockTransaction, TestPool},
        BatchTxLimits, BatchTxSendError, TransactionOrigin,
    };
    use std::{collections::BTreeMap, time::Duration};

    type FakeEthApi<P = MockEthProvider> = EthApi<
        RpcNodeCoreAdapter<P, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    >;

    fn build_test_eth_api<
        P: BlockReaderIdExt<
                Block = reth_ethereum_primitives::Block,
                Receipt = reth_ethereum_primitives::Receipt,
                Header = alloy_consensus::Header,
                Transaction = reth_ethereum_primitives::TransactionSigned,
            > + ChainSpecProvider<ChainSpec = ChainSpec>
            + StateProviderFactory<Primitives = reth_ethereum_primitives::EthPrimitives>
            + NodePrimitivesProvider<Primitives = reth_ethereum_primitives::EthPrimitives>
            + CanonStateSubscriptions<Primitives = reth_ethereum_primitives::EthPrimitives>
            + StageCheckpointReader
            + PruneCheckpointReader
            + BalProvider
            + Unpin
            + Clone
            + 'static,
    >(
        provider: P,
    ) -> FakeEthApi<P> {
        EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .build()
    }

    fn build_test_eth_api_with_gas_cap(provider: MockEthProvider, gas_cap: u64) -> FakeEthApi {
        EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .gas_cap(gas_cap.into())
        .build()
    }

    #[reth_concurrency::test]
    async fn blocking_task_observes_dropped_request() {
        let api = build_test_eth_api(MockEthProvider::default());
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();

        let (release, wait) = reth_concurrency::sync::mpsc::channel();
        let request = api.spawn_blocking_io(move |_| {
            started_tx.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            cancelled_tx.send(is_cancelled()).unwrap();
            Ok(())
        });
        // drop the request while its blocking task is running
        reth_concurrency::_async::select! {
            _ = request => panic!("blocking task completed before the request was dropped"),
            _ = started_rx => {}
        }

        release.send(()).unwrap();
        assert!(cancelled_rx.await.unwrap());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn pending_block_build_stops_when_cancelled() {
        let provider = MockEthProvider::default();
        let parent =
            Header { gas_limit: 30_000_000, base_fee_per_gas: Some(1), ..Default::default() };
        let parent_hash = B256::random();
        provider.add_header(parent_hash, parent.clone());
        let api = build_test_eth_api(provider);
        api.pool().add_external_transaction(MockTransaction::eip1559()).await.unwrap();

        // dropping the request's handle cancels the build running in its scope
        let request = CancelOnDrop::default();
        let scope = request.clone();
        drop(request);

        let parent = SealedHeader::new(parent, parent_hash);
        let err = scope.scope(|| api.build_block(&parent)).unwrap_err();
        assert!(matches!(err, EthApiError::InternalEthError));
    }

    /// `eth_pendingTransactions` converts and serializes the whole pending subpool, so it runs off
    /// the async workers and still returns the pending transactions.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn pending_transactions_runs_on_blocking_pool() {
        let api = build_test_eth_api(MockEthProvider::default());
        let tx = MockTransaction::eip1559();
        let hash = *reth_transaction_pool::PoolTransaction::hash(&tx);
        api.pool().add_external_transaction(tx).await.unwrap();

        let module = api.into_rpc();
        // Blocking methods are registered as async callbacks that move the work to the blocking
        // pool; inline methods are registered as sync callbacks.
        let callback = module.method("eth_pendingTransactions").unwrap();
        assert_eq!(format!("{callback:?}"), "Async");

        let request = r#"{"jsonrpc":"2.0","id":1,"method":"eth_pendingTransactions","params":[]}"#;
        let (response, _) = module.raw_json_request(request, 1).await.unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        let txs = response["result"].as_array().unwrap();
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0]["hash"], serde_json::to_value(hash).unwrap());
    }

    #[reth_concurrency::test]
    async fn test_transaction_by_sender_and_nonce_without_sender_transaction_returns_none() {
        let provider = MockEthProvider::default();
        let sender = Address::random();
        provider.add_account(sender, ExtendedAccount::new(1, U256::ZERO));

        let block_hash = B256::random();
        provider.add_block(
            block_hash,
            Block {
                header: Header { number: 1, ..Default::default() },
                body: BlockBody::default(),
            },
        );

        let api = build_test_eth_api(provider);
        let transaction =
            EthTransactions::get_transaction_by_sender_and_nonce(&api, sender, 0, false)
                .await
                .expect("existing block without a sender transaction should not be a header error");

        assert!(transaction.is_none());
    }

    #[reth_concurrency::test]
    async fn test_transaction_by_sender_and_nonce_missing_block_returns_error() {
        use reth_rpc_eth_types::EthApiError;

        let provider = MockEthProvider::default();
        let sender = Address::random();
        provider.add_account(sender, ExtendedAccount::new(1, U256::ZERO));
        provider.add_header(B256::random(), Header { number: 1, ..Default::default() });

        let api = build_test_eth_api(provider);
        let error = EthTransactions::get_transaction_by_sender_and_nonce(&api, sender, 0, false)
            .await
            .unwrap_err();

        assert!(matches!(error, EthApiError::HeaderNotFound(id) if id == 1.into()));
    }

    #[reth_concurrency::test]
    async fn test_transaction_by_sender_and_nonce_returns_matching_transaction() {
        let provider = MockEthProvider::default();
        let tx = TransactionSigned::new_unhashed(
            reth_ethereum_primitives::Transaction::Legacy(Default::default()),
            Signature::test_signature(),
        );
        let sender = tx.recover_signer().unwrap();
        provider.add_account(sender, ExtendedAccount::new(1, U256::ZERO));
        let block = Block {
            header: Header { number: 1, ..Default::default() },
            body: BlockBody { transactions: vec![tx], ..Default::default() },
        };
        let block_hash = block.header.hash_slow();
        provider.add_block(block_hash, block);

        let api = build_test_eth_api(provider);
        let transaction =
            EthTransactions::get_transaction_by_sender_and_nonce(&api, sender, 0, false)
                .await
                .unwrap()
                .expect("matching transaction should be returned");

        assert_eq!(transaction.block_hash, Some(block_hash));
        assert_eq!(transaction.block_number, Some(1));
        assert_eq!(transaction.transaction_index, Some(0));
        assert_eq!(transaction.inner.signer(), sender);
    }

    #[reth_concurrency::test]
    async fn test_transaction_by_sender_and_nonce_finds_tx_after_nonzero_genesis() {
        let genesis = Genesis { number: Some(1_000), ..Default::default() };
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().genesis(genesis).build());
        let tx = TransactionSigned::new_unhashed(
            reth_ethereum_primitives::Transaction::Legacy(Default::default()),
            Signature::test_signature(),
        );
        let sender = tx.recover_signer().unwrap();
        provider.add_account(sender, ExtendedAccount::new(1, U256::ZERO));
        let block = Block {
            header: Header { number: 1_001, ..Default::default() },
            body: BlockBody { transactions: vec![tx], ..Default::default() },
        };
        let block_hash = block.header.hash_slow();
        provider.add_block(block_hash, block);

        let api = build_test_eth_api(provider);
        let transaction =
            EthTransactions::get_transaction_by_sender_and_nonce(&api, sender, 0, false)
                .await
                .unwrap()
                .expect("matching transaction should be returned");

        assert_eq!(transaction.block_hash, Some(block_hash));
        assert_eq!(transaction.block_number, Some(1_001));
    }

    #[reth_concurrency::test]
    async fn test_eth_api_settings() {
        use evm2_inspectors::tracing::{TraceLimitBehavior, TraceLimits};
        use reth_rpc_eth_api::{
            helpers::{Call, EthState, EthTransactions, LoadPendingBlock, Trace},
            EthApiTypes,
        };
        use reth_rpc_eth_types::{builder::config::PendingBlockKind, EthApiSettings};
        use std::time::Duration;

        fn settings(api: &impl EthApiTypes) -> &EthApiSettings {
            api.eth_api_settings()
        }

        fn assert_settings(actual: &EthApiSettings, expected: &EthApiSettings) {
            assert_eq!(actual.proof_permits, expected.proof_permits);
            assert_eq!(actual.max_batch_size, expected.max_batch_size);
            assert_eq!(actual.tx_admission_limits, expected.tx_admission_limits);
            assert_eq!(actual.max_blocking_io_requests, expected.max_blocking_io_requests);
            assert_eq!(actual.cache_computed_bals, expected.cache_computed_bals);
            assert_eq!(actual.gas_cap, expected.gas_cap);
            assert_eq!(actual.max_simulate_blocks, expected.max_simulate_blocks);
            assert_eq!(actual.max_trace_bytes, expected.max_trace_bytes);
            assert_eq!(actual.max_response_size, expected.max_response_size);
            assert_eq!(
                actual.compute_state_root_for_eth_simulate,
                expected.compute_state_root_for_eth_simulate
            );
            assert_eq!(actual.eth_proof_window, expected.eth_proof_window);
            assert_eq!(actual.pending_block_kind, expected.pending_block_kind);
            assert_eq!(
                actual.send_raw_transaction_sync_timeout,
                expected.send_raw_transaction_sync_timeout
            );
            assert_eq!(actual.evm_memory_limit, expected.evm_memory_limit);
            assert_eq!(actual.force_blob_sidecar_upcasting, expected.force_blob_sidecar_upcasting);
            assert_eq!(
                actual.sender_recovery_cache.is_some(),
                expected.sender_recovery_cache.is_some()
            );
        }

        let default_api = build_test_eth_api(MockEthProvider::default());
        assert_settings(settings(&default_api), &EthApiSettings::default());

        let expected = EthApiSettings {
            sender_recovery_cache: Some(reth_evm::SenderRecoveryCache::new(16)),
            proof_permits: 3,
            max_batch_size: 5,
            tx_admission_limits: BatchTxLimits { max_transactions: 17, max_size_bytes: 2048 },
            max_blocking_io_requests: 7,
            cache_computed_bals: true,
            gas_cap: 123_456,
            max_simulate_blocks: 7,
            max_trace_bytes: Some(4096),
            max_response_size: Some(8192),
            compute_state_root_for_eth_simulate: true,
            eth_proof_window: 42,
            pending_block_kind: PendingBlockKind::Empty,
            send_raw_transaction_sync_timeout: Duration::from_secs(9),
            evm_memory_limit: 1 << 20,
            force_blob_sidecar_upcasting: true,
        };
        let api = EthApiBuilder::new(
            MockEthProvider::default(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::mainnet(),
        )
        .eth_state_cache_config(reth_rpc_eth_types::EthStateCacheConfig {
            cache_computed_bals: true,
            ..Default::default()
        })
        .sender_recovery_cache(expected.sender_recovery_cache.clone())
        .proof_permits(expected.proof_permits)
        .max_batch_size(expected.max_batch_size)
        .tx_admission_limits(expected.tx_admission_limits)
        .max_blocking_io_requests(expected.max_blocking_io_requests)
        .gas_cap(expected.gas_cap.into())
        .max_simulate_blocks(expected.max_simulate_blocks)
        .max_trace_bytes(expected.max_trace_bytes)
        .max_response_size(expected.max_response_size)
        .compute_state_root_for_eth_simulate(expected.compute_state_root_for_eth_simulate)
        .eth_proof_window(expected.eth_proof_window)
        .pending_block_kind(expected.pending_block_kind)
        .send_raw_transaction_sync_timeout(expected.send_raw_transaction_sync_timeout)
        .evm_memory_limit(expected.evm_memory_limit)
        .force_blob_sidecar_upcasting(expected.force_blob_sidecar_upcasting)
        .build();

        assert_settings(settings(&api), &expected);
        assert_eq!(
            api.inner.blocking_io_request_semaphore().available_permits(),
            expected.max_blocking_io_requests
        );
        assert_eq!(Call::call_gas_limit(&api), expected.gas_cap);
        assert_eq!(Call::max_simulate_blocks(&api), expected.max_simulate_blocks);
        assert_eq!(
            Trace::trace_limits(&api),
            TraceLimits::default()
                .set_max_recorded_bytes(expected.max_trace_bytes)
                .set_behavior(TraceLimitBehavior::Halt)
        );
        assert_eq!(
            Call::compute_state_root_for_eth_simulate(&api),
            expected.compute_state_root_for_eth_simulate
        );
        assert_eq!(Call::evm_memory_limit(&api), expected.evm_memory_limit);
        assert_eq!(EthState::max_proof_window(&api), expected.eth_proof_window);
        assert_eq!(LoadPendingBlock::pending_block_kind(&api), expected.pending_block_kind);
        assert_eq!(
            EthTransactions::send_raw_transaction_sync_timeout(&api),
            expected.send_raw_transaction_sync_timeout
        );
        assert_eq!(api.inner.gas_cap(), expected.gas_cap);
        assert_eq!(api.inner.max_simulate_blocks(), expected.max_simulate_blocks);
        assert_eq!(
            api.inner.compute_state_root_for_eth_simulate(),
            expected.compute_state_root_for_eth_simulate
        );
        assert_eq!(api.inner.eth_proof_window(), expected.eth_proof_window);
        assert_eq!(api.inner.pending_block_kind(), expected.pending_block_kind);
        assert_eq!(
            api.inner.send_raw_transaction_sync_timeout(),
            expected.send_raw_transaction_sync_timeout
        );
        assert_eq!(api.inner.evm_memory_limit(), expected.evm_memory_limit);
        assert_eq!(api.inner.force_blob_sidecar_upcasting(), expected.force_blob_sidecar_upcasting);
        assert!(std::ptr::eq(settings(&api), settings(&api.clone())));
    }

    // Function to prepare the EthApi with mock data
    fn prepare_eth_api(
        newest_block: u64,
        mut oldest_block: Option<B256>,
        block_count: u64,
        mock_provider: MockEthProvider,
    ) -> (FakeEthApi, Vec<u128>, Vec<f64>) {
        let mut rng = generators::rng();

        // Build mock data
        let mut gas_used_ratios = Vec::with_capacity(block_count as usize);
        let mut base_fees_per_gas = Vec::with_capacity(block_count as usize);
        let mut last_header = None;
        let mut parent_hash = B256::default();

        for i in (0..block_count).rev() {
            let hash = rng.random();
            // Note: Generates saner values to avoid invalid overflows later
            let gas_limit = rng.random::<u32>() as u64;
            let base_fee_per_gas: Option<u64> =
                rng.random::<bool>().then(|| rng.random::<u32>() as u64);
            let gas_used = rng.random::<u32>() as u64;

            let header = Header {
                number: newest_block - i,
                gas_limit,
                gas_used,
                base_fee_per_gas,
                parent_hash,
                ..Default::default()
            };
            last_header = Some(header.clone());
            parent_hash = hash;

            const TOTAL_TRANSACTIONS: usize = 100;
            let mut transactions = Vec::with_capacity(TOTAL_TRANSACTIONS);
            for _ in 0..TOTAL_TRANSACTIONS {
                let random_fee: u128 = rng.random();

                if let Some(base_fee_per_gas) = header.base_fee_per_gas {
                    let transaction = TransactionSigned::new_unhashed(
                        reth_ethereum_primitives::Transaction::Eip1559(
                            alloy_consensus::TxEip1559 {
                                max_priority_fee_per_gas: random_fee,
                                max_fee_per_gas: random_fee + base_fee_per_gas as u128,
                                ..Default::default()
                            },
                        ),
                        Signature::test_signature(),
                    );

                    transactions.push(transaction);
                } else {
                    let transaction = TransactionSigned::new_unhashed(
                        reth_ethereum_primitives::Transaction::Legacy(Default::default()),
                        Signature::test_signature(),
                    );

                    transactions.push(transaction);
                }
            }

            mock_provider.add_block(
                hash,
                Block {
                    header: header.clone(),
                    body: BlockBody { transactions, ..Default::default() },
                },
            );
            mock_provider.add_header(hash, header);

            oldest_block.get_or_insert(hash);
            gas_used_ratios.push(gas_used as f64 / gas_limit as f64);
            base_fees_per_gas.push(base_fee_per_gas.map(|fee| fee as u128).unwrap_or_default());
        }

        // Add final base fee (for the next block outside of the request)
        let last_header = last_header.unwrap();
        let spec = mock_provider.chain_spec();
        base_fees_per_gas.push(
            spec.next_block_base_fee(&last_header, last_header.timestamp).unwrap_or_default()
                as u128,
        );

        let eth_api = build_test_eth_api(mock_provider);

        (eth_api, base_fees_per_gas, gas_used_ratios)
    }

    /// Invalid block range
    #[reth_concurrency::test]
    async fn test_fee_history_empty() {
        let response = <EthApi<_, _> as EthApiServer<_, _, _, _, _, _>>::fee_history(
            &build_test_eth_api(NoopProvider::default()),
            U64::from(1),
            BlockNumberOrTag::Latest,
            None,
        )
        .await;
        assert!(response.is_err());
        let error_object = response.unwrap_err();
        assert_eq!(error_object.code(), INVALID_PARAMS_CODE);
    }

    #[reth_concurrency::test]
    /// Invalid block range (request is before genesis)
    async fn test_fee_history_invalid_block_range_before_genesis() {
        let block_count = 10;
        let newest_block = 1337;
        let oldest_block = None;

        let (eth_api, _, _) =
            prepare_eth_api(newest_block, oldest_block, block_count, MockEthProvider::default());

        let response = <EthApi<_, _> as EthApiServer<_, _, _, _, _, _>>::fee_history(
            &eth_api,
            U64::from(newest_block + 1),
            newest_block.into(),
            Some(vec![10.0].into()),
        )
        .await;

        assert!(response.is_err());
        let error_object = response.unwrap_err();
        assert_eq!(error_object.code(), INVALID_PARAMS_CODE);
    }

    #[reth_concurrency::test]
    /// Invalid block range (request is in the future)
    async fn test_fee_history_invalid_block_range_in_future() {
        let block_count = 10;
        let newest_block = 1337;
        let oldest_block = None;

        let (eth_api, _, _) =
            prepare_eth_api(newest_block, oldest_block, block_count, MockEthProvider::default());

        let response = <EthApi<_, _> as EthApiServer<_, _, _, _, _, _>>::fee_history(
            &eth_api,
            U64::from(1),
            (newest_block + 1000).into(),
            Some(vec![10.0].into()),
        )
        .await;

        assert!(response.is_err());
        let error_object = response.unwrap_err();
        assert_eq!(error_object.code(), INVALID_PARAMS_CODE);
    }

    #[reth_concurrency::test]
    async fn test_call_many_maps_provider_block_lookup_error_with_eth_api_conversion() {
        let eth_api = build_test_eth_api(MockEthProvider::default());
        let bundles = vec![Bundle {
            transactions: vec![TransactionRequest::default()],
            block_override: None,
        }];

        let response = <EthApi<_, _> as EthApiServer<_, _, _, _, _, _>>::call_many(
            &eth_api,
            bundles.into(),
            None,
            None,
        )
        .await;

        let err = response.expect_err("call_many should fail when latest block lookup errors");
        let message = err.message().to_ascii_lowercase();
        assert!(
            message.contains("block not found"),
            "best block lookup should map via EthApiError::from(ProviderError): {message}"
        );
        assert!(
            !message.contains("best block does not exist"),
            "provider implementation detail should not leak from converted error: {message}"
        );
    }

    #[reth_concurrency::test]
    async fn test_call_many_keeps_header_not_found_when_block_hash_absent() {
        let eth_api = build_test_eth_api(NoopProvider::default());
        let bundles = vec![Bundle {
            transactions: vec![TransactionRequest::default()],
            block_override: None,
        }];

        let response = <EthApi<_, _> as EthApiServer<_, _, _, _, _, _>>::call_many(
            &eth_api,
            bundles.into(),
            None,
            None,
        )
        .await;

        let err =
            response.expect_err("call_many should fail when latest block hash is unavailable");
        let message = err.message().to_ascii_lowercase();
        assert!(
            message.contains("block not found"),
            "missing block hash should still map to block-not-found: {message}"
        );
    }

    #[reth_concurrency::test]
    async fn call_many_methods_limit_calls_and_share_gas_cap() {
        let provider = MockEthProvider::default();
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        provider.add_block(header.hash_slow(), Block { header, body: BlockBody::default() });
        // Loops until it runs out of gas.
        let looping = Address::with_last_byte(0x43);
        provider.add_account(
            looping,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(alloy_primitives::bytes!("5b600056")),
        );
        // A transfer to an empty account uses 21_000 gas, so a third one only gets 8_000 and a
        // loop after one transfer runs out of the 29_000 left.
        let api = build_test_eth_api_with_gas_cap(provider, 50_000);
        let trace_api =
            crate::TraceApi::new(api.clone(), BlockingTaskGuard::new(1), EthConfig::default());
        let debug_api = crate::DebugApi::new(
            api.clone(),
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        );
        let transfer = TransactionRequest::default().to(Address::with_last_byte(0x42));
        let transfers = |calls| vec![transfer.clone(); calls];
        let transfer_and_loop = vec![transfer.clone(), TransactionRequest::default().to(looping)];
        let bundles = |calls: Vec<TransactionRequest>| {
            vec![Bundle { transactions: calls, block_override: None }]
        };
        let trace_calls = |calls: Vec<TransactionRequest>| {
            calls
                .into_iter()
                .map(|call| (call, std::iter::once(TraceType::Trace).collect()))
                .collect::<Vec<_>>()
        };

        assert_eq!(
            EthCall::call_many(&api, bundles(transfers(2)), None, None).await.unwrap()[0].len(),
            2
        );
        assert_eq!(
            trace_api
                .trace_call_many(trace_calls(transfers(2)), None, Default::default())
                .await
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            debug_api.debug_trace_call_many(bundles(transfers(2)), None, None).await.unwrap()[0]
                .len(),
            2
        );

        let gas_cap_err = "the request's calls exceed the RPC gas cap of 50000";
        for (calls, tx_index) in [(transfers(3), 2), (transfer_and_loop, 1)] {
            assert_eq!(
                EthCall::call_many(&api, bundles(calls.clone()), None, None)
                    .await
                    .unwrap_err()
                    .to_string(),
                format!("call_many error in bundle 0 and transaction {tx_index}: {gas_cap_err}")
            );
            assert_eq!(
                trace_api
                    .trace_call_many(trace_calls(calls.clone()), None, Default::default())
                    .await
                    .unwrap_err()
                    .to_string(),
                gas_cap_err
            );
            assert_eq!(
                debug_api
                    .debug_trace_call_many(bundles(calls), None, None)
                    .await
                    .unwrap_err()
                    .to_string(),
                gas_cap_err
            );
        }

        let too_many = transfers(DEFAULT_MAX_CALL_MANY_CALLS + 1);
        let limit_err = "call count 1025 exceeds limit 1024";
        assert_eq!(
            EthCall::call_many(&api, bundles(too_many.clone()), None, None)
                .await
                .unwrap_err()
                .to_string(),
            limit_err
        );
        assert_eq!(
            trace_api
                .trace_call_many(trace_calls(too_many.clone()), None, Default::default())
                .await
                .unwrap_err()
                .to_string(),
            limit_err
        );
        assert_eq!(
            debug_api
                .debug_trace_call_many(bundles(too_many), None, None)
                .await
                .unwrap_err()
                .to_string(),
            limit_err
        );
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn call_many_methods_apply_block_override_to_every_call() {
        let provider = MockEthProvider::default();
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        provider.add_block(header.hash_slow(), Block { header, body: BlockBody::default() });
        // Returns `NUMBER` and `BLOCKHASH(0x10)`.
        let reader = Address::with_last_byte(0x44);
        provider.add_account(
            reader,
            ExtendedAccount::new(0, U256::ZERO)
                .with_bytecode(alloy_primitives::bytes!("4360005260104060205260406000f3")),
        );
        let api = build_test_eth_api(provider);
        let debug_api = crate::DebugApi::new(
            api.clone(),
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        );
        let block_override = |hash: Option<u8>| BlockOverrides {
            number: Some(U256::from(0x20)),
            block_hash: hash.map(|byte| BTreeMap::from([(0x10, B256::repeat_byte(byte))])),
            ..Default::default()
        };
        let read = TransactionRequest::default().to(reader);
        let bundles = vec![
            Bundle {
                transactions: vec![read.clone(); 2],
                block_override: Some(block_override(Some(0xbb))),
            },
            // An empty bundle applies no overrides, so its block hash never reaches the next one.
            Bundle { transactions: Vec::new(), block_override: Some(block_override(Some(0xaa))) },
            Bundle { transactions: vec![read.clone()], block_override: Some(block_override(None)) },
            Bundle { transactions: vec![read], block_override: None },
        ];
        let output = |number: u64, hash: B256| {
            Bytes::from([B256::from(U256::from(number)).0, hash.0].concat())
        };
        let overridden = output(0x20, B256::repeat_byte(0xbb));

        let eth_outputs = EthCall::call_many(&api, bundles.clone(), None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|bundle| bundle.into_iter().map(|res| res.value.unwrap()).collect::<Vec<_>>())
            .collect::<Vec<_>>();
        // `eth_callMany` leaves out empty bundles and runs every bundle at the target block.
        assert_eq!(
            eth_outputs,
            [
                vec![overridden.clone(), overridden.clone()],
                vec![overridden.clone()],
                vec![output(1, B256::ZERO)]
            ]
        );

        let debug_outputs = debug_api
            .debug_trace_call_many(bundles, None, None)
            .await
            .unwrap()
            .into_iter()
            .map(|bundle| {
                bundle
                    .into_iter()
                    .map(|trace| serde_json::to_value(trace).unwrap()["returnValue"].clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        // `debug_traceCallMany` runs each bundle one block after the previous one.
        let json = |output: Bytes| serde_json::to_value(output).unwrap();
        assert_eq!(
            debug_outputs,
            [
                vec![json(overridden.clone()), json(overridden.clone())],
                vec![],
                vec![json(overridden)],
                vec![json(output(4, B256::ZERO))]
            ]
        );
    }

    #[reth_concurrency::test]
    /// Requesting no block should result in a default response
    async fn test_fee_history_no_block_requested() {
        let block_count = 10;
        let newest_block = 1337;
        let oldest_block = None;

        let (eth_api, _, _) =
            prepare_eth_api(newest_block, oldest_block, block_count, MockEthProvider::default());

        let response = <EthApi<_, _> as EthApiServer<_, _, _, _, _, _>>::fee_history(
            &eth_api,
            U64::from(0),
            newest_block.into(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            response,
            FeeHistory::default(),
            "none: requesting no block should yield a default response"
        );
    }

    #[reth_concurrency::test]
    /// Requesting a single block should return 1 block (+ base fee for the next block over)
    async fn test_fee_history_single_block() {
        let block_count = 10;
        let newest_block = 1337;
        let oldest_block = None;

        let (eth_api, base_fees_per_gas, gas_used_ratios) =
            prepare_eth_api(newest_block, oldest_block, block_count, MockEthProvider::default());

        let fee_history =
            eth_api.fee_history(U64::from(1), newest_block.into(), None).await.unwrap();
        assert_eq!(
            fee_history.base_fee_per_gas,
            &base_fees_per_gas[base_fees_per_gas.len() - 2..],
            "one: base fee per gas is incorrect"
        );
        assert_eq!(
            fee_history.base_fee_per_gas.len(),
            2,
            "one: should return base fee of the next block as well"
        );
        assert_eq!(
            &fee_history.gas_used_ratio,
            &gas_used_ratios[gas_used_ratios.len() - 1..],
            "one: gas used ratio is incorrect"
        );
        assert_eq!(fee_history.oldest_block, newest_block, "one: oldest block is incorrect");
        assert!(
            fee_history.reward.is_none(),
            "one: no percentiles were requested, so there should be no rewards result"
        );
    }

    /// Requesting all blocks should be ok
    #[reth_concurrency::test]
    async fn test_fee_history_all_blocks() {
        let block_count = 10;
        let newest_block = 1337;
        let oldest_block = None;

        let (eth_api, base_fees_per_gas, gas_used_ratios) =
            prepare_eth_api(newest_block, oldest_block, block_count, MockEthProvider::default());

        let fee_history =
            eth_api.fee_history(U64::from(block_count), newest_block.into(), None).await.unwrap();

        assert_eq!(
            &fee_history.base_fee_per_gas, &base_fees_per_gas,
            "all: base fee per gas is incorrect"
        );
        assert_eq!(
            fee_history.base_fee_per_gas.len() as u64,
            block_count + 1,
            "all: should return base fee of the next block as well"
        );
        assert_eq!(
            &fee_history.gas_used_ratio, &gas_used_ratios,
            "all: gas used ratio is incorrect"
        );
        assert_eq!(
            fee_history.oldest_block,
            newest_block - block_count + 1,
            "all: oldest block is incorrect"
        );
        assert!(
            fee_history.reward.is_none(),
            "all: no percentiles were requested, so there should be no rewards result"
        );
    }

    /// Requesting more blocks than exist since a nonzero genesis returns the blocks since genesis
    #[reth_concurrency::test]
    async fn test_fee_history_clamps_to_nonzero_genesis() {
        let genesis_block = 500_010;
        let block_count = 37;
        let newest_block = genesis_block + block_count - 1;
        let genesis = Genesis { number: Some(genesis_block), ..Default::default() };
        let mock_provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().genesis(genesis).build());

        let (eth_api, base_fees_per_gas, gas_used_ratios) =
            prepare_eth_api(newest_block, None, block_count, mock_provider);

        let fee_history =
            eth_api.fee_history(U64::from(1024), BlockNumberOrTag::Latest, None).await.unwrap();

        assert_eq!(fee_history.oldest_block, genesis_block);
        assert_eq!(fee_history.base_fee_per_gas, base_fees_per_gas);
        assert_eq!(fee_history.gas_used_ratio, gas_used_ratios);
    }

    /// Rewards of a cached block are read at the requested percentile, not at a rounded one.
    #[reth_concurrency::test]
    async fn fee_history_cached_rewards_use_requested_percentiles() {
        const BASE_FEE: u64 = 1;
        let (factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        let genesis_hash = init_genesis(&factory).unwrap();

        // Ten 21000-gas transfers tipping 1 to 10.
        let transactions = (1..=10u128)
            .map(|tip| {
                TransactionSigned::new_unhashed(
                    reth_ethereum_primitives::Transaction::Eip1559(TxEip1559 {
                        nonce: tip as u64,
                        gas_limit: 21_000,
                        max_priority_fee_per_gas: tip,
                        max_fee_per_gas: tip + BASE_FEE as u128,
                        ..Default::default()
                    }),
                    Signature::test_signature(),
                )
            })
            .collect();
        let receipts = (1..=10)
            .map(|index| Receipt {
                tx_type: TxType::Eip1559,
                success: true,
                cumulative_gas_used: 21_000 * index,
                logs: Vec::new(),
            })
            .collect::<Vec<_>>();
        let header = Header {
            number: 1,
            parent_hash: genesis_hash,
            gas_limit: 30_000_000,
            gas_used: 210_000,
            base_fee_per_gas: Some(BASE_FEE),
            ..Default::default()
        };
        let block = SealedBlock::seal_slow(Block {
            header,
            body: BlockBody { transactions, ..Default::default() },
        })
        .try_recover()
        .unwrap();
        let outcome =
            ExecutionOutcome { first_block: 1, receipts: vec![receipts], ..Default::default() };

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .append_blocks_with_state(vec![block.clone()], &outcome, Default::default())
            .unwrap();
        provider_rw.update_pipeline_stages(1, false).unwrap();
        provider_rw.commit().unwrap();

        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            factory.chain_info_headers().unwrap(),
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            factory,
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );
        let api = build_test_eth_api(provider);
        canonical_in_memory_state_writer.notify_canon_state(CanonStateNotification::Commit {
            new: Arc::new(Chain::new([block], outcome, Default::default())),
        });
        time::timeout(Duration::from_secs(5), async {
            while LoadFee::fee_history_cache(&api).upper_bound() != 1 {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        // 10% of 210000 gas is 21000, which the cheapest transaction covers. 10.1% is 21210,
        // reached by the second cheapest one.
        let fee_history =
            api.fee_history(U64::from(1), 1.into(), Some(vec![10.0, 10.1].into())).await.unwrap();
        assert_eq!(fee_history.reward, Some(vec![vec![1, 2]]));
    }

    #[reth_concurrency::test]
    async fn call_allowance_respects_rpc_gas_cap() {
        use reth_tasks::pool::BlockingTaskGuard;

        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        // Return the initial execution gas and the caller's balance after the value transfer.
        let code = Bytes::from_static(&[
            0x5a, 0x60, 0x00, 0x52, 0x33, 0x31, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0x00, 0xf3,
        ]);

        // RPC cap, supplied gas, price, balance after value, block limit, expected budget.
        for (gas_cap, gas, price, balance, block_limit, budget) in [
            (50_000, None, 1, 100_000, 100_000, 50_000),
            (50_000, None, 0, 100_000, 100_000, 50_000),
            (50_000, None, 1, 40_000, 100_000, 40_000),
            (50_000, None, 1, 100_000, 40_000, 40_000),
            (50_000, Some(70_000), 1, 100_000, 100_000, 50_000),
            (50_000, Some(30_000), 1, 100_000, 100_000, 30_000),
            (50_000, Some(70_000), 1, 100_000, 40_000, 50_000),
            (50_000, Some(30_000), 1, 0, 100_000, 30_000),
            (50_000, Some(30_000), 0, 0, 100_000, 30_000),
            (0, None, 1, 100_000, 100_000, 100_000),
            (0, Some(70_000), 1, 100_000, 40_000, 70_000),
        ] {
            let provider = MockEthProvider::default()
                .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
            provider.add_block(
                B256::repeat_byte(0x42),
                Block {
                    header: Header {
                        number: 1,
                        gas_limit: block_limit,
                        excess_blob_gas: Some(0),
                        ..Default::default()
                    },
                    body: BlockBody::default(),
                },
            );
            let api = build_test_eth_api_with_gas_cap(provider, gas_cap);
            let trace_api =
                crate::TraceApi::new(api.clone(), BlockingTaskGuard::new(1), EthConfig::default());
            let state_override = StateOverride::from_iter([
                (
                    sender,
                    AccountOverride {
                        balance: Some(U256::from(balance + 1_000)),
                        ..Default::default()
                    },
                ),
                (contract, AccountOverride { code: Some(code.clone()), ..Default::default() }),
            ]);

            for dynamic_fee in [false, true] {
                let request = TransactionRequest {
                    gas,
                    gas_price: (!dynamic_fee).then_some(price),
                    max_fee_per_gas: dynamic_fee.then_some(price),
                    max_priority_fee_per_gas: dynamic_fee.then_some(price),
                    value: Some(U256::from(1_000)),
                    ..TransactionRequest::default().with_from(sender).with_to(contract)
                };
                let output = EthCall::call(
                    &api,
                    request.clone(),
                    Some(BlockId::latest()),
                    EvmOverrides::state(Some(state_override.clone())),
                )
                .await
                .unwrap();
                let traces = trace_api
                    .trace_call(TraceCallRequest {
                        call: request,
                        trace_types: std::iter::once(TraceType::Trace).collect(),
                        block_id: Some(BlockId::latest()),
                        state_overrides: Some(state_override.clone()),
                        block_overrides: None,
                    })
                    .await
                    .unwrap();

                assert_eq!(U256::from_be_slice(&output[..32]), U256::from(budget - 21_002));
                assert_eq!(U256::from_be_slice(&output[32..]), U256::from(balance));
                assert_eq!(traces.output, output);
            }
        }
    }

    #[reth_concurrency::test]
    async fn call_converts_request_once_as_sent() {
        static CONVERTED_GAS: std::sync::Mutex<Vec<Option<u64>>> =
            std::sync::Mutex::new(Vec::new());

        // A signature that commits to the gas limit can recover a different caller or fee payer
        // from a request with another gas limit, so the request must be converted once, as sent.
        fn count_conversion(
            request: TransactionRequest,
            evm_env: &EvmEnvFor<EthEvmConfig>,
        ) -> Result<TxEnvFor<EthEvmConfig>, EthTxEnvError> {
            CONVERTED_GAS.lock().unwrap().push(request.gas);
            request.try_into_tx_env(evm_env)
        }

        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        // Return the gas remaining after intrinsic gas and the GAS opcode.
        let code = Bytes::from_static(&[0x5a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 100_000,
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .with_rpc_converter(
            EthRpcConverter::new(EthReceiptConverter::new(provider.chain_spec()))
                .with_tx_env_converter(
                    count_conversion
                        as fn(
                            TransactionRequest,
                            &EvmEnvFor<EthEvmConfig>,
                        )
                            -> Result<TxEnvFor<EthEvmConfig>, EthTxEnvError>,
                ),
        )
        .gas_cap(50_000u64.into())
        .build();
        let state_override = StateOverride::from_iter([
            (sender, AccountOverride { balance: Some(U256::from(101_000)), ..Default::default() }),
            (contract, AccountOverride { code: Some(code), ..Default::default() }),
        ]);
        // Omitted gas, and gas above the RPC cap.
        for (gas, expected_gas) in [(None, 50_000), (Some(70_000), 50_000), (Some(30_000), 30_000)]
        {
            let request = TransactionRequest {
                gas,
                gas_price: Some(1),
                value: Some(U256::from(1_000)),
                ..TransactionRequest::default().with_from(sender).with_to(contract)
            };
            CONVERTED_GAS.lock().unwrap().clear();

            let output = EthCall::call(
                &api,
                request,
                Some(BlockId::latest()),
                EvmOverrides::state(Some(state_override.clone())),
            )
            .await
            .unwrap();

            assert_eq!(U256::from_be_slice(&output), U256::from(expected_gas - 21_002));
            assert_eq!(*CONVERTED_GAS.lock().unwrap(), [gas]);
        }
    }

    #[reth_concurrency::test]
    fn execution_errors_distinguish_reverts_from_failed_calls() {
        for stop in [
            evm2::interpreter::InstrStop::OutOfFunds,
            evm2::interpreter::InstrStop::CallTooDeep,
            evm2::interpreter::InstrStop::Revert,
        ] {
            let output = Bytes::from_static(b"revert payload");
            let result = evm2::TxResult::<evm2::BaseEvmTypes> {
                status: false,
                stop,
                output: output.clone(),
                ..Default::default()
            };
            let err = <EthApiError as reth_rpc_eth_types::error::FromEvmError<EthEvmConfig>>::ensure_success::<evm2::BaseEvmTypes>(result)
                .unwrap_err();
            match err.as_invalid_transaction().unwrap() {
                RpcInvalidTransactionError::Revert(_) => {
                    assert_eq!(stop, evm2::interpreter::InstrStop::Revert);
                }
                RpcInvalidTransactionError::EvmHalt(reason) => {
                    assert_ne!(stop, evm2::interpreter::InstrStop::Revert);
                    assert_eq!(reason, &format!("{stop:?}"));
                }
                other => panic!("unexpected error: {other}"),
            }
            let rpc: jsonrpsee::types::ErrorObjectOwned = err.into();
            if stop == evm2::interpreter::InstrStop::Revert {
                assert_eq!(rpc.code(), 3);
                assert_eq!(
                    serde_json::from_str::<Bytes>(rpc.data().unwrap().get()).unwrap(),
                    output
                );
            } else {
                assert_eq!(rpc.code(), -32003);
                assert!(rpc.data().is_none());
            }
        }
    }

    #[reth_concurrency::test]
    async fn estimate_gas_respects_rpc_gas_cap() {
        const LOW_GAS_CAP: u64 = 50_000;
        const HIGH_GAS_CAP: u64 = 200_000;
        // Revert unless GAS > 60_000. Retrying above the RPC cap would succeed and
        // incorrectly turn the revert into an out-of-gas error.
        let code = Bytes::from_static(&[
            0x5a, 0x61, 0xea, 0x60, 0x10, 0x60, 0x0d, 0x57, 0x60, 0x00, 0x60, 0x00, 0xfd, 0x5b,
            0x00,
        ]);
        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        let mut state_override = StateOverride::default();
        state_override.insert(contract, AccountOverride { code: Some(code), ..Default::default() });
        let overrides = EvmOverrides::state(Some(state_override));
        let at = BlockId::latest();

        for chain_spec in [
            ChainSpecBuilder::mainnet().cancun_activated().build(),
            ChainSpecBuilder::mainnet().osaka_activated().build(),
            ChainSpecBuilder::mainnet().amsterdam_activated().build(),
        ] {
            let provider = MockEthProvider::default().with_chain_spec(chain_spec);
            provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));
            provider.add_block(
                B256::repeat_byte(0x42),
                Block {
                    header: Header {
                        number: 1,
                        gas_limit: 30_000_000,
                        excess_blob_gas: Some(0),
                        ..Default::default()
                    },
                    body: BlockBody::default(),
                },
            );

            for gas in [None, Some(1_000_000)] {
                let request = TransactionRequest {
                    gas,
                    ..TransactionRequest::default().with_from(sender).with_to(contract)
                };
                let capped = build_test_eth_api_with_gas_cap(provider.clone(), LOW_GAS_CAP);
                let err = EthCall::estimate_gas_at(&capped, request.clone(), at, overrides.clone())
                    .await
                    .expect_err("estimation above the RPC gas cap must fail");
                assert!(
                    matches!(
                        err.as_invalid_transaction(),
                        Some(RpcInvalidTransactionError::Revert(_))
                    ),
                    "{err}"
                );

                for gas_cap in [HIGH_GAS_CAP, 0] {
                    let relaxed = build_test_eth_api_with_gas_cap(provider.clone(), gas_cap);
                    let estimated =
                        EthCall::estimate_gas_at(&relaxed, request.clone(), at, overrides.clone())
                            .await
                            .expect("same call fits under a higher or unlimited RPC gas cap");
                    assert!(estimated > U256::from(LOW_GAS_CAP), "{estimated}");
                    assert!(estimated <= U256::from(HIGH_GAS_CAP), "{estimated}");
                }
            }
        }
    }

    #[reth_concurrency::test]
    async fn estimate_gas_fee_free_retries_and_transfer() {
        let sender = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0xaa);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 100_000,
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api_with_gas_cap(provider, 100_000);
        for dynamic_fee in [false, true] {
            for transfer in [false, true] {
                let request = TransactionRequest {
                    gas: Some(30_000),
                    gas_price: (!dynamic_fee).then_some(1),
                    max_fee_per_gas: dynamic_fee.then_some(1),
                    max_priority_fee_per_gas: dynamic_fee.then_some(1),
                    ..TransactionRequest::default().with_from(sender).with_to(target)
                };
                let overrides = StateOverride::from_iter([
                    (
                        sender,
                        AccountOverride {
                            balance: Some(U256::from(if transfer { 20_000 } else { 50_000 })),
                            ..Default::default()
                        },
                    ),
                    (
                        target,
                        AccountOverride {
                            code: Some(if transfer {
                                Bytes::new()
                            } else {
                                Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd])
                            }),
                            ..Default::default()
                        },
                    ),
                ]);
                let result = EthCall::estimate_gas_at(
                    &api,
                    request,
                    BlockId::latest(),
                    EvmOverrides::state(Some(overrides)),
                )
                .await;
                if transfer {
                    assert_eq!(result.unwrap(), U256::from(21_000));
                } else {
                    let err = result.unwrap_err();
                    assert!(
                        matches!(
                            err.as_invalid_transaction(),
                            Some(RpcInvalidTransactionError::Revert(_))
                        ),
                        "{err}"
                    );
                }
            }
        }
    }

    #[reth_concurrency::test]
    async fn estimate_gas_transfer_respects_rpc_gas_cap() {
        let provider = MockEthProvider::default();
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header { number: 1, gas_limit: 30_000_000, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let request = TransactionRequest::default().with_to(Address::repeat_byte(0xaa));
        let at = BlockId::latest();

        let capped = build_test_eth_api_with_gas_cap(provider.clone(), 20_999);
        let err = EthCall::estimate_gas_at(&capped, request.clone(), at, EvmOverrides::default())
            .await
            .expect_err("the transfer shortcut must respect the RPC gas cap");
        assert!(
            matches!(
                err.as_invalid_transaction(),
                Some(RpcInvalidTransactionError::GasRequiredExceedsAllowance { gas_limit: 20_999 })
            ),
            "{err}"
        );

        let sufficient = build_test_eth_api_with_gas_cap(provider, 21_000);
        let estimated = EthCall::estimate_gas_at(&sufficient, request, at, EvmOverrides::default())
            .await
            .unwrap();
        assert_eq!(estimated, U256::from(21_000));
    }

    /// `eth_estimateGas` waits for a blocking IO permit, like `eth_call`.
    #[reth_concurrency::test]
    async fn estimate_gas_takes_blocking_io_permit() {
        let provider = MockEthProvider::default();
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header { number: 1, gas_limit: 30_000_000, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .max_blocking_io_requests(1)
        .build();
        let request = TransactionRequest::default().with_to(Address::repeat_byte(0xaa));

        let permit = api.acquire_owned_blocking_io().await.unwrap();
        let mut estimate =
            std::pin::pin!(EthApiServer::estimate_gas(&api, request, None, None, None));
        assert!(futures::poll!(&mut estimate).is_pending());

        drop(permit);
        // The semaphore assigns the released permit to its waiter before waking it.
        assert_eq!(api.blocking_io_task_guard().available_permits(), 0);
        let estimated = estimate.await.unwrap();
        assert_eq!(estimated, U256::from(21_000));
    }

    /// `eth_createAccessList`, `eth_estimateGas` and the nonce lookup of `eth_fillTransaction` take
    /// a blocking IO permit before they spawn their blocking task and move it into that task, so
    /// dropping the request does not free the permit.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn create_access_list_permit_stays_with_blocking_task() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let provider = MockEthProvider::default();
            // Access-list transactions need a post-Berlin block.
            provider.add_block(
                B256::repeat_byte(0x42),
                Block {
                    header: Header {
                        number: 13_000_000,
                        timestamp: 1_629_000_000,
                        base_fee_per_gas: Some(1_000_000_000),
                        gas_limit: 30_000_000,
                        ..Default::default()
                    },
                    body: BlockBody::default(),
                },
            );
            let api = EthApiBuilder::new(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            )
            .max_blocking_io_requests(1)
            .build();
            let request = TransactionRequest {
                gas_price: Some(0),
                ..TransactionRequest::default().with_to(Address::repeat_byte(0xaa))
            };

            // Keep the only blocking thread busy so the request's task stays queued.
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || blocked.recv());
            // Polls once, which spawns the blocking task, then drops the request.
            assert!(futures::FutureExt::now_or_never(EthApiServer::create_access_list(
                &api,
                request.clone(),
                None,
                None
            ))
            .is_none());
            assert_eq!(api.blocking_io_task_guard().available_permits(), 0);

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            let result =
                EthApiServer::create_access_list(&api, request.clone(), None, None).await.unwrap();
            assert_eq!(
                result,
                AccessListResult {
                    access_list: Default::default(),
                    gas_used: U256::from(21_000),
                    error: None
                }
            );
            // The permit must be free again, or the estimate below would wait without spawning.
            assert_eq!(api.blocking_io_task_guard().available_permits(), 1);

            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || blocked.recv());
            assert!(futures::FutureExt::now_or_never(EthApiServer::estimate_gas(
                &api,
                request.clone(),
                None,
                None,
                None
            ))
            .is_none());
            assert_eq!(api.blocking_io_task_guard().available_permits(), 0);

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            let estimated =
                EthApiServer::estimate_gas(&api, request.clone(), None, None, None).await.unwrap();
            assert_eq!(estimated, U256::from(21_000));
            assert_eq!(api.blocking_io_task_guard().available_permits(), 1);

            // A gas limit skips the estimate, so the permit can only come from the nonce lookup.
            let fill = TransactionRequest {
                from: Some(Address::repeat_byte(0xbb)),
                gas: Some(21_000),
                ..request
            };
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || blocked.recv());
            assert!(futures::FutureExt::now_or_never(EthApiServer::fill_transaction(&api, fill))
                .is_none());
            assert_eq!(api.blocking_io_task_guard().available_permits(), 0);

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
        });
    }

    /// A dropped `eth_getBlockAccessList` request stops its replay at the next transaction, so the
    /// replay does not finish and cache its result.
    #[reth_concurrency::test]
    #[expect(clippy::await_holding_lock, reason = "the held lock stalls the replay")]
    async fn block_access_list_replay_stops_when_cancelled() {
        let provider = MockEthProvider::default();
        let key = generators::generate_key(&mut rand::rng());
        let transactions = (0..2)
            .map(|nonce| {
                generators::sign_tx_with_key_pair(
                    key,
                    reth_ethereum_primitives::Transaction::Legacy(TxLegacy {
                        chain_id: Some(1),
                        nonce,
                        gas_price: 1_000_000_000,
                        gas_limit: 21_000,
                        to: TxKind::Call(Address::repeat_byte(0xaa)),
                        ..Default::default()
                    }),
                )
            })
            .collect::<Vec<_>>();
        let sender = transactions[0].recover_signer().unwrap();
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));
        let block = Block {
            header: Header {
                number: 13_000_000,
                timestamp: 1_629_000_000,
                base_fee_per_gas: Some(1_000_000_000),
                gas_limit: 30_000_000,
                ..Default::default()
            },
            body: BlockBody { transactions, ..Default::default() },
        };
        let block_hash = block.header.hash_slow();
        provider.add_block(block_hash, block.clone());
        // The cache reads from its own provider, so the replay's parent state is the request's
        // only clone of `provider`.
        let cache_provider = MockEthProvider::default();
        cache_provider.add_block(block_hash, block);
        let cache_config = EthStateCacheConfig { cache_computed_bals: true, ..Default::default() };
        let api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .eth_cache(EthStateCache::spawn_with(cache_provider, cache_config, Runtime::test()))
        .eth_state_cache_config(cache_config)
        .build();
        let permits = api.blocking_io_task_guard().available_permits();

        // Holding the accounts stalls the replay on the first transaction's sender.
        let accounts = provider.accounts.lock();
        let mut request = Box::pin(api.get_block_access_list(block_hash.into()));
        // The replay clones the provider for its parent state once its task has started, so
        // dropping the request after that cancels a running replay. Other clones held by the
        // API's background tasks are only dropped, so the lowest count seen is the baseline.
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            let mut providers = Arc::strong_count(&provider.accounts);
            loop {
                assert!(futures::poll!(&mut request).is_pending());
                let count = Arc::strong_count(&provider.accounts);
                if count > providers && api.blocking_io_task_guard().available_permits() < permits {
                    break
                }
                providers = providers.min(count);
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(request);
        drop(accounts);
        // Completes once the replay has exited and released its permit.
        drop(
            api.blocking_io_task_guard()
                .clone()
                .acquire_many_owned(u32::try_from(permits).unwrap())
                .await
                .unwrap(),
        );
        assert!(api.cache().get_bal(block_hash).await.unwrap().is_none());

        api.get_block_access_list(block_hash.into()).await.unwrap().unwrap();
        assert!(api.cache().get_bal(block_hash).await.unwrap().is_some());
    }

    #[reth_concurrency::test]
    async fn header_responses_omit_size_while_blocks_keep_it() {
        let provider = MockEthProvider::default();
        let block = Block {
            header: Header { number: 1, ..Default::default() },
            body: BlockBody::default(),
        };
        let hash = block.header.hash_slow();
        let block_size = alloy_rlp::encode(&block).len();
        provider.add_block(hash, block);

        let api = build_test_eth_api(provider);
        for block_id in [BlockId::number(1), BlockId::hash(hash)] {
            let header = EthBlocks::rpc_block_header(&api, block_id).await.unwrap().unwrap();
            let response = serde_json::to_value(&header).unwrap();
            assert!(response.get("size").is_none());
        }

        for full in [false, true] {
            let block =
                EthBlocks::rpc_block(&api, BlockId::number(1), full).await.unwrap().unwrap();
            assert_eq!(block.header.size, Some(U256::from(block_size)));
        }
    }

    #[reth_concurrency::test]
    async fn simulate_preserves_state_between_blocks() {
        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        // Increment slot zero and return both the counter and the contract balance.
        let code = alloy_primitives::bytes!("60005460010180600055600052303160205260406000f3");
        let genesis =
            Genesis::default().with_gas_limit(30_000_000).with_base_fee(Some(0)).extend_accounts([
                (sender, GenesisAccount::default().with_balance(U256::from(1_000_000))),
                (contract, GenesisAccount::default().with_nonce(Some(1)).with_code(Some(code))),
            ]);
        let chain_spec =
            Arc::new(ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis).build());
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();
        let provider = BlockchainProvider::new(factory).unwrap();
        let api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .compute_state_root_for_eth_simulate(true)
        .build();
        for trace_transfers in [false, true] {
            let payload = SimulatePayload {
                validation: true,
                trace_transfers,
                block_state_calls: vec![
                    SimBlock::default()
                        .call(
                            TransactionRequest::default()
                                .with_from(sender)
                                .with_to(contract)
                                .with_nonce(0)
                                .with_gas_limit(100_000)
                                .with_value(U256::from(1)),
                        )
                        .call(
                            // This recipient is only changed in the first block.
                            TransactionRequest::default()
                                .with_from(sender)
                                .with_to(Address::repeat_byte(0xbb))
                                .with_nonce(1)
                                .with_gas_limit(21_000)
                                .with_value(U256::from(1)),
                        ),
                    SimBlock::default().call(
                        TransactionRequest::default()
                            .with_from(sender)
                            .with_to(contract)
                            .with_nonce(2)
                            .with_gas_limit(100_000),
                    ),
                ],
                ..Default::default()
            };
            let combined = SimulatePayload {
                block_state_calls: vec![SimBlock::default().extend_calls(
                    payload.block_state_calls.iter().flat_map(|block| block.calls.clone()),
                )],
                ..payload.clone()
            };
            let expected = EthCall::simulate_v1(&api, combined, None).await.unwrap();
            let blocks = EthCall::simulate_v1(&api, payload, None).await.unwrap();
            assert_eq!(blocks[1].inner.header.state_root, expected[0].inner.header.state_root);
            assert_eq!(blocks.len(), 2);
            for (index, block) in blocks.iter().enumerate() {
                let result = &block.calls[0];
                assert!(result.status, "{result:?}");
                assert_eq!(U256::from_be_slice(&result.return_data[..32]), U256::from(index + 1));
                assert_eq!(U256::from_be_slice(&result.return_data[32..]), U256::from(1));
            }
        }
    }

    #[reth_concurrency::test]
    async fn create_access_list_fills_fee_cap_from_tip() {
        let sender = Address::repeat_byte(0x11);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_account(sender, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(7),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api(provider);
        let request = TransactionRequest {
            max_priority_fee_per_gas: Some(1),
            ..TransactionRequest::default().with_from(sender).with_to(Address::repeat_byte(0xaa))
        };
        let result = EthCall::create_access_list_at(&api, request, Some(BlockId::latest()), None)
            .await
            .unwrap();
        assert_eq!(result.error, None);
        assert_eq!(result.gas_used, U256::from(21_000));
    }

    #[reth_concurrency::test]
    async fn create_access_list_keeps_base_fee_for_zero_tip() {
        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_account(sender, ExtendedAccount::new(0, U256::from(10u128.pow(18))));
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(7),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api(provider);
        // Reads slot 0 only when BASEFEE is nonzero.
        let code = AccountOverride {
            code: Some(alloy_primitives::bytes!("4815600957600054505b00")),
            ..Default::default()
        };
        let request = TransactionRequest {
            max_priority_fee_per_gas: Some(0),
            ..TransactionRequest::default().with_from(sender).with_to(contract)
        };
        let result = EthCall::create_access_list_at(
            &api,
            request,
            Some(BlockId::latest()),
            Some(StateOverride::from_iter([(contract, code)])),
        )
        .await
        .unwrap();
        assert_eq!(result.error, None);
        assert_eq!(
            result.access_list.0,
            [AccessListItem { address: contract, storage_keys: vec![B256::ZERO] }]
        );
    }

    #[reth_concurrency::test]
    async fn unpriced_estimate_runs_at_zero_base_fee() {
        let contract = Address::repeat_byte(0xaa);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(7),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api(provider);
        // Reverts unless BASEFEE equals GASPRICE.
        let code = AccountOverride {
            code: Some(alloy_primitives::bytes!("483a14600b5760006000fd5b00")),
            ..Default::default()
        };
        for max_priority_fee_per_gas in [None, Some(0)] {
            let request = TransactionRequest {
                max_priority_fee_per_gas,
                ..TransactionRequest::default().with_to(contract)
            };
            let overrides =
                EvmOverrides::state(Some(StateOverride::from_iter([(contract, code.clone())])));
            EthCall::call(&api, request.clone(), Some(BlockId::latest()), overrides.clone())
                .await
                .unwrap();
            EthCall::estimate_gas_at(&api, request, BlockId::latest(), overrides).await.unwrap();
        }
    }

    #[reth_concurrency::test]
    async fn zero_priority_fee_call_runs_free() {
        let contract = Address::repeat_byte(0xaa);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(7),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api(provider);
        // Return BASEFEE and GASPRICE.
        let code = AccountOverride {
            code: Some(alloy_primitives::bytes!("486000523a60205260406000f3")),
            ..Default::default()
        };
        let result = EthCall::call(
            &api,
            TransactionRequest {
                max_priority_fee_per_gas: Some(0),
                ..TransactionRequest::default().with_to(contract).with_gas_limit(100_000)
            },
            Some(BlockId::latest()),
            EvmOverrides::state(Some(StateOverride::from_iter([(contract, code)]))),
        )
        .await
        .unwrap();
        assert_eq!(result, Bytes::from([0u8; 64]));
    }

    #[reth_concurrency::test]
    async fn call_preserves_block_number_and_fee_overrides() {
        let contract = Address::repeat_byte(0xaa);
        let sender = Address::repeat_byte(0x11);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 30_000_000,
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api(provider);
        let request = TransactionRequest::default()
            .with_from(sender)
            .with_to(contract)
            .with_gas_limit(100_000);
        let fee = U256::from(u64::MAX) + U256::ONE;
        let max_price = U256::from(u128::MAX);
        for (request, fee, gas_price) in [
            // A legacy gas price must cover the base fee override.
            (
                TransactionRequest { gas_price: Some(u128::MAX), ..request.clone() },
                max_price,
                max_price,
            ),
            // The gas price is derived from the fee cap and the base fee override.
            (request.max_fee_per_gas(u128::MAX).max_priority_fee_per_gas(0), fee, fee),
        ] {
            // Return NUMBER, BASEFEE, BLOBBASEFEE, and GASPRICE.
            let overrides = EvmOverrides::state(Some(StateOverride::from_iter([(
                contract,
                AccountOverride {
                    code: Some(alloy_primitives::bytes!(
                        "43600052486020524a6040523a60605260806000f3"
                    )),
                    ..Default::default()
                },
            )])))
            .with_block(Box::new(BlockOverrides {
                number: Some(U256::MAX),
                base_fee: Some(fee),
                blob_base_fee: Some(fee),
                ..Default::default()
            }));
            let result = EthCall::call(&api, request, None, overrides).await.unwrap();
            assert_eq!(result.len(), 128);
            assert_eq!(U256::from_be_slice(&result[..32]), U256::MAX);
            assert_eq!(U256::from_be_slice(&result[32..64]), fee);
            assert_eq!(U256::from_be_slice(&result[64..96]), fee);
            assert_eq!(U256::from_be_slice(&result[96..]), gas_price);
        }
    }

    async fn create_access_list_for_code(
        code: &'static [u8],
        gas_limit: u64,
    ) -> Result<AccessListResult, EthApiError> {
        create_access_list_for_contracts([(Address::repeat_byte(0xaa), code)], gas_limit).await
    }

    // Calls the first contract, then sends the generated list back and checks that the result stays
    // the same.
    async fn create_access_list_for_contracts<const N: usize>(
        contracts: [(Address, &'static [u8]); N],
        gas_limit: u64,
    ) -> Result<AccessListResult, EthApiError> {
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().berlin_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header { number: 1, gas_limit: 30_000_000, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let sender = Address::repeat_byte(0x11);
        provider.add_account(sender, ExtendedAccount::new(7, U256::MAX));
        let state_override = StateOverride::from_iter(contracts.map(|(address, code)| {
            (
                address,
                AccountOverride { code: Some(Bytes::from_static(code)), ..Default::default() },
            )
        }));
        let api = build_test_eth_api_with_gas_cap(provider, 30_000);
        let mut request = TransactionRequest::default()
            .with_from(sender)
            .with_to(contracts[0].0)
            .with_gas_limit(gas_limit);
        let at = BlockId::latest();
        let result = EthCall::create_access_list_at(
            &api,
            request.clone(),
            Some(at),
            Some(state_override.clone()),
        )
        .await?;

        request.set_access_list(result.access_list.clone());
        let repeated =
            EthCall::create_access_list_at(&api, request, Some(at), Some(state_override))
                .await
                .unwrap();
        assert_eq!(repeated, result);
        Ok(result)
    }

    #[reth_concurrency::test]
    async fn create_access_list_gas_includes_generated_list() {
        // PUSH1 0; SLOAD; STOP.
        let result = create_access_list_for_code(&[0x60, 0x00, 0x54, 0x00], 100_000).await.unwrap();
        assert_eq!(result.error, None);
        assert_eq!(result.access_list.0.len(), 1);
        assert_eq!(result.access_list.0[0].address, Address::repeat_byte(0xaa));
        assert_eq!(result.access_list.0[0].storage_keys, vec![B256::ZERO]);
        // Intrinsic gas + address/key access-list charges + PUSH1 + warm SLOAD.
        assert_eq!(result.gas_used, U256::from(21_000 + 2_400 + 1_900 + 3 + 100));
    }

    #[reth_concurrency::test]
    async fn create_access_list_revert_includes_generated_list() {
        // PUSH1 0; SLOAD; PUSH1 0; PUSH1 0; REVERT.
        let code = &[0x60, 0x00, 0x54, 0x60, 0x00, 0x60, 0x00, 0xfd];
        let result = create_access_list_for_code(code, 100_000).await.unwrap();
        assert_eq!(result.error.as_deref(), Some("execution reverted"));
        assert_eq!(result.access_list.0.len(), 1);
        assert_eq!(result.access_list.0[0].address, Address::repeat_byte(0xaa));
        assert_eq!(result.access_list.0[0].storage_keys, vec![B256::ZERO]);
        assert_eq!(result.gas_used, U256::from(21_000 + 2_400 + 1_900 + 9 + 100));

        // One gas short of the listed revert, discovery still reverts but replay runs out of gas.
        let halted = create_access_list_for_code(code, 25_408).await.unwrap();
        assert_eq!(halted.access_list, result.access_list);
        assert_eq!(halted.gas_used, U256::from(25_408));
        assert_eq!(
            halted.error,
            Some(RpcInvalidTransactionError::BasicOutOfGas(25_408).to_string())
        );

        // The first pass can revert even when the list makes the intrinsic cost unaffordable.
        let err = create_access_list_for_code(code, 24_000).await.unwrap_err();
        assert!(matches!(
            err,
            EthApiError::InvalidTransaction(RpcInvalidTransactionError::GasTooLow {
                required: 25_300,
                got: 24_000
            })
        ));
    }

    #[reth_concurrency::test]
    async fn create_access_list_recovers_from_out_of_gas() {
        // PUSH1 0xff; BALANCE; PUSH1 0; STOP. Cold execution needs 23,606 gas.
        let code = &[0x60, 0xff, 0x31, 0x60, 0x00, 0x00];
        let result = create_access_list_for_code(code, 23_604).await.unwrap();
        assert_eq!(result.error, None);
        assert_eq!(result.access_list.0.len(), 1);
        assert_eq!(result.access_list.0[0].address, Address::with_last_byte(0xff));
        assert!(result.access_list.0[0].storage_keys.is_empty());
        assert_eq!(result.gas_used, U256::from(21_000 + 2_400 + 6 + 100));
    }

    #[reth_concurrency::test]
    async fn create_access_list_reruns_until_stable() {
        // BALANCE(0x20); if gasleft() > 6400 { SLOAD(1) }. Only the run with 0x20 listed takes
        // the branch, so the second run finds slot 1 and the third run settles the list.
        let code = &[
            op::PUSH1,
            0x20,
            op::BALANCE,
            op::POP,
            op::GAS,
            op::PUSH3,
            0x00,
            0x19,
            0x00,
            op::SWAP1,
            op::GT,
            op::PUSH1,
            0x0f,
            op::JUMPI,
            op::STOP,
            op::JUMPDEST,
            op::PUSH1,
            0x01,
            op::SLOAD,
            op::STOP,
        ];
        let result = create_access_list_for_code(code, 30_000).await.unwrap();
        assert_eq!(result.error, None);
        assert_eq!(
            result.access_list,
            AccessList(vec![
                AccessListItem { address: Address::with_last_byte(0x20), storage_keys: vec![] },
                AccessListItem {
                    address: Address::repeat_byte(0xaa),
                    storage_keys: vec![B256::with_last_byte(1)],
                },
            ])
        );
        assert_eq!(result.gas_used, U256::from(21_000 + 2 * 2_400 + 1_900 + 129));
    }

    #[reth_concurrency::test]
    async fn create_access_list_drops_slots_a_rerun_skips() {
        // if gasleft() > 6000 { SLOAD(1) } else if gasleft() > 3500 { SLOAD(2) } else { REVERT }.
        // The second run skips slot 1 for slot 2, and listing both would reach the revert.
        let code = &[
            op::GAS,
            op::PUSH2,
            0x17,
            0x70,
            op::LT,
            op::PUSH1,
            0x15,
            op::JUMPI,
            op::GAS,
            op::PUSH2,
            0x0d,
            0xac,
            op::LT,
            op::PUSH1,
            0x1a,
            op::JUMPI,
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x00,
            op::REVERT,
            op::JUMPDEST,
            op::PUSH1,
            0x01,
            op::SLOAD,
            op::STOP,
            op::JUMPDEST,
            op::PUSH1,
            0x02,
            op::SLOAD,
            op::STOP,
        ];
        let result = create_access_list_for_code(code, 30_000).await.unwrap();
        assert_eq!(result.error, None);
        assert_eq!(
            result.access_list,
            AccessList(vec![AccessListItem {
                address: Address::repeat_byte(0xaa),
                storage_keys: vec![B256::with_last_byte(2)],
            }])
        );
        assert_eq!(result.gas_used, U256::from(21_000 + 2_400 + 1_900 + 146));

        // The same code behind a call that forwards all gas and reverts if it fails.
        let nested = Address::with_last_byte(0x20);
        let caller = &[
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x20,
            op::GAS,
            op::CALL,
            op::PUSH1,
            0x16,
            op::JUMPI,
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x00,
            op::REVERT,
            op::JUMPDEST,
            op::STOP,
        ];
        let result = create_access_list_for_contracts(
            [(Address::repeat_byte(0xaa), caller), (nested, code)],
            30_000,
        )
        .await
        .unwrap();
        assert_eq!(result.error, None);
        assert_eq!(
            result.access_list,
            AccessList(vec![AccessListItem {
                address: nested,
                storage_keys: vec![B256::with_last_byte(2)],
            }])
        );
        assert_eq!(result.gas_used, U256::from(21_000 + 2_400 + 1_900 + 120 + 146 + 14));
    }

    #[reth_concurrency::test]
    async fn create_access_list_keeps_successful_rerun() {
        // if gasleft() > 8000 { SLOAD(1); SLOAD(2) } else if gasleft() > 3500 { REVERT } else {
        // SLOAD(3) }. The third run only lists slot 3 and reverts.
        let reverts: &[u8] = &[
            op::GAS,
            op::PUSH2,
            0x1f,
            0x40,
            op::LT,
            op::PUSH1,
            0x14,
            op::JUMPI,
            op::GAS,
            op::PUSH2,
            0x0d,
            0xac,
            op::LT,
            op::PUSH1,
            0x1c,
            op::JUMPI,
            op::PUSH1,
            0x03,
            op::SLOAD,
            op::STOP,
            op::JUMPDEST,
            op::PUSH1,
            0x01,
            op::SLOAD,
            op::PUSH1,
            0x02,
            op::SLOAD,
            op::STOP,
            op::JUMPDEST,
            op::PUSH1,
            0x00,
            op::PUSH1,
            0x00,
            op::REVERT,
        ];
        // BALANCE(0x20); if gasleft() > 6400 { SLOAD(1); SLOAD(2); SLOAD(3) }. The third run's
        // list costs more than the gas limit.
        let exceeds_gas_limit: &[u8] = &[
            op::PUSH1,
            0x20,
            op::BALANCE,
            op::POP,
            op::GAS,
            op::PUSH2,
            0x19,
            0x00,
            op::LT,
            op::PUSH1,
            0x0d,
            op::JUMPI,
            op::STOP,
            op::JUMPDEST,
            op::PUSH1,
            0x01,
            op::SLOAD,
            op::PUSH1,
            0x02,
            op::SLOAD,
            op::PUSH1,
            0x03,
            op::SLOAD,
            op::STOP,
        ];
        let contract = Address::repeat_byte(0xaa);
        for (code, address, slots, gas_used) in [
            (
                reverts,
                contract,
                vec![B256::with_last_byte(1), B256::with_last_byte(2)],
                21_000 + 2_400 + 2 * 1_900 + 2_100 + 45,
            ),
            (
                exceeds_gas_limit,
                Address::with_last_byte(0x20),
                vec![],
                21_000 + 2_400 + 100 + 3 * 2_100 + 36,
            ),
        ] {
            let result = create_access_list_for_code(code, 30_000).await.unwrap();
            assert_eq!(result.error, None);
            assert_eq!(
                result.access_list,
                AccessList(vec![AccessListItem { address, storage_keys: slots }])
            );
            assert_eq!(result.gas_used, U256::from(gas_used));
        }

        // The same code, but the branch reverts. Neither the first run, which had no list, nor the
        // reverted second run may hide the error.
        let code = &[
            op::PUSH1,
            0x20,
            op::BALANCE,
            op::POP,
            op::GAS,
            op::PUSH2,
            0x19,
            0x00,
            op::LT,
            op::PUSH1,
            0x0d,
            op::JUMPI,
            op::STOP,
            op::JUMPDEST,
            op::PUSH1,
            0x01,
            op::SLOAD,
            op::PUSH1,
            0x02,
            op::SLOAD,
            op::PUSH1,
            0x03,
            op::SLOAD,
            op::REVERT,
        ];
        let err = create_access_list_for_code(code, 30_000).await.unwrap_err();
        assert!(matches!(
            err,
            EthApiError::InvalidTransaction(RpcInvalidTransactionError::GasTooLow {
                required: 31_500,
                got: 30_000
            })
        ));
    }

    #[reth_concurrency::test]
    async fn create_access_list_preserves_gas_cap_on_revert() {
        // Four cold SLOADs followed by REVERT cost 29,418 gas. With the list the intrinsic
        // cost alone is 31,000, above the RPC cap of 30,000 but below the requested 100,000.
        let code = &[
            0x60, 0x00, 0x54, 0x60, 0x01, 0x54, 0x60, 0x02, 0x54, 0x60, 0x03, 0x54, 0x60, 0x00,
            0x60, 0x00, 0xfd,
        ];
        let err = create_access_list_for_code(code, 100_000).await.unwrap_err();
        assert!(matches!(
            err,
            EthApiError::InvalidTransaction(RpcInvalidTransactionError::GasTooLow {
                required: 31_000,
                got: 30_000
            })
        ));
    }

    #[reth_concurrency::test]
    async fn create_access_list_excludes_authorization_authorities() {
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().prague_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header { number: 1, gas_limit: 30_000_000, ..Default::default() },
                body: BlockBody::default(),
            },
        );
        let sender = Address::repeat_byte(0x11);
        provider.add_account(sender, ExtendedAccount::new(0, U256::MAX));

        let authorization = Authorization {
            chain_id: U256::from(1),
            address: Address::repeat_byte(0xbb),
            nonce: 0,
        };
        let signature =
            sign_message(B256::repeat_byte(0x22), authorization.signature_hash()).unwrap();
        let authorization = authorization.into_signed(signature);
        let authority = authorization.recover_authority().unwrap();

        let contract = Address::repeat_byte(0xaa);
        let state_override = StateOverride::from_iter([(
            contract,
            AccountOverride {
                // PUSH20 authority; BALANCE; STOP.
                code: Some([&[0x73][..], authority.as_slice(), &[0x31, 0x00]].concat().into()),
                ..Default::default()
            },
        )]);
        let api = build_test_eth_api(provider);
        let request = TransactionRequest {
            authorization_list: Some(vec![authorization]),
            ..TransactionRequest::default()
                .with_from(sender)
                .with_to(contract)
                .with_gas_limit(100_000)
        };
        let result = EthCall::create_access_list_at(
            &api,
            request,
            Some(BlockId::latest()),
            Some(state_override),
        )
        .await
        .unwrap();

        assert_eq!(result.error, None);
        // The authority is warmed by authorization processing, so listing it only adds cost.
        assert!(result.access_list.0.is_empty(), "{:?}", result.access_list);
    }

    #[reth_concurrency::test]
    async fn simulate_roots_include_overrides_across_blocks() {
        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        let added = Address::repeat_byte(0xbb);
        let absent = Address::repeat_byte(0xcc);
        let slot = |n: u64| B256::from(U256::from(n));
        let genesis = Genesis::default()
            .with_gas_limit(30_000_000)
            .with_base_fee(Some(0))
            .extend_accounts([
                (sender, GenesisAccount::default().with_balance(U256::from(1_000_000))),
                (
                    contract,
                    GenesisAccount::default()
                        .with_nonce(Some(1))
                        .with_storage(Some([(slot(0), slot(1)), (slot(1), slot(2))].into())),
                ),
            ])
            // Enough unrelated accounts for the trie to have branch nodes that a root can reuse.
            .extend_accounts((0..1024u64).map(|i| {
                (
                    Address::from_word(B256::from(U256::from(0x10000 + i))),
                    GenesisAccount::default().with_balance(U256::ONE),
                )
            }));
        let chain_spec = Arc::new(
            ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis.clone()).build(),
        );
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();
        let provider = BlockchainProvider::new(factory).unwrap();
        let api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .compute_state_root_for_eth_simulate(true)
        .build();
        // The first block leaves the overridden accounts untouched. The second replaces storage
        // (including a slot introduced by the first override), then execution overwrites slot zero.
        // The final requested block executes against the same account again after two fillers.
        let code = alloy_primitives::bytes!("600960005500");
        let first = SimBlock {
            state_overrides: Some(StateOverride::from_iter([
                (
                    contract,
                    AccountOverride {
                        balance: Some(U256::from(7)),
                        nonce: Some(2),
                        code: Some(code.clone()),
                        state_diff: Some(std::iter::once((slot(2), slot(3))).collect()),
                        ..Default::default()
                    },
                ),
                (added, AccountOverride { balance: Some(U256::from(4)), ..Default::default() }),
                // An empty override leaves an absent account absent, so it must not reach the
                // root.
                (absent, AccountOverride::default()),
            ])),
            ..Default::default()
        };
        let second = SimBlock {
            state_overrides: Some(StateOverride::from_iter([(
                contract,
                AccountOverride {
                    state: Some(std::iter::once((slot(0), slot(5))).collect()),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        }
        .call(
            TransactionRequest::default()
                .with_from(sender)
                .with_to(contract)
                .with_nonce(0)
                .with_gas_limit(100_000)
                .with_gas_price(0),
        );
        let third = SimBlock::default()
            .with_block_overrides(BlockOverrides {
                number: Some(U256::from(5)),
                ..Default::default()
            })
            .call(
                TransactionRequest::default()
                    .with_from(sender)
                    .with_to(contract)
                    .with_nonce(1)
                    .with_gas_limit(100_000)
                    .with_gas_price(0),
            );
        let blocks = EthCall::simulate_v1(
            &api,
            SimulatePayload {
                validation: true,
                block_state_calls: vec![first, second, third],
                ..Default::default()
            },
            None,
        )
        .await
        .unwrap();
        assert!(blocks[1].calls[0].status);
        assert_eq!(blocks.len(), 5);
        assert!(blocks[2].calls.is_empty());
        assert!(blocks[3].calls.is_empty());
        assert!(blocks[4].calls[0].status);

        // Genesis trie construction supplies an independent root for the expected full state.
        for (index, (nonce, storage)) in [
            (0, [(slot(0), slot(1)), (slot(1), slot(2)), (slot(2), slot(3))].into_iter().collect()),
            (1, std::iter::once((slot(0), slot(9))).collect()),
            (1, std::iter::once((slot(0), slot(9))).collect()),
            (1, std::iter::once((slot(0), slot(9))).collect()),
            (2, std::iter::once((slot(0), slot(9))).collect()),
        ]
        .into_iter()
        .enumerate()
        {
            let expected = genesis.clone().extend_accounts([
                (
                    sender,
                    GenesisAccount::default()
                        .with_balance(U256::from(1_000_000))
                        .with_nonce(Some(nonce)),
                ),
                (
                    contract,
                    GenesisAccount::default()
                        .with_balance(U256::from(7))
                        .with_nonce(Some(2))
                        .with_code(Some(code.clone()))
                        .with_storage(Some(storage)),
                ),
                (added, GenesisAccount::default().with_balance(U256::from(4))),
            ]);
            let expected = ChainSpecBuilder::mainnet().cancun_activated().genesis(expected).build();
            assert_eq!(blocks[index].inner.header.state_root, expected.genesis_header().state_root);
        }
    }

    #[reth_concurrency::test]
    async fn blob_call_allowance_reserves_maximum_fee() {
        let sender = Address::repeat_byte(0x11);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        let api = build_test_eth_api(provider);
        let env = api.evm_config().evm_env(&Header::default()).unwrap();
        let allowance = |balance, value| {
            let mut db = CacheDB::default();
            db.insert_account_info(&sender, AccountInfo { balance, ..Default::default() });
            let request = TransactionRequest {
                max_fee_per_gas: Some(10),
                max_priority_fee_per_gas: Some(10),
                max_fee_per_blob_gas: Some(3),
                blob_versioned_hashes: Some(vec![B256::repeat_byte(1)]),
                value: Some(value),
                ..TransactionRequest::default()
                    .with_from(sender)
                    .with_to(Address::repeat_byte(0xaa))
            };
            let tx = api.create_txn_env(&env, request, &mut db).unwrap();
            api.caller_gas_allowance(&mut db, &env, &tx)
        };
        let value = U256::from(1_000);
        let blob_fee = U256::from(DATA_GAS_PER_BLOB * 3);

        assert_eq!(
            allowance(U256::from(1_000_000), value).unwrap(),
            (1_000_000 - 1_000 - DATA_GAS_PER_BLOB * 3) / 10
        );
        for (balance, value) in [(value + blob_fee - U256::ONE, value), (U256::MAX, U256::MAX)] {
            let err = allowance(balance, value).unwrap_err();
            assert!(
                matches!(
                    err.as_invalid_transaction(),
                    Some(RpcInvalidTransactionError::InsufficientFunds { cost, balance: actual })
                        if *cost == value.saturating_add(blob_fee) && *actual == balance
                ),
                "{err}"
            );
        }
    }

    #[reth_concurrency::test]
    async fn legacy_gas_price_prices_blob_call() {
        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(10),
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api(provider);
        let state_override = StateOverride::from_iter([
            (sender, AccountOverride { balance: Some(U256::MAX), ..Default::default() }),
            (
                contract,
                AccountOverride {
                    // Return GASPRICE.
                    code: Some(Bytes::from_static(&[0x3a, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3])),
                    ..Default::default()
                },
            ),
        ]);

        // A legacy gasPrice prices execution gas next to a blob fee cap, which alone prices none.
        for (gas_price, expected) in [(Some(20), 20), (None, 0)] {
            let request = TransactionRequest {
                gas: Some(100_000),
                gas_price,
                max_fee_per_blob_gas: Some(5),
                blob_versioned_hashes: Some(vec![B256::repeat_byte(1)]),
                ..TransactionRequest::default().with_from(sender).with_to(contract)
            };
            let output = EthCall::call(
                &api,
                request,
                Some(BlockId::latest()),
                EvmOverrides::state(Some(state_override.clone())),
            )
            .await
            .unwrap();
            assert_eq!(U256::from_be_slice(&output), U256::from(expected));
        }
    }

    #[reth_concurrency::test]
    async fn blob_call_with_authorization_list_is_rejected() {
        let sender = Address::repeat_byte(0x11);
        let contract = Address::repeat_byte(0xaa);
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().prague_activated().build());
        provider.add_block(
            B256::repeat_byte(0x42),
            Block {
                header: Header {
                    number: 1,
                    gas_limit: 30_000_000,
                    excess_blob_gas: Some(0),
                    ..Default::default()
                },
                body: BlockBody::default(),
            },
        );
        let api = build_test_eth_api(provider);
        let state_override = StateOverride::from_iter([
            (sender, AccountOverride { balance: Some(U256::MAX), ..Default::default() }),
            (
                contract,
                AccountOverride {
                    // Return BLOBHASH(0).
                    code: Some(Bytes::from_static(&[
                        0x5f, 0x49, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
                    ])),
                    ..Default::default()
                },
            ),
        ]);
        let authorization = Authorization {
            chain_id: U256::from(1),
            address: Address::repeat_byte(0xbb),
            nonce: 0,
        };
        let signature =
            sign_message(B256::repeat_byte(0x22), authorization.signature_hash()).unwrap();
        let authorization = authorization.into_signed(signature);

        // No transaction type carries both blobs and authorizations, so neither may be dropped.
        for gas_price in [Some(20), None] {
            let request = TransactionRequest {
                gas: Some(100_000),
                gas_price,
                max_fee_per_blob_gas: Some(5),
                blob_versioned_hashes: Some(vec![B256::repeat_byte(1)]),
                ..TransactionRequest::default().with_from(sender).with_to(contract)
            };
            let call = |request| {
                EthCall::call(
                    &api,
                    request,
                    Some(BlockId::latest()),
                    EvmOverrides::state(Some(state_override.clone())),
                )
            };
            let output = call(request.clone()).await.unwrap();
            assert_eq!(B256::from_slice(&output), B256::repeat_byte(1));

            let err = call(TransactionRequest {
                authorization_list: Some(vec![authorization.clone()]),
                ..request
            })
            .await
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    EthApiError::InvalidTransaction(
                        RpcInvalidTransactionError::AuthorizationListInvalidFields
                    )
                ),
                "{err:?}"
            );
        }
    }

    #[reth_concurrency::test]
    async fn lookups_by_tx_hash_match_block_lookups() {
        let chain_spec = Arc::new(ChainSpecBuilder::mainnet().genesis(Genesis::default()).build());
        let mut rng = generators::rng();
        for (settings, prune_senders) in [
            (StorageSettings::v2(), false),
            (StorageSettings::v1(), false),
            (StorageSettings::v1(), true),
        ] {
            let factory = create_test_provider_factory_with_chain_spec(chain_spec.clone());
            let mut parent = init_genesis_with_settings(&factory, settings).unwrap();
            // Block 2 starts at a non-zero tx number.
            let blocks = (1..=2)
                .map(|number| {
                    let block = random_block(
                        &mut rng,
                        number,
                        BlockParams {
                            parent: Some(parent),
                            tx_count: Some(3),
                            ommers_count: Some(0),
                            ..Default::default()
                        },
                    );
                    parent = block.hash();
                    block.try_recover().unwrap()
                })
                .collect::<Vec<_>>();
            let receipts = blocks
                .iter()
                .map(|block| {
                    let mut cumulative_gas_used = 0;
                    block
                        .body()
                        .transactions
                        .iter()
                        .map(|tx| {
                            let mut receipt = random_receipt(&mut rng, tx, Some(2), None);
                            cumulative_gas_used += receipt.cumulative_gas_used;
                            receipt.cumulative_gas_used = cumulative_gas_used;
                            receipt
                        })
                        .collect()
                })
                .collect();

            let provider_rw = factory.provider_rw().unwrap();
            provider_rw
                .append_blocks_with_state(
                    blocks.clone(),
                    &ExecutionOutcome { first_block: 1, receipts, ..Default::default() },
                    Default::default(),
                )
                .unwrap();
            if prune_senders {
                provider_rw.tx_ref().clear::<tables::TransactionSenders>().unwrap();
            }
            provider_rw.update_pipeline_stages(2, false).unwrap();
            provider_rw.commit().unwrap();

            let api = build_test_eth_api(BlockchainProvider::new(factory).unwrap());
            for block in &blocks {
                let mut by_hash = Vec::new();
                for (sender, tx) in block.transactions_with_sender() {
                    let tx = EthTransactions::transaction_by_hash(&api, *tx.tx_hash())
                        .await
                        .unwrap()
                        .unwrap()
                        .into_transaction(api.converter())
                        .unwrap();
                    assert_eq!(tx.inner.signer(), *sender);
                    let (_, _, stored_sender) = api
                        .provider()
                        .transaction_by_hash_with_meta_and_sender(*tx.inner.tx_hash())
                        .unwrap()
                        .unwrap();
                    assert_eq!(stored_sender, (!prune_senders).then_some(*sender));
                    let receipt = EthTransactions::transaction_receipt(&api, *tx.inner.tx_hash())
                        .await
                        .unwrap()
                        .unwrap();
                    by_hash.push((tx, receipt));
                }
                assert!(api.cache().get_maybe_block(block.hash()).await.unwrap().is_none());

                let block_receipts =
                    EthBlocks::block_receipts(&api, block.hash().into()).await.unwrap().unwrap();
                for (index, (tx, receipt)) in by_hash.into_iter().enumerate() {
                    assert_eq!(
                        EthTransactions::transaction_by_block_and_tx_index(
                            &api,
                            block.hash().into(),
                            index
                        )
                        .await
                        .unwrap(),
                        Some(tx)
                    );
                    assert_eq!(receipt, block_receipts[index]);
                }
            }
            assert_eq!(
                EthTransactions::transaction_receipt(&api, B256::random()).await.unwrap(),
                None
            );

            // A block that is missing some of its receipts has no receipt for any transaction.
            let provider = api.provider().clone();
            let static_files = provider.static_file_provider();
            let mut receipts_writer =
                static_files.latest_writer(StaticFileSegment::Receipts).unwrap();
            receipts_writer.prune_receipts(1, 2).unwrap();
            receipts_writer.commit().unwrap();
            drop(receipts_writer);
            let api = build_test_eth_api(provider);
            for tx in &blocks[1].body().transactions {
                assert_eq!(
                    EthTransactions::transaction_receipt(&api, *tx.tx_hash()).await.unwrap(),
                    None
                );
            }
            assert!(EthTransactions::transaction_receipt(
                &api,
                *blocks[0].body().transactions[0].tx_hash()
            )
            .await
            .unwrap()
            .is_some());
            // Missing receipts without a prune checkpoint are not evidence of pruning.
            assert_eq!(
                EthBlocks::block_receipts(&api, blocks[1].hash().into()).await.unwrap(),
                None
            );
        }
    }

    fn eth_api_with_pruned_receipts() -> (
        FakeEthApi<BlockchainProvider<MockNodeTypesWithDB>>,
        Vec<RecoveredBlock<Block<TransactionSigned>>>,
    ) {
        let chain_spec = Arc::new(ChainSpecBuilder::mainnet().genesis(Genesis::default()).build());
        let mut rng = generators::rng();
        // Receipts pruning keeps v1 receipts in the database.
        let factory =
            create_test_provider_factory_with_chain_spec(chain_spec).with_prune_modes(PruneModes {
                receipts: Some(PruneMode::Before(2)),
                ..Default::default()
            });
        let mut parent = init_genesis_with_settings(&factory, StorageSettings::v1()).unwrap();
        let blocks = (1..=3)
            .map(|number| {
                let block = random_block(
                    &mut rng,
                    number,
                    BlockParams {
                        parent: Some(parent),
                        tx_count: Some(3),
                        ommers_count: Some(0),
                        ..Default::default()
                    },
                );
                parent = block.hash();
                block.try_recover().unwrap()
            })
            .collect::<Vec<_>>();
        let receipts = blocks
            .iter()
            .map(|block| {
                let mut cumulative_gas_used = 0;
                block
                    .body()
                    .transactions
                    .iter()
                    .map(|tx| {
                        let mut receipt = random_receipt(&mut rng, tx, Some(2), None);
                        cumulative_gas_used += receipt.cumulative_gas_used;
                        receipt.cumulative_gas_used = cumulative_gas_used;
                        receipt
                    })
                    .collect()
            })
            .collect();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .append_blocks_with_state(
                blocks.clone(),
                &ExecutionOutcome { first_block: 1, receipts, ..Default::default() },
                Default::default(),
            )
            .unwrap();
        // Prune block 1 (transactions 0 to 2) and stop inside block 2 (transactions 3 to 5).
        for tx_number in 0..5 {
            provider_rw.tx_ref().delete::<tables::Receipts>(tx_number, None).unwrap();
        }
        provider_rw
            .save_prune_checkpoint(
                PruneSegment::Receipts,
                PruneCheckpoint {
                    block_number: Some(1),
                    tx_number: Some(4),
                    prune_mode: PruneMode::Before(2),
                },
            )
            .unwrap();
        provider_rw.update_pipeline_stages(3, false).unwrap();
        provider_rw.commit().unwrap();

        (build_test_eth_api(BlockchainProvider::new(factory).unwrap()), blocks)
    }

    #[reth_concurrency::test]
    async fn transaction_receipt_reports_pruned_receipts() {
        let (api, blocks) = eth_api_with_pruned_receipts();
        let receipt = |hash| {
            <EthApi<_, _> as EthApiServer<_, _, _, _, _, _>>::transaction_receipt(&api, hash)
        };

        let err = receipt(*blocks[0].body().transactions[0].tx_hash()).await.unwrap_err();
        assert_eq!(err.code(), EthRpcErrorCode::PrunedHistory.code());
        assert_eq!(err.message(), "pruned history unavailable: requested 1, earliest available 3");
        let err = receipt(*blocks[1].body().transactions[0].tx_hash()).await.unwrap_err();
        assert_eq!(err.code(), EthRpcErrorCode::PrunedHistory.code());
        assert_eq!(err.message(), "pruned history unavailable: requested 2, earliest available 3");
        assert!(receipt(*blocks[2].body().transactions[0].tx_hash()).await.unwrap().is_some());
        assert_eq!(receipt(B256::random()).await.unwrap(), None);
    }

    #[reth_concurrency::test]
    async fn block_receipts_report_pruned_receipts() {
        let (api, blocks) = eth_api_with_pruned_receipts();
        let receipts = |id| EthApiServer::block_receipts(&api, id);

        for id in [BlockId::number(99), BlockId::hash(B256::random())] {
            assert_eq!(receipts(id).await.unwrap(), None);
        }
        for id in [BlockId::number(0), BlockId::hash(blocks[0].parent_hash())] {
            assert_eq!(receipts(id).await.unwrap(), Some(vec![]));
        }
        for id in [BlockId::number(3), BlockId::hash(blocks[2].hash())] {
            let actual = receipts(id).await.unwrap().unwrap();
            assert_eq!(actual.len(), 3);
            for (receipt, tx) in actual.iter().zip(&blocks[2].body().transactions) {
                assert_eq!(receipt.transaction_hash, *tx.tx_hash());
            }
        }
        for block in &blocks[..2] {
            let number = block.number();
            for id in [BlockId::number(number), BlockId::hash(block.hash())] {
                let err = receipts(id).await.unwrap_err();
                assert_eq!(err.code(), EthRpcErrorCode::PrunedHistory.code());
                assert_eq!(
                    err.message(),
                    format!("pruned history unavailable: requested {number}, earliest available 3")
                );
            }
        }
    }

    #[reth_concurrency::test]
    async fn transaction_batcher_reports_admission_errors() {
        let api = EthApiBuilder::new(
            MockEthProvider::default(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::mainnet(),
        )
        .tx_admission_limits(BatchTxLimits { max_transactions: 0, max_size_bytes: 1024 })
        .build();
        for (size, code, message) in [
            (1, SERVER_IS_BUSY_CODE, "Transaction batcher capacity exceeded".to_owned()),
            (
                1025,
                EthRpcErrorCode::TransactionRejected.code(),
                "Transaction admission size 1025 exceeds limit 1024".to_owned(),
            ),
            (
                usize::MAX,
                EthRpcErrorCode::TransactionRejected.code(),
                format!("Transaction admission size {} exceeds limit 1024", usize::MAX),
            ),
        ] {
            let err = api
                .inner
                .add_pool_transaction(
                    TransactionOrigin::Local,
                    MockTransaction::legacy().with_size(size),
                )
                .await
                .unwrap_err()
                .into_rpc_err();
            assert_eq!(err.code(), code);
            assert_eq!(err.message(), message);
        }
        let closed = EthApiError::from(BatchTxSendError::Closed).into_rpc_err();
        assert_eq!(closed.code(), INTERNAL_ERROR_CODE);
        assert_eq!(closed.message(), "Batch transaction sender channel closed");
    }

    #[reth_concurrency::test]
    async fn fee_history_rpc_bounds_percentiles_with_configured_limit() {
        for max in [0, 1, MAX_REWARD_PERCENTILE_COUNT, MAX_REWARD_PERCENTILE_COUNT + 1] {
            let provider = NoopProvider::<ChainSpec>::default();
            let api = EthApiBuilder::new(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            )
            .gas_oracle_config(GasPriceOracleConfig {
                max_reward_percentile_count: max,
                ..Default::default()
            })
            .build();
            let module = EthApiServer::into_rpc(api);

            for (block_count, count, invalid) in [
                ("0x0", max.min(MAX_REWARD_PERCENTILE_COUNT), false),
                ("0x1", max.min(MAX_REWARD_PERCENTILE_COUNT) + 1, true),
                ("0x0", MAX_REWARD_PERCENTILE_COUNT + 1, true),
            ] {
                let request = serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "eth_feeHistory",
                    "params": [block_count, "latest", vec![0.0; count as usize]],
                });
                let (response, _) = module.raw_json_request(&request.to_string(), 1).await.unwrap();
                let response = serde_json::from_str::<serde_json::Value>(&response).unwrap();
                if invalid {
                    let message = if count > MAX_REWARD_PERCENTILE_COUNT {
                        "invalid reward percentiles at line 1 column 405"
                    } else {
                        "invalid reward percentiles"
                    };
                    assert_eq!(
                        response["error"],
                        serde_json::json!({
                            "code": INVALID_PARAMS_CODE, "message": message,
                        })
                    );
                } else {
                    assert_eq!(
                        response["result"],
                        serde_json::to_value(FeeHistory::default()).unwrap()
                    );
                }
            }
        }
    }

    #[reth_concurrency::test]
    async fn fee_history_rpc_preserves_percentile_validation() {
        let module = EthApiServer::into_rpc(build_test_eth_api(NoopProvider::default()));
        for percentiles in [vec![-1.0], vec![101.0], vec![50.0, 0.0]] {
            let request = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_feeHistory",
                "params": ["0x1", "latest", percentiles],
            });
            let (response, _) = module.raw_json_request(&request.to_string(), 1).await.unwrap();
            let response = serde_json::from_str::<serde_json::Value>(&response).unwrap();
            assert_eq!(
                response["error"],
                serde_json::json!({
                    "code": INVALID_PARAMS_CODE, "message": "invalid reward percentiles",
                })
            );
        }
    }

    #[reth_concurrency::test]
    async fn simulate_roots_include_system_changes_in_filler_blocks() {
        let overridden = Address::repeat_byte(0xbb);
        // Slots the simulation never writes, so the storage trie has reusable branch nodes too.
        let existing = (0..1024)
            .map(|i| (B256::from(U256::from(20_000 + i)), B256::with_last_byte(1)))
            .collect::<BTreeMap<_, _>>();
        let genesis = Genesis::default()
            .with_gas_limit(30_000_000)
            .with_base_fee(Some(0))
            .extend_accounts([(
                BEACON_ROOTS_ADDRESS,
                GenesisAccount::default()
                    .with_nonce(Some(1))
                    .with_code(Some(BEACON_ROOTS_CODE.clone()))
                    .with_storage(Some(existing.clone())),
            )])
            // Enough unrelated accounts for the trie to have branch nodes that a root can reuse.
            .extend_accounts((0..1024u64).map(|i| {
                (
                    Address::from_word(B256::from(U256::from(0x10000 + i))),
                    GenesisAccount::default().with_balance(U256::ONE),
                )
            }));
        for settings in [StorageSettings::v1(), StorageSettings::v2()] {
            let chain_spec = Arc::new(
                ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis.clone()).build(),
            );
            let factory = create_test_provider_factory_with_chain_spec(chain_spec);
            init_genesis_with_settings(&factory, settings).unwrap();
            let provider = BlockchainProvider::new(factory).unwrap();
            let api = EthApiBuilder::new(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            )
            .compute_state_root_for_eth_simulate(true)
            .build();
            let blocks = EthCall::simulate_v1(
                &api,
                SimulatePayload {
                    block_state_calls: vec![
                        SimBlock::default().with_state_overrides(StateOverride::from_iter([(
                            overridden,
                            AccountOverride::default().with_balance(U256::ONE),
                        )])),
                        SimBlock::default().with_block_overrides(BlockOverrides {
                            number: Some(U256::from(8)),
                            ..Default::default()
                        }),
                    ],
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
            assert_eq!(blocks.len(), 8);

            let mut storage = existing.clone();
            for block in blocks {
                // The beacon root is zero, so only the timestamp slot is non-zero.
                let timestamp = B256::from(U256::from(block.inner.header.timestamp));
                storage.insert(timestamp, timestamp);
                let mut expected = genesis.clone().extend_accounts([(
                    overridden,
                    GenesisAccount::default().with_balance(U256::ONE),
                )]);
                expected.alloc.get_mut(&BEACON_ROOTS_ADDRESS).unwrap().storage =
                    Some(storage.clone());
                let expected =
                    ChainSpecBuilder::mainnet().cancun_activated().genesis(expected).build();
                assert_eq!(block.inner.header.state_root, expected.genesis_header().state_root);
            }
        }
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn rpc_methods_apply_evm_memory_limit() {
        let contract = Address::repeat_byte(0xaa);
        let tx = sign_tx_with_key_pair(
            generate_key(&mut generators::rng()),
            reth_ethereum_primitives::Transaction::Eip1559(TxEip1559 {
                chain_id: 1,
                nonce: 0,
                gas_limit: 100_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1_000_000_000,
                to: TxKind::Call(contract),
                ..Default::default()
            }),
        );
        let sender = tx.recover_signer().unwrap();
        let raw_tx = Bytes::from(tx.encoded_2718());
        // PUSH2 0x0400 MLOAD STOP: expands memory to 1056 bytes, above the 1024 byte limit.
        let code = alloy_primitives::bytes!("6104005100");
        let genesis = Genesis::default()
            .with_gas_limit(30_000_000)
            .with_base_fee(Some(1_000_000_000))
            .extend_accounts([
                (sender, GenesisAccount::default().with_balance(U256::from(10u128.pow(18)))),
                (contract, GenesisAccount::default().with_code(Some(code))),
            ]);
        let chain_spec =
            Arc::new(ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis).build());
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();
        let provider = BlockchainProvider::new(factory).unwrap();
        let request = TransactionRequest::default()
            .with_from(sender)
            .with_to(contract)
            .with_gas_limit(100_000);
        let memory_limit_error = RpcInvalidTransactionError::MemoryLimitOutOfGas.to_string();

        // The default limit is the control: every method succeeds, so a failure under the lowered
        // limit comes from the limit and not from the gas.
        for limited in [false, true] {
            let mut builder = EthApiBuilder::new(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            );
            if limited {
                builder = builder.evm_memory_limit(1024);
            }
            let api = builder.build();

            let call = EthCall::call(&api, request.clone(), None, Default::default()).await;
            assert_eq!(
                call.err().map(|err| err.to_string()),
                limited.then(|| memory_limit_error.clone())
            );

            let estimate = EthCall::estimate_gas_at(
                &api,
                request.clone(),
                BlockId::latest(),
                Default::default(),
            )
            .await;
            assert_eq!(
                estimate.err().map(|err| err.to_string()),
                limited.then(|| memory_limit_error.clone())
            );

            let payload = SimulatePayload {
                block_state_calls: vec![SimBlock::default().call(request.clone())],
                ..Default::default()
            };
            let blocks = EthCall::simulate_v1(&api, payload, None).await.unwrap();
            let result = &blocks[0].calls[0];
            assert_eq!(result.status, !limited);
            assert_eq!(
                result.error.as_ref().map(|err| err.message.clone()),
                limited.then(|| memory_limit_error.clone())
            );

            let bundle_api = EthBundle::new(api.clone(), BlockingTaskGuard::new(4));
            let response = bundle_api
                .call_bundle(EthCallBundle {
                    txs: vec![raw_tx.clone()],
                    block_number: 1,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_eq!(response.results[0].revert.is_some(), limited);

            let sim_bundle_api = EthSimBundle::new(api.clone(), BlockingTaskGuard::new(4));
            let bundle = MevSendBundle {
                protocol_version: ProtocolVersion::V0_1,
                inclusion: Inclusion::at_block(1),
                bundle_body: vec![BundleItem::Tx { tx: raw_tx.clone(), can_revert: false }],
                validity: None,
                privacy: None,
            };
            let sim_bundle =
                sim_bundle_api.sim_bundle(bundle.into(), SimBundleOverrides::default()).await;
            assert_eq!(
                sim_bundle.err().map(|err| err.message().to_string()),
                limited.then(|| EthSimBundleError::BundleTransactionFailed.to_string())
            );

            let trace_api =
                crate::TraceApi::new(api, BlockingTaskGuard::new(1), EthConfig::default());
            let traces = trace_api
                .trace_raw_transaction(
                    raw_tx.clone(),
                    std::iter::once(TraceType::Trace).collect(),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(traces.trace[0].error.as_deref(), limited.then_some("Out of gas"));
        }
    }

    /// `eth_simulateV1` holds one permit from decoding through the blocking task that runs the
    /// simulation, so a queued request cannot decode while that task still runs.
    #[reth_concurrency::test]
    async fn simulate_permit_stays_with_blocking_task() {
        let provider = MockEthProvider::default();
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        provider.add_block(header.hash_slow(), Block { header, body: BlockBody::default() });
        let api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .proof_permits(1)
        .max_simulate_blocks(1)
        .build();
        let payload = SimulatePayload {
            block_state_calls: vec![SimBlock::default()
                .call(TransactionRequest::default().with_to(Address::repeat_byte(0x42)))],
            ..Default::default()
        };
        let payload = serde_json::from_value(serde_json::to_value(payload).unwrap()).unwrap();
        // Decoding rejects this payload, so it finishes as soon as it holds the permit.
        let too_many_blocks =
            serde_json::from_value(serde_json::json!({ "blockStateCalls": [{}, {}] })).unwrap();

        // Both requests queue behind a held permit, so the first one decodes first.
        let held = api.tracing_task_guard().clone().acquire_owned().await.unwrap();
        let mut request = Box::pin(EthApiServer::simulate_v1(&api, payload, None));
        let mut queued = Box::pin(EthApiServer::simulate_v1(&api, too_many_blocks, None));
        assert!(futures::poll!(&mut request).is_pending());
        assert!(futures::poll!(&mut queued).is_pending());
        drop(held);

        // The blocking task resolves the simulation's state itself, so the paused lookup shows
        // that it started and stalls it there.
        let (started, resume) = provider.pause_next_state_lookup();
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            reth_concurrency::_async::select! {
                _ = &mut request => panic!("request finished before its blocking task paused"),
                _ = started => {}
            }
        })
        .await
        .unwrap();
        drop(request);
        assert!(futures::poll!(&mut queued).is_pending());

        resume.send(()).unwrap();
        // Decodes once the simulation has exited and released its permit.
        let err = reth_concurrency::_async::time::timeout(Duration::from_secs(5), queued)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            err,
            jsonrpsee::types::ErrorObjectOwned::from(EthApiError::other(
                EthSimulateError::TooManyBlocks
            ))
        );
    }
}
