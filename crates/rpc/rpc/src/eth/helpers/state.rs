//! Contains RPC handler implementations specific to state.

use crate::EthApi;
use alloy_eips::BlockId;
use alloy_primitives::{Address, U256};
use reth_rpc_convert::RpcConvert;
use reth_rpc_eth_api::{
    helpers::{EthState, LoadPendingBlock, LoadState, SpawnBlocking},
    FromEthApiError, RpcNodeCore,
};
use reth_rpc_eth_types::EthApiError;
use reth_storage_api::StateProviderFactory;

impl<N, Rpc> EthState for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = EthApiError>,
    Self: LoadPendingBlock,
{
}

impl<N, Rpc> LoadState for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives>,
    Self: LoadPendingBlock,
{
    /// Reads the nonce from the provider's state instead of a locally built pending block.
    ///
    /// A local pending block only applies pool transactions on top of the latest state, and the
    /// pool lookup for the pending tag already accounts for the sender's transactions, so
    /// building the block and its state overlay only to read one nonce is redundant.
    fn transaction_count(
        &self,
        address: Address,
        block_id: Option<BlockId>,
    ) -> impl Future<Output = Result<U256, Self::Error>> + Send
    where
        Self: SpawnBlocking,
    {
        let at = block_id.unwrap_or_default();
        self.spawn_blocking_io(move |this| {
            let state = if at.is_latest() {
                this.latest_state()?
            } else {
                this.provider().state_by_block_id(at).map_err(Self::Error::from_eth_err)?
            };
            this.transaction_count_with_state(address, at, &state)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eth::helpers::types::EthRpcConverter;
    use alloy_eips::BlockId;
    use alloy_network::TransactionBuilder;
    use alloy_primitives::{
        bytes,
        map::{AddressMap, B256Map},
        Address, StorageKey, StorageValue, B256, U256,
    };
    use alloy_rpc_types_eth::{
        simulate::{SimBlock, SimulatePayload},
        TransactionRequest,
    };
    use alloy_serde::JsonStorageKey;
    use reth_chainspec::ChainSpec;
    use reth_ethereum_primitives::{Block, EthPrimitives};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::{
        test_utils::{ExtendedAccount, MockEthProvider, NoopProvider},
        ChainSpecProvider,
    };
    use reth_rpc_eth_api::{
        helpers::{
            estimate::EstimateCall, pending_block::PendingEnvBuilder, Call, EthCall, EthState,
            LoadBlock, SpawnBlocking,
        },
        node::{RpcNodeCoreAdapter, RpcNodeCoreExt},
        EthApiTypes,
    };
    use reth_rpc_eth_types::{
        block::BlockAndReceipts, builder::config::PendingBlockKind, error::ToRpcError,
        simulate::EthSimulateError, EthApiSettings, EthStateCache, PendingBlock,
    };
    use reth_rpc_server_types::constants::DEFAULT_MAX_PROOF_SLOTS;
    use reth_storage_api::{StateProviderBox, StateProviderFactory};
    use reth_tasks::{
        pool::{BlockingTaskGuard, BlockingTaskPool},
        Runtime,
    };
    use reth_transaction_pool::{
        test_utils::{testing_pool, MockTransaction, TestPool},
        TransactionOrigin, TransactionPool,
    };
    use std::sync::Arc;
    use tokio::sync::{Mutex, Semaphore};

    fn noop_eth_api() -> EthApi<
        RpcNodeCoreAdapter<NoopProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    > {
        let provider = NoopProvider::default();
        let pool = testing_pool();
        let evm_config = EthEvmConfig::mainnet();

        EthApi::builder(provider, pool, NoopNetwork::default(), evm_config).build()
    }

    fn mock_eth_api(
        accounts: AddressMap<ExtendedAccount>,
    ) -> EthApi<
        RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    > {
        let pool = testing_pool();
        let mock_provider = MockEthProvider::default();

        let evm_config = EthEvmConfig::new(mock_provider.chain_spec());
        mock_provider.extend_accounts(accounts);

        EthApi::builder(mock_provider, pool, NoopNetwork::default(), evm_config).build()
    }

    #[reth_concurrency::test]
    async fn test_storage() {
        // === Noop ===
        let eth_api = noop_eth_api();
        let address = Address::random();
        let storage = eth_api.storage_at(address, U256::ZERO.into(), None).await.unwrap();
        assert_eq!(storage, U256::ZERO.to_be_bytes());

        // === Mock ===
        let storage_value = StorageValue::from(1337);
        let storage_key = StorageKey::random();
        let storage: B256Map<_> = core::iter::once((storage_key, storage_value)).collect();

        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::ZERO).extend_storage(storage),
        )]);
        let eth_api = mock_eth_api(accounts);

        let storage_key: U256 = storage_key.into();
        let storage = eth_api.storage_at(address, storage_key.into(), None).await.unwrap();
        assert_eq!(storage, storage_value.to_be_bytes());
    }

    #[reth_concurrency::test]
    async fn test_get_account_missing() {
        let eth_api = noop_eth_api();
        let address = Address::random();
        let account = eth_api.get_account(address, Default::default()).await.unwrap();
        assert!(account.is_none());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_get_proof_key_cap() {
        let eth_api = noop_eth_api();
        let address = Address::random();
        let keys = |len| vec![JsonStorageKey::from(B256::ZERO); len];

        assert!(eth_api.get_proof(address, keys(DEFAULT_MAX_PROOF_SLOTS), None).is_ok());

        let Err(err) = eth_api.get_proof(address, keys(DEFAULT_MAX_PROOF_SLOTS + 1), None) else {
            panic!("expected over-limit request to be rejected");
        };
        assert_eq!(err.to_string(), "storage key count 1025 exceeds limit 1024");
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_get_multi_proof_cap() {
        let eth_api = noop_eth_api();
        let address = Address::random();

        // Exactly at the limit, on both axes.
        let targets = vec![(address, vec![B256::ZERO; DEFAULT_MAX_PROOF_SLOTS])];
        assert!(eth_api.get_multi_proof(targets, None).is_ok());
        let targets = vec![(address, Vec::new()); DEFAULT_MAX_PROOF_SLOTS];
        assert!(eth_api.get_multi_proof(targets, None).is_ok());

        // Too many slots in a single target.
        let targets = vec![(address, vec![B256::ZERO; DEFAULT_MAX_PROOF_SLOTS + 1])];
        let Err(err) = eth_api.get_multi_proof(targets, None) else {
            panic!("expected over-limit request to be rejected");
        };
        assert_eq!(err.to_string(), "total slot count 1025 exceeds limit 1024");

        // Too many slots in total, spread across targets.
        let targets = vec![
            (address, vec![B256::ZERO; DEFAULT_MAX_PROOF_SLOTS]),
            (Address::random(), vec![B256::ZERO]),
        ];
        let Err(err) = eth_api.get_multi_proof(targets, None) else {
            panic!("expected over-limit request to be rejected");
        };
        assert_eq!(err.to_string(), "total slot count 1025 exceeds limit 1024");

        // Too many targets without any slots.
        let targets = vec![(address, Vec::new()); DEFAULT_MAX_PROOF_SLOTS + 1];
        let Err(err) = eth_api.get_multi_proof(targets, None) else {
            panic!("expected over-limit request to be rejected");
        };
        assert_eq!(err.to_string(), "target count 1025 exceeds limit 1024");
    }

    #[cfg(feature = "account-ext")]
    #[reth_concurrency::test]
    async fn test_get_account_extension() {
        let address = Address::random();
        let extension = reth_primitives_traits::AccountExtension::copy_from_slice(&[0x01]);
        let eth_api = mock_eth_api(AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::ZERO).with_extension(extension.clone()),
        )]));
        eth_api.provider().add_block(B256::ZERO, Block::default());

        // An account whose only non-default field is its extension still exists.
        let info = eth_api.get_account_info(address, Default::default()).await.unwrap();
        assert!(!info.is_empty());
        assert_eq!(info.extension, extension);
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["extension"], "0x01");
        assert_eq!(serde_json::from_value::<alloy_rpc_types_eth::AccountInfo>(json).unwrap(), info);

        let account = eth_api.get_account(address, Default::default()).await.unwrap().unwrap();
        assert_eq!(account.extension, extension);

        let missing =
            eth_api.get_account_info(Address::random(), Default::default()).await.unwrap();
        assert!(missing.is_empty());
        assert!(serde_json::to_value(missing).unwrap().get("extension").is_none());
    }

    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn pending_state_and_access_list_do_not_deadlock() {
        use std::time::Duration;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        let result = runtime.block_on(async {
            let address = Address::random();
            let accounts =
                AddressMap::from_iter([(address, ExtendedAccount::new(0, U256::from(1337)))]);
            let eth_api = mock_eth_api(accounts);
            // Use a block after access-list transactions became valid.
            let mut block = Block::default();
            block.header.number = 13_000_000;
            block.header.timestamp = 1_629_000_000;
            block.header.gas_limit = 30_000_000;
            block.header.base_fee_per_gas = Some(1_000_000_000);
            eth_api.provider().add_block(B256::ZERO, block);
            tokio::time::timeout(Duration::from_secs(10), async {
                let balance = eth_api.balance(address, Some(BlockId::pending())).await?;
                eth_api
                    .create_access_list_at(
                        TransactionRequest { gas_price: Some(0), ..Default::default() },
                        Some(BlockId::latest()),
                        None,
                    )
                    .await?;
                Ok::<_, EthApiError>(balance)
            })
            .await
        });
        // A deadlocked blocking thread would also block a regular runtime drop.
        runtime.shutdown_background();
        assert_eq!(
            result.expect("RPC timed out on one blocking thread").expect("RPC returned an error"),
            U256::from(1337)
        );
    }

    type MockEthApi = EthApi<
        RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    >;

    #[derive(Clone)]
    struct CustomPendingState {
        inner: MockEthApi,
        pending: Option<MockEthProvider>,
        block: Option<BlockAndReceipts<EthPrimitives>>,
    }

    impl EthApiTypes for CustomPendingState {
        type Error = EthApiError;
        type NetworkTypes = <MockEthApi as EthApiTypes>::NetworkTypes;
        type RpcConvert = <MockEthApi as EthApiTypes>::RpcConvert;

        fn eth_api_settings(&self) -> &EthApiSettings {
            self.inner.eth_api_settings()
        }

        fn converter(&self) -> &Self::RpcConvert {
            self.inner.converter()
        }
    }

    impl RpcNodeCore for CustomPendingState {
        type Primitives = <MockEthApi as RpcNodeCore>::Primitives;
        type Provider = <MockEthApi as RpcNodeCore>::Provider;
        type Pool = <MockEthApi as RpcNodeCore>::Pool;
        type Evm = <MockEthApi as RpcNodeCore>::Evm;
        type Network = <MockEthApi as RpcNodeCore>::Network;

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

    impl RpcNodeCoreExt for CustomPendingState {
        fn cache(&self) -> &EthStateCache<Self::Primitives> {
            self.inner.cache()
        }
    }

    impl SpawnBlocking for CustomPendingState {
        fn io_task_spawner(&self) -> &Runtime {
            self.inner.io_task_spawner()
        }

        fn tracing_task_pool(&self) -> &BlockingTaskPool {
            self.inner.tracing_task_pool()
        }

        fn tracing_task_guard(&self) -> &BlockingTaskGuard {
            self.inner.tracing_task_guard()
        }

        fn blocking_io_task_guard(&self) -> &Arc<Semaphore> {
            self.inner.blocking_io_task_guard()
        }
    }

    impl LoadPendingBlock for CustomPendingState {
        fn pending_block(&self) -> &Mutex<Option<PendingBlock<Self::Primitives>>> {
            self.inner.pending_block()
        }

        fn pending_env_builder(&self) -> &dyn PendingEnvBuilder<Self::Evm> {
            self.inner.pending_env_builder()
        }

        async fn local_pending_state(&self) -> Result<Option<StateProviderBox>, Self::Error> {
            Ok(self.pending.as_ref().map(StateProviderFactory::latest).transpose()?)
        }

        async fn local_pending_block(
            &self,
        ) -> Result<Option<BlockAndReceipts<Self::Primitives>>, Self::Error> {
            Ok(self.block.clone())
        }
    }

    impl LoadState for CustomPendingState {}

    impl EthState for CustomPendingState {}

    impl LoadBlock for CustomPendingState {}

    impl Call for CustomPendingState {}

    impl EstimateCall for CustomPendingState {}

    impl EthCall for CustomPendingState {}

    #[reth_concurrency::test]
    async fn pending_state_reads_use_existing_override() {
        let address = Address::random();
        let chain = AddressMap::from_iter([(address, ExtendedAccount::new(0, U256::from(1337)))]);
        let eth_api = mock_eth_api(chain);
        eth_api.provider().add_block(B256::ZERO, Block::default());

        let pending = MockEthProvider::default();
        pending.extend_accounts([(address, ExtendedAccount::new(0, U256::from(42)))]);
        let eth_api = CustomPendingState { inner: eth_api, pending: Some(pending), block: None };

        assert_eq!(
            eth_api.balance(address, Some(BlockId::pending())).await.unwrap(),
            U256::from(42)
        );
        assert_eq!(eth_api.balance(address, None).await.unwrap(), U256::from(1337));
    }

    #[reth_concurrency::test]
    async fn simulate_uses_custom_pending_block_and_state() {
        let inner = mock_eth_api(Default::default());
        let mut block = Block::default();
        block.header.number = 13_000_000;
        block.header.gas_limit = 30_000_000;
        block.header.base_fee_per_gas = Some(1);
        block.header.timestamp = 1_629_000_000;
        let mut replacement = block.clone();
        replacement.header.timestamp += 1;
        let block = Arc::new(RecoveredBlock::new_unhashed(block, Vec::new()));
        let hash = block.hash();
        let pending = MockEthProvider::default();
        pending.add_header(hash, block.header().clone());
        // Only the chain-specific pending state has this contract returning its balance.
        let contract = Address::repeat_byte(0xaa);
        pending.add_account(
            contract,
            ExtendedAccount::new(1, U256::from(42)).with_bytecode(bytes!("303160005260206000f3")),
        );
        let mut api = CustomPendingState {
            inner,
            pending: Some(pending),
            block: Some(BlockAndReceipts::new(block, Default::default())),
        };
        let payload = SimulatePayload::default()
            .extend(SimBlock::default().call(TransactionRequest::default().with_to(contract)));
        let result = api.simulate_v1(payload.clone(), Some(BlockId::pending())).await.unwrap();
        assert_eq!(result[0].inner.header.parent_hash, hash);
        assert_eq!(U256::from_be_slice(&result[0].calls[0].return_data), U256::from(42));

        // The local block changed after the chain opened its state.
        let replacement = Arc::new(RecoveredBlock::new_unhashed(replacement, Vec::new()));
        let hash = replacement.hash();
        api.block = Some(BlockAndReceipts::new(replacement.clone(), Default::default()));
        let err = api.simulate_v1(payload.clone(), Some(BlockId::pending())).await.unwrap_err();
        assert_eq!(
            jsonrpsee_types::ErrorObjectOwned::from(err),
            EthSimulateError::BlockNotFound { block: hash.into() }.to_rpc_error()
        );

        // Without a local overlay, the chain can return its latest canonical block.
        api.pending = None;
        api.provider().add_block(hash, replacement.clone_block());
        let result = api.simulate_v1(payload, Some(BlockId::pending())).await.unwrap();
        assert_eq!(result[0].inner.header.parent_hash, hash);
        assert!(result[0].calls[0].return_data.is_empty());
    }

    #[reth_concurrency::test]
    async fn simulate_requires_an_enabled_pending_parent() {
        let disabled = EthApi::builder(
            MockEthProvider::default(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::mainnet(),
        )
        .pending_block_kind(PendingBlockKind::None)
        .build();
        let missing = CustomPendingState {
            inner: mock_eth_api(Default::default()),
            pending: Some(MockEthProvider::default()),
            block: None,
        };
        let block = BlockId::pending();
        let payload = SimulatePayload::default().extend(SimBlock::default());
        for result in [
            disabled.simulate_v1(payload.clone(), Some(block)).await,
            missing.simulate_v1(payload, Some(block)).await,
        ] {
            assert_eq!(
                jsonrpsee_types::ErrorObjectOwned::from(result.unwrap_err()),
                EthSimulateError::BlockNotFound { block }.to_rpc_error()
            );
        }
    }

    #[reth_concurrency::test]
    async fn pending_transaction_count_skips_local_pending_block() {
        let address = Address::random();
        let accounts = AddressMap::from_iter([(address, ExtendedAccount::new(7, U256::ZERO))]);
        let eth_api = mock_eth_api(accounts);
        let mut block = Block::default();
        block.header.number = 13_000_000;
        block.header.timestamp = 1_629_000_000;
        block.header.gas_limit = 30_000_000;
        block.header.base_fee_per_gas = Some(1_000_000_000);
        eth_api.provider().add_block(B256::ZERO, block);

        let pending = Some(BlockId::pending());
        let count = EthState::transaction_count(&eth_api, address, pending).await.unwrap();
        assert_eq!(count, U256::from(7));

        // Nonces 7 and 8 follow the account nonce, nonce 10 is gapped.
        for nonce in [7, 8, 10] {
            let tx = MockTransaction::eip1559().with_sender(address).with_nonce(nonce);
            eth_api.pool().add_transaction(TransactionOrigin::External, tx).await.unwrap();
        }
        let count = EthState::transaction_count(&eth_api, address, pending).await.unwrap();
        assert_eq!(count, U256::from(9));
        assert_eq!(
            EthState::transaction_count(&eth_api, address, None).await.unwrap(),
            U256::from(7)
        );

        assert!(eth_api.pending_block().lock().await.is_none());
    }
}
