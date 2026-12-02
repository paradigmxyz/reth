use alloy_consensus::{transaction::TxHashRef, BlockHeader, Transaction as _};
use alloy_eips::{eip2718::Encodable2718, BlockId, BlockNumberOrTag};
use alloy_genesis::ChainConfig;
use alloy_primitives::{hex::decode, uint, Address, Bytes, B256, U256, U64};
use alloy_rlp::{Decodable, Encodable};
use alloy_rpc_types::BlockTransactionsKind;
use alloy_rpc_types_debug::ExecutionWitness;
use alloy_rpc_types_eth::{
    state::EvmOverrides, Account, AccountInfo, BlockError, Bundle, Index, StateContext,
};
use alloy_rpc_types_trace::{
    common::TraceResult,
    geth::{
        GethDebugBuiltInTracerType, GethDebugTracerConfig, GethDebugTracerType,
        GethDebugTracingCallOptions, GethDebugTracingOptions,
    },
};
use evm2::evm::StateChangeSource;
use evm2_inspectors::tracing::{
    DebugInspector, DebugInspectorError, DebugTrace, StructLogMode, TraceLimits,
    TransactionContext, DEFAULT_MAX_RECORDED_BYTES, KECCAK256_PREIMAGE_TRACER,
};
use futures::Stream;
use jsonrpsee::{core::RpcResult, PendingSubscriptionSink, SubscriptionMessage};
use parking_lot::RwLock;
use reth_chainspec::{ChainSpecProvider, EthereumHardforks};
use reth_engine_primitives::ConsensusEngineEvent;
use reth_errors::RethError;
use reth_evm::{
    execute::{BlockExecutor, BlockTransactionResult, Executor},
    witness::ExecutionWitnessRecord,
    BlockExecutionError, ConfigureEvm, DynDatabase, Evm, EvmEnv, EvmEnvFor,
};
use reth_primitives_traits::{
    Block as BlockTrait, BlockBody, BlockTy, ReceiptWithBloom, RecoveredBlock,
};
use reth_rpc_api::DebugApiServer;
use reth_rpc_convert::RpcTxReq;
use reth_rpc_eth_api::{
    helpers::{EthTransactions, TraceExt},
    AsEthApiError, CallManyRequest, FromEthApiError, FromEvmError, RpcConvert, RpcNodeCore,
};
use reth_rpc_eth_types::{
    memory_budget::{
        bytes_to_mib, calls_gas, execution_weight_mib, proof_weight_mib, state_override_weight_mib,
        traced_calls_bytes, Admission,
    },
    utils::CallManyBudget,
    EthApiError, StateCacheDb, TransactionSource,
};
use reth_rpc_server_types::{result::internal_rpc_err, ToRpcResult};
use reth_storage_api::{
    BlockIdReader, BlockReaderIdExt, HashedPostStateProvider, HeaderProvider, ProviderBlock,
    ReceiptProviderIdExt, StateProviderFactory, StateRootProvider, StorageRootProvider,
    TransactionVariant,
};
use reth_tasks::{cancel::is_cancelled, pool::BlockingTaskGuard, Runtime};
use reth_transaction_pool::TransactionPool;
use reth_trie_common::{
    root::storage_root_unsorted, updates::TrieUpdates, ExecutionWitnessMode, HashedPostState,
    HashedStorage,
};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::sync::{AcquireError, OwnedSemaphorePermit};
use tokio_stream::StreamExt;

#[cfg(feature = "js-tracer")]
use evm2_inspectors::tracing::js::JsInspectorInterrupt;
#[cfg(feature = "js-tracer")]
use jiff::fmt::friendly::SpanParser;

/// `debug` API implementation.
///
/// This type provides the functionality for handling `debug` related requests.
pub struct DebugApi<Eth: RpcNodeCore> {
    inner: Arc<DebugApiInner<Eth>>,
}

impl<Eth> DebugApi<Eth>
where
    Eth: RpcNodeCore,
{
    /// Create a new instance of the [`DebugApi`]
    pub fn new(
        eth_api: Eth,
        blocking_task_guard: BlockingTaskGuard,
        executor: &Runtime,
        mut stream: impl Stream<Item = ConsensusEngineEvent<Eth::Primitives>> + Send + Unpin + 'static,
    ) -> Self {
        let bad_block_store = BadBlockStore::default();
        let inner = Arc::new(DebugApiInner {
            eth_api,
            blocking_task_guard,
            task_spawner: executor.clone(),
            bad_block_store: bad_block_store.clone(),
        });

        // Spawn a task caching bad blocks
        executor.spawn_task(async move {
            while let Some(event) = stream.next().await {
                if let ConsensusEngineEvent::InvalidBlock { block, error } = event &&
                    let Ok(recovered) = RecoveredBlock::try_recover_sealed(*block)
                {
                    bad_block_store.insert(recovered, error);
                }
            }
        });

        Self { inner }
    }

    /// Access the underlying `Eth` API.
    pub fn eth_api(&self) -> &Eth {
        &self.inner.eth_api
    }

    /// Access the underlying provider.
    pub fn provider(&self) -> &Eth::Provider {
        self.inner.eth_api.provider()
    }
}

// === impl DebugApi ===

impl<Eth> DebugApi<Eth>
where
    Eth: TraceExt,
{
    /// Acquires a permit to execute a tracing call.
    async fn acquire_trace_permit(&self) -> Result<OwnedSemaphorePermit, AcquireError> {
        self.inner.blocking_task_guard.clone().acquire_owned().await
    }

    /// Takes a tracing permit together with `weight_mib` MiB of the memory budget, see
    /// [`SpawnBlocking::admit`](reth_rpc_eth_api::helpers::SpawnBlocking::admit).
    async fn admit_trace(&self, weight_mib: u64) -> Result<Admission, Eth::Error> {
        self.eth_api()
            .admit(self.inner.blocking_task_guard.semaphore(), weight_mib)
            .await
            .map_err(Eth::Error::from_eth_err)
    }

    /// Takes a tracing permit for looking up what a trace runs on, which [`Self::admit_holding`]
    /// then keeps for the trace.
    async fn lookup_permit(&self) -> Result<OwnedSemaphorePermit, Eth::Error> {
        self.acquire_trace_permit().await.map_err(|_| EthApiError::InternalEthError.into())
    }

    /// Admits a trace that holds the tracing `permit` it looked up its block or transaction
    /// under, see
    /// [`SpawnBlocking::admit_holding`](reth_rpc_eth_api::helpers::SpawnBlocking::admit_holding).
    async fn admit_holding(
        &self,
        permit: OwnedSemaphorePermit,
        weight_mib: u64,
    ) -> Result<Admission, Eth::Error> {
        self.eth_api()
            .admit_holding(permit, self.inner.blocking_task_guard.semaphore(), weight_mib)
            .await
            .map_err(Eth::Error::from_eth_err)
    }

    /// Traces every transaction of a block through the block executor, see
    /// [`Call::block_executor`](reth_rpc_eth_api::helpers::Call::block_executor), where `gas` is the
    /// most gas its transactions can use.
    ///
    /// A caller that looked up the block under a tracing permit passes it on, and the admission
    /// keeps it. The admission stays with the worker if the waiting request times out or is
    /// dropped.
    async fn trace_block(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        evm_env: EvmEnvFor<Eth::Evm>,
        opts: GethDebugTracingOptions,
        gas: u64,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<Vec<TraceResult<DebugTrace, String>>, Eth::Error> {
        let weight = geth_trace_weight_mib(
            &opts,
            gas,
            block.body().transactions().len() as u64,
            self.eth_api().eth_api_settings().max_trace_bytes,
            self.eth_api().eth_api_settings().max_response_size,
        );
        let admission = match permit {
            Some(permit) => self.admit_holding(permit, weight).await?,
            None => self.admit_trace(weight).await?,
        };
        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                let _admission = admission;
                let mut results = Vec::with_capacity(block.body().transactions().len());

                eth_api.apply_pre_execution_changes(&block, &mut db)?;

                let block_env = *evm_env.block_env();

                let mut transactions = block.transactions_recovered().enumerate().peekable();
                let trace_limits = eth_api.trace_limits();
                let inspector = new_debug_inspector(opts).map_err(Eth::Error::from_eth_err)?;
                let mut response =
                    ResponseBudget::new(&inspector, eth_api.eth_api_settings().max_response_size);
                let mut inspector = inspector.with_limits(response.limit(trace_limits));
                let mut executor = eth_api.block_executor(&block, &mut db, evm_env)?;
                while let Some((index, tx)) = transactions.next() {
                    if is_cancelled() {
                        return Err(EthApiError::InternalEthError.into())
                    }
                    let tx_hash = *tx.tx_hash();
                    let tx_env = eth_api.evm_config().tx_env(tx.cloned());

                    let (next_inspector, output) = executor
                        .inspect_transaction_without_commit(tx, inspector)
                        .map_err(Eth::Error::from_evm_err)?;
                    inspector = next_inspector;
                    let result = inspector
                        .get_trace(
                            Some(TransactionContext {
                                block_hash: Some(block.hash()),
                                tx_hash: Some(tx_hash),
                                tx_index: Some(index),
                            }),
                            &tx_env,
                            &block_env,
                            output.result(),
                            executor.evm_mut().state_db_mut(),
                        )
                        .map_err(Eth::Error::from_eth_err)?;
                    response.charge(&inspector);

                    results.push(TraceResult::Success { result, tx_hash: Some(tx_hash) });
                    if transactions.peek().is_some() {
                        inspector.fuse().map_err(Eth::Error::from_eth_err)?;
                        inspector.set_limits(response.limit(trace_limits));
                        // need to apply the state changes of this transaction before executing the
                        // next transaction
                        executor.commit_transaction(output).map_err(Eth::Error::from_evm_err)?;
                    }
                }

                Ok(results)
            })
            .await
    }

    /// Traces a block for `traceChain`, preserving transaction-level tracing failures in the
    /// subscription result instead of failing the entire range.
    async fn trace_chain_block(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<Option<TraceResult<DebugTrace, String>>>, Eth::Error> {
        let evm_env = self.eth_api().evm_env_for_header(block.sealed_block().sealed_header())?;

        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                let tx_count = block.body().transactions().len();
                let mut results = Vec::with_capacity(tx_count);

                eth_api.apply_pre_execution_changes(&block, &mut db)?;

                let block_env = *evm_env.block_env();
                let mut transactions = block.transactions_recovered().enumerate().peekable();
                // Notifications are not bound by the response size limit, so only the trace byte
                // limit of each transaction applies.
                let mut inspector = match new_debug_inspector(opts) {
                    Ok(inspector) => inspector.with_limits(eth_api.trace_limits()),
                    Err(err) => {
                        if let Some((_, tx)) = transactions.peek() {
                            results.push(Some(TraceResult::Error {
                                error: err.to_string(),
                                tx_hash: Some(*tx.tx_hash()),
                            }));
                        }
                        results.resize(tx_count, None);
                        return Ok(results)
                    }
                };
                let mut executor = eth_api.block_executor(&block, &mut db, evm_env)?;

                while let Some((index, tx)) = transactions.next() {
                    let tx_hash = *tx.tx_hash();
                    let tx_env = eth_api.evm_config().tx_env(tx.cloned());
                    let output = match executor.inspect_transaction_without_commit(tx, inspector) {
                        Ok((next_inspector, output)) => {
                            inspector = next_inspector;
                            output
                        }
                        Err(err) => {
                            results.push(Some(TraceResult::Error {
                                error: err.to_string(),
                                tx_hash: Some(tx_hash),
                            }));
                            break
                        }
                    };

                    let result = match inspector.get_trace(
                        Some(TransactionContext {
                            block_hash: Some(block.hash()),
                            tx_hash: Some(tx_hash),
                            tx_index: Some(index),
                        }),
                        &tx_env,
                        &block_env,
                        output.result(),
                        executor.evm_mut().state_db_mut(),
                    ) {
                        Ok(result) => result,
                        Err(err) => {
                            results.push(Some(TraceResult::Error {
                                error: err.to_string(),
                                tx_hash: Some(tx_hash),
                            }));
                            break
                        }
                    };

                    results.push(Some(TraceResult::Success { result, tx_hash: Some(tx_hash) }));
                    if let Some((_, next_tx)) = transactions.peek() {
                        if let Err(err) = inspector.fuse() {
                            results.push(Some(TraceResult::Error {
                                error: err.to_string(),
                                tx_hash: Some(*next_tx.tx_hash()),
                            }));
                            break
                        }
                        if let Err(err) = executor.commit_transaction(output) {
                            results.push(Some(TraceResult::Error {
                                error: err.to_string(),
                                tx_hash: Some(*next_tx.tx_hash()),
                            }));
                            break
                        }
                    }
                }

                results.resize(tx_count, None);
                Ok(results)
            })
            .await
    }

    /// Replays the given block and returns the trace of each transaction.
    ///
    /// This expects a rlp encoded block
    ///
    /// Note, the parent of this block must be present, or it will fail.
    ///
    /// The block is supplied by the caller, so its replay is bounded by a timeout of 30 seconds: no
    /// transaction starts after it expires, the request then fails with
    /// [`EthApiError::ExecutionTimedOut`].
    /// The replay retains its tracing permit until the running transaction finishes.
    pub async fn debug_trace_raw_block(
        &self,
        rlp_block: Bytes,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult<DebugTrace, String>>, Eth::Error> {
        // Decoding and recovering the senders run under the tracing permit the trace keeps.
        let permit = self.lookup_permit().await?;
        let block: ProviderBlock<Eth::Provider> = Decodable::decode(&mut rlp_block.as_ref())
            .map_err(BlockError::RlpDecodeRawBlock)
            .map_err(Eth::Error::from_eth_err)?;

        let evm_env = self
            .eth_api()
            .evm_config()
            .evm_env(block.header())
            .map_err(RethError::other)
            .map_err(Eth::Error::from_eth_err)?;

        // Depending on EIP-2 we need to recover the transactions differently
        let senders =
            if self.provider().chain_spec().is_homestead_active_at_block(block.header().number()) {
                block.body().recover_signers()
            } else {
                block.body().recover_signers_unchecked()
            }
            .map_err(Eth::Error::from_eth_err)?;

        let block = block.into_recovered_with_signers(senders);
        let gas = unvalidated_block_gas(&block);
        // Dropping the replay cancels it before its next transaction.
        tokio::time::timeout(
            RAW_BLOCK_TRACE_TIMEOUT,
            self.trace_block(Arc::new(block), evm_env, opts, gas, Some(permit)),
        )
        .await
        .map_err(|_| {
            Eth::Error::from_eth_err(EthApiError::ExecutionTimedOut(RAW_BLOCK_TRACE_TIMEOUT))
        })?
    }

    /// Replays a block and returns the trace of each transaction.
    pub async fn debug_trace_block(
        &self,
        block_id: BlockId,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult<DebugTrace, String>>, Eth::Error> {
        let permit = self.lookup_permit().await?;
        let block = self
            .eth_api()
            .recovered_block(block_id)
            .await?
            .ok_or(EthApiError::TracingBlockNotFound(block_id))?;
        // Tracing requires the parent state, which does not exist for the genesis block.
        if block.number() == 0 {
            return Err(EthApiError::GenesisNotTraceable.into())
        }
        let evm_env = self.eth_api().evm_env_for_header(block.sealed_block().sealed_header())?;

        let gas = block.header().gas_used();
        self.trace_block(block, evm_env, opts, gas, Some(permit)).await
    }

    /// Trace the transaction according to the provided options.
    ///
    /// Ref: <https://geth.ethereum.org/docs/developers/evm-tracing/built-in-tracers>
    pub async fn debug_trace_transaction(
        &self,
        tx_hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<DebugTrace, Eth::Error> {
        let permit = self.lookup_permit().await?;
        let (transaction, block, bal) =
            match self.eth_api().transaction_and_block_and_maybe_bal(tx_hash).await? {
                None => return Err(EthApiError::TracingTransactionNotFound.into()),
                Some(res) => res,
            };
        let (TransactionSource::Pool(tx) | TransactionSource::Block { transaction: tx, .. }) =
            &transaction;
        // The transactions before it in the block run first and their state stays cached.
        let weight = geth_trace_weight_mib(
            &opts,
            alloy_consensus::Transaction::gas_limit(tx.inner()),
            1,
            self.eth_api().eth_api_settings().max_trace_bytes,
            self.eth_api().eth_api_settings().max_response_size,
        )
        .saturating_add(execution_weight_mib(0, block.header().gas_used(), 0));
        let admission = self.admit_holding(permit, weight).await?;

        let interrupt = JsTraceInterrupt::new(&opts)?;
        let tracer_interrupt = interrupt.clone();
        let trace = self.eth_api().spawn_with_state_at_block(
            block.parent_hash(),
            move |eth_api, mut db| {
                let _admission = admission;
                // configure env for the target transaction
                let (tx, tx_info) = transaction.split();
                let tx_hash = *tx.tx_hash();

                // index should always be available because `transaction_and_block` only
                // returns transactions included in a block
                let index =
                    tx_info.index.expect("transaction_and_block only returns block transactions")
                        as usize;

                let inspector = new_debug_inspector(opts).map_err(Eth::Error::from_eth_err)?;
                let limits =
                    ResponseBudget::new(&inspector, eth_api.eth_api_settings().max_response_size)
                        .limit(eth_api.trace_limits());
                let inspector = tracer_interrupt.attach(inspector.with_limits(limits));
                let tx_env = eth_api.evm_config().tx_env(tx);
                let (mut inspector, res, evm_env) = eth_api.inspect_transaction_in_block(
                    &block,
                    &mut db,
                    inspector,
                    index,
                    bal.as_deref(),
                )?;
                let trace = inspector
                    .get_trace(
                        Some(TransactionContext {
                            block_hash: Some(block.hash()),
                            tx_index: Some(index),
                            tx_hash: Some(tx_hash),
                        }),
                        &tx_env,
                        evm_env.block_env(),
                        &res,
                        &mut db,
                    )
                    .map_err(Eth::Error::from_eth_err)?;

                Ok(trace)
            },
        );
        interrupt.run(trace).await
    }

    /// The `debug_traceCall` method lets you run an `eth_call` within the context of the given
    /// block execution using the final state of parent block as the base.
    ///
    /// If `tx_index` is provided in opts, the call will be traced at the state after executing
    /// transactions up to the specified index within the block (0-indexed).
    /// If not provided, then uses the post-state (default behavior).
    ///
    /// Differences compare to `eth_call`:
    ///  - `debug_traceCall` executes with __enabled__ basefee check, `eth_call` does not: <https://github.com/paradigmxyz/reth/issues/6240>
    pub async fn debug_trace_call(
        &self,
        call: RpcTxReq<Eth::NetworkTypes>,
        block_id: Option<BlockId>,
        opts: GethDebugTracingCallOptions,
    ) -> Result<DebugTrace, Eth::Error> {
        let at = block_id.unwrap_or_default();
        let GethDebugTracingCallOptions {
            tracing_options,
            state_overrides,
            block_overrides,
            tx_index,
        } = opts;
        // Withdrawals are processed after the transactions and cannot be applied to a trace call.
        if block_overrides.as_ref().is_some_and(|overrides| overrides.withdrawals.is_some()) {
            return Err(EthApiError::InvalidParams(
                "block override \"withdrawals\" is not supported for this RPC method".into(),
            )
            .into())
        }
        let overrides = EvmOverrides::new(state_overrides, block_overrides.map(Box::new));
        let weight = geth_trace_weight_mib(
            &tracing_options,
            calls_gas(self.eth_api().call_gas_limit(), [&call]),
            1,
            self.eth_api().eth_api_settings().max_trace_bytes,
            self.eth_api().eth_api_settings().max_response_size,
        )
        .saturating_add(state_override_weight_mib(overrides.state.as_ref()));
        let admission = self.admit_trace(weight).await?;

        // Check if we need to replay transactions for a specific tx_index
        if let Some(tx_idx) = tx_index {
            return self
                .debug_trace_call_at_tx_index(
                    call,
                    at,
                    tx_idx as usize,
                    tracing_options,
                    overrides,
                    admission,
                )
                .await;
        }

        let interrupt = JsTraceInterrupt::new(&tracing_options)?;
        let tracer_interrupt = interrupt.clone();
        let this = self.clone();
        let trace =
            self.eth_api().spawn_with_call_at(call, at, overrides, move |db, evm_env, tx_env| {
                let _admission = admission;
                let inspector =
                    new_debug_inspector(tracing_options).map_err(Eth::Error::from_eth_err)?;
                let limits = ResponseBudget::new(
                    &inspector,
                    this.eth_api().eth_api_settings().max_response_size,
                )
                .limit(this.eth_api().trace_limits());
                let inspector = tracer_interrupt.attach(inspector.with_limits(limits));
                let (mut inspector, res) =
                    this.eth_api().inspect(&mut *db, evm_env.clone(), &tx_env, inspector)?;
                let trace = inspector
                    .get_trace(None, &tx_env, evm_env.block_env(), &res, db)
                    .map_err(Eth::Error::from_eth_err)?;
                Ok(trace)
            });
        interrupt.run(trace).await.map_err(|err| match err.as_err() {
            Some(EthApiError::HeaderNotFound(id)) if *id == at => {
                // Unknown blocks use -32000: https://github.com/ethereum/execution-apis/pull/855
                EthApiError::TracingBlockNotFound(at).into()
            }
            _ => err,
        })
    }

    /// Helper method to execute `debug_trace_call` at a specific transaction index within a block.
    /// This replays transactions up to the specified index, then executes the trace call in that
    /// state.
    async fn debug_trace_call_at_tx_index(
        &self,
        call: RpcTxReq<Eth::NetworkTypes>,
        block_id: BlockId,
        tx_index: usize,
        tracing_options: GethDebugTracingOptions,
        overrides: EvmOverrides,
        admission: Admission,
    ) -> Result<DebugTrace, Eth::Error> {
        // Get the target block to check transaction count
        let (block, bal) = self
            .eth_api()
            .recovered_block_and_maybe_bal(block_id)
            .await?
            .ok_or(EthApiError::TracingBlockNotFound(block_id))?;

        if tx_index >= block.transaction_count() {
            // tx_index out of bounds
            return Err(EthApiError::InvalidParams(format!(
                "tx_index {} out of bounds for block with {} transactions",
                tx_index,
                block.transaction_count()
            ))
            .into())
        }

        // state overrides commit changes to the database, which an attached BAL would take read
        // precedence over, so only position via BAL if there are none
        let bal = bal.filter(|_| !overrides.has_state());

        let evm_env = self.eth_api().evm_env_for_header(block.sealed_block().sealed_header())?;

        let interrupt = JsTraceInterrupt::new(&tracing_options)?;
        let tracer_interrupt = interrupt.clone();
        let trace = self.eth_api().spawn_with_state_at_block(
            block.parent_hash(),
            move |eth_api, mut db| {
                let _admission = admission;
                // 1. position the state before the transaction at the index
                eth_api.replay_block_until(&mut db, &block, tx_index, bal.as_deref())?;

                // 2. now execute the trace call on this state
                let (evm_env, tx_env) =
                    eth_api.prepare_call_env(evm_env, call, &mut db, overrides)?;

                let inspector =
                    new_debug_inspector(tracing_options).map_err(Eth::Error::from_eth_err)?;
                let limits =
                    ResponseBudget::new(&inspector, eth_api.eth_api_settings().max_response_size)
                        .limit(eth_api.trace_limits());
                let inspector = tracer_interrupt.attach(inspector.with_limits(limits));
                let (mut inspector, res) =
                    eth_api.inspect(&mut db, evm_env.clone(), &tx_env, inspector)?;
                let trace = inspector
                    .get_trace(None, &tx_env, evm_env.block_env(), &res, &mut db)
                    .map_err(Eth::Error::from_eth_err)?;

                Ok(trace)
            },
        );
        interrupt.run(trace).await
    }

    /// The `debug_traceCallMany` method lets you run an `eth_callMany` within the context of the
    /// given block execution using the first n transactions in the given block as base.
    /// Each following bundle increments block number by 1 and block timestamp by 12 seconds
    pub async fn debug_trace_call_many(
        &self,
        bundles: Vec<Bundle<RpcTxReq<Eth::NetworkTypes>>>,
        state_context: Option<StateContext>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> Result<Vec<Vec<DebugTrace>>, Eth::Error> {
        if bundles.is_empty() {
            return Err(EthApiError::InvalidParams(String::from("bundles are empty.")).into())
        }
        let mut budget = CallManyBudget::for_bundles(&bundles, self.eth_api().call_gas_limit())?;

        let StateContext { transaction_index, block_number } = state_context.unwrap_or_default();
        let transaction_index = transaction_index.unwrap_or_default();

        let target_block = block_number.unwrap_or_default();
        let permit = self.lookup_permit().await?;
        let block = self
            .eth_api()
            .recovered_block(target_block)
            .await?
            .ok_or(EthApiError::HeaderNotFound(target_block))?;
        let mut evm_env =
            self.eth_api().evm_env_for_header(block.sealed_block().sealed_header())?;

        let opts = opts.unwrap_or_default();
        let GethDebugTracingCallOptions { tracing_options, mut state_overrides, .. } = opts;
        let calls = bundles.iter().map(|bundle| bundle.transactions.len().max(1)).sum::<usize>();
        let gas = calls_gas(
            self.eth_api().call_gas_limit(),
            bundles.iter().flat_map(|bundle| &bundle.transactions),
        );
        let weight = geth_trace_weight_mib(
            &tracing_options,
            gas,
            calls as u64,
            self.eth_api().eth_api_settings().max_trace_bytes,
            self.eth_api().eth_api_settings().max_response_size,
        )
        .saturating_add(state_override_weight_mib(state_overrides.as_ref()));
        let admission = self.admit_holding(permit, weight).await?;

        // we're essentially replaying the transactions in the block here, hence we need the state
        // that points to the beginning of the block, which is the state at the parent block
        let mut at = block.parent_hash();
        let mut replay_block_txs = true;

        // if a transaction index is provided, we need to replay the transactions until the index
        let num_txs =
            transaction_index.index().unwrap_or_else(|| block.body().transactions().len());
        // but if all transactions are to be replayed, we can use the state at the block itself
        // this works with the exception of the PENDING block, because its state might not exist if
        // built locally
        if !target_block.is_pending() && num_txs == block.body().transactions().len() {
            at = block.hash();
            replay_block_txs = false;
        }

        self.eth_api()
            .spawn_with_state_at_block(at, move |eth_api, mut db| {
                let _admission = admission;
                // the outer vec for the bundles
                let mut all_bundles = Vec::with_capacity(bundles.len());

                if replay_block_txs {
                    // only need to replay the transactions in the block if not all transactions are
                    // to be replayed
                    // Execute all transactions until index. No BAL positioning here: bundle
                    // transactions commit state on top, and an attached BAL would take read
                    // precedence over the committed changes
                    eth_api.replay_block_until(&mut db, &block, num_txs, None)?;
                }

                // Trace all bundles
                let mut bundles = bundles.into_iter().peekable();
                let trace_limits = eth_api.trace_limits();
                // All bundles share one response.
                let inspector = new_debug_inspector(tracing_options.clone())
                    .map_err(Eth::Error::from_eth_err)?;
                let mut response =
                    ResponseBudget::new(&inspector, eth_api.eth_api_settings().max_response_size);
                let mut inspector = inspector.with_limits(response.limit(trace_limits));
                while let Some(bundle) = bundles.next() {
                    let mut results = Vec::with_capacity(bundle.transactions.len());
                    let Bundle { transactions, block_override } = bundle;

                    let block_overrides = block_override.map(Box::new);

                    let mut transactions = transactions.into_iter().peekable();
                    while let Some(tx) = transactions.next() {
                        if is_cancelled() {
                            return Err(EthApiError::InternalEthError.into())
                        }
                        // apply state overrides only once, before the first transaction
                        let state_overrides = state_overrides.take();
                        let overrides = EvmOverrides::new(state_overrides, block_overrides.clone());

                        let (evm_env, mut tx_env) =
                            eth_api.prepare_call_env(evm_env.clone(), tx, &mut db, overrides)?;
                        budget.admit(&mut tx_env)?;

                        let (next_inspector, res) = eth_api
                            .inspect(&mut db, evm_env.clone(), &tx_env, inspector)
                            .map_err(|err| budget.map_call_err(err))?;
                        budget.charge(&res.result)?;
                        inspector = next_inspector;
                        let trace = inspector
                            .get_trace(None, &tx_env, evm_env.block_env(), &res, &mut db)
                            .map_err(Eth::Error::from_eth_err)?;
                        response.charge(&inspector);

                        // If there is more transactions, commit the database
                        // If there is no transactions, but more bundles, commit to the database too
                        if transactions.peek().is_some() || bundles.peek().is_some() {
                            inspector.fuse().map_err(Eth::Error::from_eth_err)?;
                            inspector.set_limits(response.limit(trace_limits));
                            db.commit_source(&res.pending_state);
                        }
                        results.push(trace);
                    }
                    // Increment block_env number and timestamp for the next bundle
                    evm_env.block_env_mut().number += uint!(1_U256);
                    evm_env.block_env_mut().timestamp += uint!(12_U256);

                    all_bundles.push(results);
                }
                Ok(all_bundles)
            })
            .await
    }

    /// Generates an execution witness for the given block hash. see
    /// [`Self::debug_execution_witness`] for more info.
    pub async fn debug_execution_witness_by_block_hash(
        &self,
        hash: B256,
        mode: Option<ExecutionWitnessMode>,
    ) -> Result<ExecutionWitness, Eth::Error> {
        let permit = self.lookup_permit().await?;
        let block = self
            .eth_api()
            .recovered_block(hash.into())
            .await?
            .ok_or(EthApiError::HeaderNotFound(hash.into()))?;

        self.execution_witness(block, mode.unwrap_or_default(), Some(permit)).await
    }

    /// The `debug_executionWitness` method allows for re-execution of a block with the purpose of
    /// generating an execution witness. The witness comprises of a map of all hashed trie nodes to
    /// their preimages that were required during the execution of the block, including during state
    /// root recomputation.
    pub async fn debug_execution_witness(
        &self,
        block_id: BlockId,
        mode: Option<ExecutionWitnessMode>,
    ) -> Result<ExecutionWitness, Eth::Error> {
        let permit = self.lookup_permit().await?;
        let block = self
            .eth_api()
            .recovered_block(block_id)
            .await?
            .ok_or(EthApiError::HeaderNotFound(block_id))?;

        self.execution_witness(block, mode.unwrap_or_default(), Some(permit)).await
    }

    /// Generates an execution witness, using the given recovered block.
    pub async fn debug_execution_witness_for_block(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        mode: ExecutionWitnessMode,
    ) -> Result<ExecutionWitness, Eth::Error> {
        self.execution_witness(block, mode, None).await
    }

    /// Generates an execution witness of `block`, keeping the tracing `permit` it was looked up
    /// under, if any.
    async fn execution_witness(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        mode: ExecutionWitnessMode,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<ExecutionWitness, Eth::Error> {
        let block_number = block.header().number();
        let weight = execution_witness_weight_mib(
            block.body().transactions().len() as u64,
            block.header().gas_used(),
        );
        let admission = match permit {
            Some(permit) => self.admit_holding(permit, weight).await?,
            None => self.admit_trace(weight).await?,
        };
        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                let _admission = admission;
                let output = eth_api
                    .evm_config()
                    .executor(&mut db)
                    .execute(&block)
                    .map_err(|err| EthApiError::Internal(err.into()))?;
                let codes = ExecutionWitnessRecord::commit_execution(&mut db, &output.state);

                Ok(ExecutionWitnessRecord::new(&db)
                    .with_canonical_codes(codes)
                    .into_execution_witness(
                        &db.db.inner().0 .0,
                        eth_api.provider(),
                        block_number,
                        mode,
                    )
                    .map_err(EthApiError::from)?)
            })
            .await
    }

    /// Returns account information, including the storage root, after replaying the block through
    /// the transaction at the given index.
    pub async fn debug_account_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> Result<Option<Account>, Eth::Error> {
        self.replay_block_until(block_id, tx_index, move |db| Self::account(db, address))
            .await
            .map(Option::flatten)
    }

    /// Returns account information after replaying the block through the transaction at the given
    /// index.
    pub async fn debug_account_info_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> Result<Option<AccountInfo>, Eth::Error> {
        self.replay_block_until(block_id, tx_index, move |db| Self::account_info(db, address)).await
    }

    /// Replays a block through the transaction at the given index and calls `f` with the resulting
    /// state.
    async fn replay_block_until<F, R>(
        &self,
        block_id: BlockId,
        tx_index: Index,
        f: F,
    ) -> Result<Option<R>, Eth::Error>
    where
        F: FnOnce(&mut StateCacheDb) -> Result<R, Eth::Error> + Send + 'static,
        R: Send + 'static,
    {
        let block = self
            .eth_api()
            .recovered_block(block_id)
            .await?
            .ok_or(EthApiError::HeaderNotFound(block_id))?;
        let tx_index = usize::from(tx_index);
        let transaction_count = block.transaction_count();
        if tx_index >= transaction_count {
            return Err(EthApiError::InvalidParams(format!(
                "tx_index {tx_index} out of bounds for block with {transaction_count} transactions"
            ))
            .into())
        }

        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                eth_api.replay_block_until(&mut db, &block, tx_index + 1, None)?;

                f(&mut db)
            })
            .await
            .map(Some)
    }

    /// Retrieves the account's balance, nonce, code hash, and storage root from the given state.
    fn account(db: &mut StateCacheDb, address: Address) -> Result<Option<Account>, Eth::Error> {
        let account = db.get_account(&address).map_err(Eth::Error::from_eth_err)?;
        let Some(account) = account else { return Ok(None) };

        let storage = db.cache.storage.get(&address);
        let hashed_storage = storage.map_or_else(HashedStorage::default, |s| {
            HashedStorage::from_plain_storage(s.slots.iter())
        });
        let storage_root = if storage.is_some_and(|s| s.wiped) {
            storage_root_unsorted(
                hashed_storage.storage.into_iter().filter(|(_, value)| !value.is_zero()),
            )
        } else {
            db.db.inner().storage_root(address, hashed_storage).map_err(Eth::Error::from_eth_err)?
        };

        Ok(Some(reth_primitives_traits::Account::from(&account).into_trie_account(storage_root)))
    }

    /// Retrieves the account's balance, nonce, and code from the given state.
    #[allow(clippy::needless_update)]
    fn account_info(db: &mut StateCacheDb, address: Address) -> Result<AccountInfo, Eth::Error> {
        let account =
            db.get_account(&address).map_err(Eth::Error::from_eth_err)?.unwrap_or_default();
        let code = if account.is_empty_code_hash() {
            Default::default()
        } else if let Some(code) = account.code {
            code.original_bytes()
        } else {
            db.get_code_by_hash(&account.code_hash)
                .map_err(Eth::Error::from_eth_err)?
                .original_bytes()
        };

        Ok(AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            code,
            #[cfg(feature = "account-ext")]
            extension: reth_primitives_traits::AccountExtension::from_shared(
                account.extension.into_shared(),
            ),
            ..Default::default()
        })
    }

    /// Returns the code associated with a given hash at the specified block ID. If no code is
    /// found, it returns None. If no block ID is provided, it defaults to the latest block.
    pub async fn debug_code_by_hash(
        &self,
        hash: B256,
        block_id: Option<BlockId>,
    ) -> Result<Option<Bytes>, Eth::Error> {
        Ok(self
            .provider()
            .state_by_block_id(block_id.unwrap_or_default())
            .map_err(Eth::Error::from_eth_err)?
            .bytecode_by_hash(&hash)
            .map_err(Eth::Error::from_eth_err)?
            .map(|b| b.original_bytes()))
    }

    /// Returns the state root of the `HashedPostState` on top of the state for the given block with
    /// trie updates.
    async fn debug_state_root_with_updates(
        &self,
        hashed_state: HashedPostState,
        block_id: Option<BlockId>,
    ) -> Result<(B256, TrieUpdates), Eth::Error> {
        self.inner
            .eth_api
            .spawn_blocking_io(move |this| {
                let state = this
                    .provider()
                    .state_by_block_id(block_id.unwrap_or_default())
                    .map_err(Eth::Error::from_eth_err)?;
                state.state_root_with_updates(hashed_state).map_err(Eth::Error::from_eth_err)
            })
            .await
    }

    /// Executes a block and returns the state root after each transaction.
    ///
    /// The block is either canonical or a bad block the engine rejected. Execution stops at the
    /// first transaction that is invalid on top of its predecessors, so the result for a bad block
    /// holds the roots before that transaction.
    pub async fn intermediate_roots(&self, block_hash: B256) -> Result<Vec<B256>, Eth::Error> {
        let permit = self.lookup_permit().await?;
        let (block, gas) = match self.eth_api().recovered_block(block_hash.into()).await? {
            Some(block) => {
                let gas = block.header().gas_used();
                (block, gas)
            }
            None => {
                let block = self
                    .inner
                    .bad_block_store
                    .get(block_hash)
                    .ok_or(EthApiError::HeaderNotFound(block_hash.into()))?
                    .block;
                let gas = unvalidated_block_gas(&block);
                (block, gas)
            }
        };
        let evm_env = self.eth_api().evm_env_for_header(block.sealed_block().sealed_header())?;
        // Each transaction's changes are kept to compute the root after it, which touches the
        // trie paths of the state the block changes, like an execution witness.
        let weight = execution_witness_weight_mib(block.body().transactions().len() as u64, gas);
        let admission = self.admit_holding(permit, weight).await?;

        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                let _admission = admission;
                let tx_count = block.body().transactions().len();
                let mut state = eth_api.apply_pre_execution_changes(&block, &mut db)?;

                // the executor borrows the database, so collect each transaction's changes first
                // and compute the roots once it is dropped
                let mut transaction_states = Vec::with_capacity(tx_count);
                let mut executor = eth_api.block_executor(&block, &mut db, evm_env)?;
                for tx in block.transactions_recovered() {
                    if is_cancelled() {
                        return Err(EthApiError::InternalEthError.into())
                    }
                    let output = match executor.execute_transaction_without_commit(tx) {
                        Ok(output) => output,
                        Err(BlockExecutionError::Validation(_)) => break,
                        Err(err) => return Err(Eth::Error::from_evm_err(err)),
                    };
                    let mut changes = reth_execution_types::TransactionChanges::default();
                    let Ok(()) = output.result().pending_state.visit(&mut changes);
                    let mut transaction_state = reth_execution_types::BlockState::default();
                    transaction_state.commit(&changes);
                    transaction_states.push(transaction_state.into_bundle());
                    executor.commit_transaction(output).map_err(Eth::Error::from_evm_err)?;
                }
                drop(executor);

                let mut roots = Vec::with_capacity(tx_count);
                for transaction_state in transaction_states {
                    if is_cancelled() {
                        return Err(EthApiError::InternalEthError.into())
                    }
                    state.extend(transaction_state);
                    let hashed_state = db
                        .db
                        .inner()
                        .hashed_post_state(&state)
                        .map_err(Eth::Error::from_eth_err)?;
                    let root =
                        db.db.inner().state_root(hashed_state).map_err(Eth::Error::from_eth_err)?;
                    roots.push(root);
                }

                Ok(roots)
            })
            .await
    }
}

/// The bytes a debug trace response has left for the struct logs of the default tracer.
///
/// The default struct logger writes the JSON of the response as it records, so the response size
/// limit bounds what it may record, across every transaction the response traces. Other tracers
/// record data that is several times larger or smaller than their JSON, so only the trace byte
/// limit of each transaction bounds them.
///
/// The budget counts the struct logs alone, not the separators between them or the other fields of
/// the response, so the server can still reject a response that is slightly over its limit.
#[derive(Debug, Clone, Copy)]
struct ResponseBudget {
    /// Bytes left in the response, `None` for other tracers or without a response size limit.
    remaining: Option<usize>,
}

impl ResponseBudget {
    /// Creates the budget of a response traced by `inspector`, whose size is limited to
    /// `max_response_size` bytes.
    ///
    /// Decided by the inspector rather than the request's options, since the inspector also
    /// treats an empty tracer name as the default struct logger.
    const fn new(inspector: &DebugInspector, max_response_size: Option<usize>) -> Self {
        Self {
            remaining: if matches!(inspector, DebugInspector::RawDefault(_)) {
                max_response_size
            } else {
                None
            },
        }
    }

    /// Returns `limits` with the byte limit lowered to the bytes left in the response.
    fn limit(&self, limits: TraceLimits) -> TraceLimits {
        let Some(remaining) = self.remaining else { return limits };
        limits.set_max_recorded_bytes(Some(
            limits.max_recorded_bytes.map_or(remaining, |max| max.min(remaining)),
        ))
    }

    /// Takes the bytes `inspector` recorded for its last transaction from the response.
    fn charge(&mut self, inspector: &DebugInspector) {
        if let Some(remaining) = &mut self.remaining {
            *remaining = remaining.saturating_sub(inspector.recorded_bytes());
        }
    }
}

/// Creates the inspector of a trace request.
///
/// The default struct logger writes its struct logs as JSON, which only
/// [`DebugInspector::get_trace`] returns.
fn new_debug_inspector(
    opts: GethDebugTracingOptions,
) -> Result<DebugInspector, DebugInspectorError> {
    DebugInspector::new_with_struct_log_mode(opts, StructLogMode::Raw)
}

impl<Eth> DebugApiServer<RpcTxReq<Eth::NetworkTypes>> for DebugApi<Eth>
where
    Eth: EthTransactions + TraceExt,
{
    /// Handler for `debug_getRawHeader`
    async fn raw_header(&self, block_id: BlockId) -> RpcResult<Bytes> {
        let header = match block_id {
            BlockId::Hash(hash) => self.provider().header(hash.into()).to_rpc_result()?,
            BlockId::Number(number_or_tag) => {
                let number = self
                    .provider()
                    .convert_block_number(number_or_tag)
                    .to_rpc_result()?
                    .ok_or(EthApiError::HeaderNotFound(block_id))?;
                self.provider().header_by_number(number).to_rpc_result()?
            }
        }
        .ok_or(EthApiError::HeaderNotFound(block_id))?;

        let mut res = Vec::new();
        header.encode(&mut res);
        Ok(res.into())
    }

    /// Handler for `debug_getRawBlock`
    async fn raw_block(&self, block_id: BlockId) -> RpcResult<Bytes> {
        let block = self
            .provider()
            .block_by_id(block_id)
            .to_rpc_result()?
            .ok_or(EthApiError::HeaderNotFound(block_id))?;
        let mut res = Vec::new();
        block.encode(&mut res);
        Ok(res.into())
    }

    /// Handler for `debug_getRawBlockAccessList`
    async fn raw_block_access_list(&self, block_id: BlockId) -> RpcResult<Bytes> {
        self.eth_api()
            .get_raw_block_access_list(block_id)
            .await
            .map_err(Into::into)?
            .ok_or_else(|| EthApiError::HeaderNotFound(block_id).into())
    }

    /// Handler for `debug_getRawTransaction`
    ///
    /// If this is a pooled EIP-4844 transaction, the blob sidecar is included.
    ///
    /// Returns the bytes of the transaction for the given hash.
    async fn raw_transaction(&self, hash: B256) -> RpcResult<Option<Bytes>> {
        self.eth_api().raw_transaction_by_hash(hash).await.map_err(Into::into)
    }

    /// Handler for `debug_getRawTransactions`
    /// Returns the bytes of the transaction for the given hash.
    async fn raw_transactions(&self, block_id: BlockId) -> RpcResult<Vec<Bytes>> {
        let block: RecoveredBlock<BlockTy<Eth::Primitives>> = self
            .provider()
            .block_with_senders_by_id(block_id, TransactionVariant::NoHash)
            .to_rpc_result()?
            .unwrap_or_default();
        Ok(block.into_transactions_recovered().map(|tx| tx.encoded_2718().into()).collect())
    }

    /// Handler for `debug_getRawReceipts`
    async fn raw_receipts(&self, block_id: BlockId) -> RpcResult<Vec<Bytes>> {
        Ok(self
            .provider()
            .receipts_by_block_id(block_id)
            .to_rpc_result()?
            .ok_or(EthApiError::HeaderNotFound(block_id))?
            .into_iter()
            .map(|receipt| ReceiptWithBloom::from(receipt).encoded_2718().into())
            .collect())
    }

    /// Handler for `debug_getBadBlocks`
    async fn bad_blocks(&self) -> RpcResult<Vec<serde_json::Value>> {
        let entries = self.inner.bad_block_store.all();
        let mut bad_blocks = Vec::with_capacity(entries.len());

        #[derive(Serialize, Deserialize)]
        struct BadBlockSerde<T> {
            block: T,
            hash: B256,
            rlp: Bytes,
            reason: String,
        }

        for entry in entries {
            let rlp = Bytes::from(alloy_rlp::encode(entry.block.sealed_block()));
            let hash = entry.block.hash();

            let block = entry
                .block
                .clone_into_rpc_block(
                    BlockTransactionsKind::Full,
                    |tx, tx_info| self.eth_api().converter().fill(tx, tx_info),
                    |header, block_size| {
                        self.eth_api().converter().convert_header(header, Some(block_size))
                    },
                )
                .map_err(|err| Eth::Error::from(err).into())?;

            let bad_block =
                serde_json::to_value(BadBlockSerde { block, hash, rlp, reason: entry.reason })
                    .map_err(|err| EthApiError::other(internal_rpc_err(err.to_string())))?;

            bad_blocks.push(bad_block);
        }

        Ok(bad_blocks)
    }

    /// Handler for `debug_clearTxpool`
    async fn debug_clear_txpool(&self) -> RpcResult<()> {
        let pool = self.eth_api().pool();
        let all_hashes = pool.all_transaction_hashes();
        let _ = pool.remove_transactions(all_hashes);
        Ok(())
    }

    /// Handler for `debug_subscribe("traceChain", ...)`.
    async fn debug_subscribe(
        &self,
        pending: PendingSubscriptionSink,
        subscription: String,
        start_exclusive: BlockNumberOrTag,
        end_inclusive: BlockNumberOrTag,
        opts: Option<GethDebugTracingOptions>,
    ) -> jsonrpsee::core::SubscriptionResult {
        if subscription != "traceChain" {
            pending
                .reject(EthApiError::InvalidParams(format!(
                    "unsupported debug subscription: {subscription}"
                )))
                .await;
            return Ok(())
        }

        let start_id = BlockId::Number(start_exclusive);
        let start = match self.eth_api().recovered_block(start_id).await {
            Ok(Some(block)) => block,
            Ok(None) => {
                pending.reject(EthApiError::TracingBlockNotFound(start_id)).await;
                return Ok(())
            }
            Err(err) => {
                pending.reject(err).await;
                return Ok(())
            }
        };
        let end_id = BlockId::Number(end_inclusive);
        let end = match self.eth_api().recovered_block(end_id).await {
            Ok(Some(block)) => block,
            Ok(None) => {
                pending.reject(EthApiError::TracingBlockNotFound(end_id)).await;
                return Ok(())
            }
            Err(err) => {
                pending.reject(err).await;
                return Ok(())
            }
        };

        if start.number() >= end.number() {
            pending
                .reject(EthApiError::InvalidParams(format!(
                    "end block (#{}) needs to come after start block (#{})",
                    end.number(),
                    start.number()
                )))
                .await;
            return Ok(())
        }

        let sink = pending.accept().await?;
        let this = self.clone();
        let task_spawner = self.inner.task_spawner.clone();
        task_spawner.spawn_task(async move {
            let end_number = end.number();
            let opts = opts.unwrap_or_default();

            for number in (start.number() + 1)..=end_number {
                if sink.is_closed() {
                    break
                }

                let block_id = BlockId::number(number);
                let block = match this.eth_api().recovered_block(block_id).await {
                    Ok(Some(block)) => block,
                    Ok(None) => {
                        tracing::warn!(target: "rpc::debug", %number, "Chain tracing block not found");
                        break
                    }
                    Err(err) => {
                        tracing::warn!(target: "rpc::debug", %number, %err, "Failed to load chain tracing block");
                        break
                    }
                };
                // Notifications are not bound by the response size limit. A stream retries for up
                // to TRACE_CHAIN_ADMISSION_WAIT for the memory a block needs and then ends, and
                // holds it until its notification is serialized, but not while a slow client
                // drains it.
                let weight = geth_trace_weight_mib(
                    &opts,
                    block.header().gas_used(),
                    block.body().transactions().len() as u64,
                    this.eth_api().eth_api_settings().max_trace_bytes,
                    None,
                );
                let give_up = tokio::time::Instant::now() + TRACE_CHAIN_ADMISSION_WAIT;
                let admission = loop {
                    let admission = tokio::select! {
                        _ = sink.closed() => None,
                        admission = this.eth_api().admit(this.inner.blocking_task_guard.semaphore(), weight) => Some(admission),
                    };
                    match admission {
                        Some(Ok(admission)) => break Some(admission),
                        Some(Err(EthApiError::MemoryBudgetExhausted { .. }))
                            if tokio::time::Instant::now() < give_up => {}
                        Some(Err(err @ EthApiError::MemoryBudgetExhausted { .. })) => {
                            tracing::warn!(target: "rpc::debug", %number, %err, "Ending chain tracing, the memory budget stayed in use");
                            break None
                        }
                        Some(Err(err)) => {
                            tracing::debug!(target: "rpc::debug", %err, "Failed to acquire trace permit");
                            break None
                        }
                        None => break None,
                    }
                };
                let Some(admission) = admission else { break };
                if sink.is_closed() {
                    break
                }
                let traces = match this.trace_chain_block(block.clone(), opts.clone()).await {
                    Ok(traces) => traces,
                    Err(err) => {
                        tracing::warn!(target: "rpc::debug", %number, %err, "Failed to trace chain block");
                        break
                    }
                };

                if traces.is_empty() && number != end_number {
                    continue
                }
                let result =
                    ChainBlockTraces { block: U256::from(number), hash: block.hash(), traces };
                let message = match SubscriptionMessage::new(
                    sink.method_name(),
                    sink.subscription_id(),
                    &result,
                ) {
                    Ok(message) => message,
                    Err(err) => {
                        tracing::warn!(target: "rpc::debug", %number, %err, "Failed to serialize chain trace");
                        break
                    }
                };
                drop((result, admission));
                if sink.send(message).await.is_err() {
                    break
                }
            }

            // Dropping jsonrpsee's final sink unregisters the subscription without notifying the
            // client that this finite stream completed. Retain it so the subscription remains
            // explicitly unsubscribable until the client unsubscribes or disconnects.
            sink.closed().await;
        });

        Ok(())
    }

    /// Handler for `debug_traceBlock`
    async fn debug_trace_block(
        &self,
        rlp_block: Bytes,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>> {
        Self::debug_trace_raw_block(self, rlp_block, opts.unwrap_or_default())
            .await
            .map_err(Into::into)
    }

    /// Handler for `debug_traceBlockByHash`
    async fn debug_trace_block_by_hash(
        &self,
        block: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>> {
        Self::debug_trace_block(self, block.into(), opts.unwrap_or_default())
            .await
            .map_err(Into::into)
    }

    /// Handler for `debug_traceBlockByNumber`
    async fn debug_trace_block_by_number(
        &self,
        block: BlockNumberOrTag,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>> {
        Self::debug_trace_block(self, block.into(), opts.unwrap_or_default())
            .await
            .map_err(Into::into)
    }

    /// Handler for `debug_traceTransaction`
    async fn debug_trace_transaction(
        &self,
        tx_hash: B256,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<DebugTrace> {
        Self::debug_trace_transaction(self, tx_hash, opts.unwrap_or_default())
            .await
            .map_err(Into::into)
    }

    /// Handler for `debug_traceCall`
    async fn debug_trace_call(
        &self,
        request: RpcTxReq<Eth::NetworkTypes>,
        block_id: Option<BlockId>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<DebugTrace> {
        Self::debug_trace_call(self, request, block_id, opts.unwrap_or_default())
            .await
            .map_err(Into::into)
    }

    async fn debug_trace_call_many(
        &self,
        bundles: CallManyRequest<Vec<Bundle<RpcTxReq<Eth::NetworkTypes>>>>,
        state_context: Option<StateContext>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<Vec<DebugTrace>>> {
        // Decoding is bounded by the call limit, so malformed input is rejected without waiting
        // for a tracing permit.
        let bundles = bundles.into_inner()?;
        Self::debug_trace_call_many(self, bundles, state_context, opts).await.map_err(Into::into)
    }

    /// Handler for `debug_executionWitness`
    async fn debug_execution_witness(
        &self,
        block: BlockId,
        mode: Option<ExecutionWitnessMode>,
    ) -> RpcResult<ExecutionWitness> {
        Self::debug_execution_witness(self, block, mode).await.map_err(Into::into)
    }

    /// Handler for `debug_executionWitnessByBlockHash`
    async fn debug_execution_witness_by_block_hash(
        &self,
        hash: B256,
        mode: Option<ExecutionWitnessMode>,
    ) -> RpcResult<ExecutionWitness> {
        Self::debug_execution_witness_by_block_hash(self, hash, mode).await.map_err(Into::into)
    }

    /// Handler for `debug_accountAt`
    async fn debug_account_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> RpcResult<Option<Account>> {
        let _permit = self.acquire_trace_permit().await;
        Self::debug_account_at(self, block_id, tx_index, address).await.map_err(Into::into)
    }

    /// Handler for `debug_accountInfoAt`
    async fn debug_account_info_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> RpcResult<Option<AccountInfo>> {
        let _permit = self.acquire_trace_permit().await;
        Self::debug_account_info_at(self, block_id, tx_index, address).await.map_err(Into::into)
    }

    async fn debug_account_range(
        &self,
        _block_number: BlockNumberOrTag,
        _start: Bytes,
        _max_results: u64,
        _nocode: bool,
        _nostorage: bool,
        _incompletes: bool,
    ) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_chaindb_compact(&self) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_chain_config(&self) -> RpcResult<ChainConfig> {
        Ok(crate::chain_config::chain_config(&*self.provider().chain_spec()))
    }

    async fn debug_chaindb_property(&self, _property: String) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_code_by_hash(
        &self,
        hash: B256,
        block_id: Option<BlockId>,
    ) -> RpcResult<Option<Bytes>> {
        Self::debug_code_by_hash(self, hash, block_id).await.map_err(Into::into)
    }

    async fn debug_db_ancient(&self, _kind: String, _number: u64) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_db_ancients(&self) -> RpcResult<()> {
        Ok(())
    }

    /// `debug_db_get` - database key lookup
    ///
    /// Currently supported:
    /// * Contract bytecode associated with a code hash. The key format is: `<0x63><code_hash>`
    ///     * Prefix byte: 0x63 (required)
    ///     * Code hash: 32 bytes
    ///
    ///   Must be provided as either:
    ///     * Hex string: "0x63..." (66 hex characters after 0x)
    ///     * Raw byte string: raw byte string (33 bytes)
    ///
    ///   See Geth impl: <https://github.com/ethereum/go-ethereum/blob/737ffd1bf0cbee378d0111a5b17ae4724fb2216c/core/rawdb/schema.go#L120>
    async fn debug_db_get(&self, key: String) -> RpcResult<Option<Bytes>> {
        let key_bytes = if key.starts_with("0x") {
            decode(&key).map_err(|_| EthApiError::InvalidParams("Invalid hex key".to_string()))?
        } else {
            key.into_bytes()
        };

        if key_bytes.len() != 33 {
            return Err(EthApiError::InvalidParams(format!(
                "Key must be 33 bytes, got {}",
                key_bytes.len()
            ))
            .into());
        }
        if key_bytes[0] != 0x63 {
            return Err(EthApiError::InvalidParams("Key prefix must be 0x63".to_string()).into());
        }

        let code_hash = B256::from_slice(&key_bytes[1..33]);

        // No block ID is provided, so it defaults to the latest block
        self.debug_code_by_hash(code_hash, None).await.map_err(Into::into)
    }

    async fn debug_dump_block(&self, _number: BlockId) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_free_os_memory(&self) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_gc_stats(&self) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_get_accessible_state(
        &self,
        _from: BlockNumberOrTag,
        _to: BlockNumberOrTag,
    ) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_get_modified_accounts_by_hash(
        &self,
        _start_hash: B256,
        _end_hash: B256,
    ) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_get_modified_accounts_by_number(
        &self,
        _start_number: u64,
        _end_number: u64,
    ) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_intermediate_roots(
        &self,
        block_hash: B256,
        _opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<B256>> {
        self.intermediate_roots(block_hash).await.map_err(Into::into)
    }

    async fn debug_mem_stats(&self) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_preimage(&self, _hash: B256) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_print_block(&self, _number: u64) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_seed_hash(&self, _number: u64) -> RpcResult<B256> {
        Ok(Default::default())
    }

    async fn debug_set_gc_percent(&self, _v: i32) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_set_head(&self, _number: U64) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_set_trie_flush_interval(&self, _interval: String) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_standard_trace_bad_block_to_file(
        &self,
        _block: BlockNumberOrTag,
        _opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_standard_trace_block_to_file(
        &self,
        _block: BlockNumberOrTag,
        _opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_state_root_with_updates(
        &self,
        hashed_state: HashedPostState,
        block_id: Option<BlockId>,
    ) -> RpcResult<(B256, TrieUpdates)> {
        Self::debug_state_root_with_updates(self, hashed_state, block_id).await.map_err(Into::into)
    }

    async fn debug_storage_range_at(
        &self,
        _block_hash: B256,
        _tx_idx: usize,
        _contract_address: Address,
        _key_start: B256,
        _max_result: u64,
    ) -> RpcResult<()> {
        Ok(())
    }

    async fn debug_trace_bad_block(
        &self,
        block_hash: B256,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<TraceResult<DebugTrace, String>>> {
        let entry = self
            .inner
            .bad_block_store
            .get(block_hash)
            .ok_or_else(|| internal_rpc_err("bad block not found in cache"))?;

        let evm_env = self
            .eth_api()
            .evm_config()
            .evm_env(entry.block.header())
            .map_err(RethError::other)
            .to_rpc_result()?;

        let opts = opts.map(|o| o.tracing_options).unwrap_or_default();
        let gas = unvalidated_block_gas(&entry.block);
        self.trace_block(entry.block.clone(), evm_env, opts, gas, None).await.map_err(Into::into)
    }
}

impl<Eth: RpcNodeCore> std::fmt::Debug for DebugApi<Eth> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DebugApi").finish_non_exhaustive()
    }
}

impl<Eth: RpcNodeCore> Clone for DebugApi<Eth> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

struct DebugApiInner<Eth: RpcNodeCore> {
    /// The implementation of `eth` API
    eth_api: Eth,
    // restrict the number of concurrent calls to blocking calls
    blocking_task_guard: BlockingTaskGuard,
    /// Spawns long-running subscription tasks.
    task_spawner: Runtime,
    /// Cache for bad blocks.
    bad_block_store: BadBlockStore<BlockTy<Eth::Primitives>>,
}

/// A bounded, deduplicating store of recently observed bad blocks.
#[derive(Clone, Debug)]
struct BadBlockStore<B: BlockTrait> {
    inner: Arc<RwLock<VecDeque<BadBlockEntry<B>>>>,
    limit: usize,
}

/// A cached bad block paired with the reason it was rejected.
#[derive(Clone, Debug)]
struct BadBlockEntry<B: BlockTrait> {
    block: Arc<RecoveredBlock<B>>,
    reason: String,
}

impl<B: BlockTrait> BadBlockStore<B> {
    /// Creates a new store with the given capacity.
    fn new(limit: usize) -> Self {
        Self { inner: Arc::new(RwLock::new(VecDeque::with_capacity(limit))), limit }
    }

    /// Inserts a recovered block with its rejection reason, keeping only the most recent `limit`
    /// entries and deduplicating by block hash.
    fn insert(&self, block: RecoveredBlock<B>, reason: String) {
        let hash = block.hash();
        let mut guard = self.inner.write();

        // skip if we already recorded this bad block , and keep original ordering
        if guard.iter().any(|entry| entry.block.hash() == hash) {
            return;
        }
        guard.push_back(BadBlockEntry { block: Arc::new(block), reason });

        while guard.len() > self.limit {
            guard.pop_front();
        }
    }

    /// Returns all cached bad block entries ordered from newest to oldest.
    fn all(&self) -> Vec<BadBlockEntry<B>> {
        let guard = self.inner.read();
        guard.iter().rev().cloned().collect()
    }

    /// Returns the bad block entry with the given hash, if cached.
    fn get(&self, hash: B256) -> Option<BadBlockEntry<B>> {
        let guard = self.inner.read();
        guard.iter().find(|entry| entry.block.hash() == hash).cloned()
    }
}

impl<B: BlockTrait> Default for BadBlockStore<B> {
    fn default() -> Self {
        Self::new(64)
    }
}

/// Timeout of tracing a block supplied by the caller, whose work no consensus rule bounds.
const RAW_BLOCK_TRACE_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout of a JS tracer, matching geth.
#[cfg(feature = "js-tracer")]
const DEFAULT_JS_TRACER_TIMEOUT: Duration = Duration::from_secs(5);

/// Returns whether `tracer` is a JS tracer or a mux tracer that holds one, at any depth.
#[cfg(feature = "js-tracer")]
fn runs_js_tracer(tracer: &GethDebugTracerType, config: &GethDebugTracerConfig) -> bool {
    match tracer {
        GethDebugTracerType::JsTracer(_) => true,
        GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::MuxTracer) => {
            config.clone().into_mux_config().is_ok_and(|mux| {
                mux.0.iter().any(|(tracer, config)| {
                    runs_js_tracer(tracer, &config.clone().unwrap_or_default())
                })
            })
        }
        GethDebugTracerType::BuiltInTracer(_) => false,
    }
}

/// Interrupts a JS tracer once its request is dropped or its timeout expires.
///
/// Built-in tracers can't be interrupted, so for them this does nothing.
#[derive(Clone, Debug, Default)]
struct JsTraceInterrupt {
    #[cfg(feature = "js-tracer")]
    js: Option<(JsInspectorInterrupt, Duration)>,
}

impl JsTraceInterrupt {
    /// Creates an interrupt if `opts` selects a JS tracer, using its `timeout` or geth's default.
    #[cfg_attr(
        not(feature = "js-tracer"),
        expect(unused_variables, reason = "only JS tracers can be interrupted")
    )]
    fn new(opts: &GethDebugTracingOptions) -> Result<Self, EthApiError> {
        #[cfg(feature = "js-tracer")]
        if let Some(tracer) = &opts.tracer &&
            runs_js_tracer(tracer, &opts.tracer_config)
        {
            let timeout = match &opts.timeout {
                Some(timeout) => {
                    SpanParser::new().parse_unsigned_duration(timeout).map_err(|err| {
                        EthApiError::InvalidParams(format!(
                            "invalid tracer timeout {timeout:?}: {err}"
                        ))
                    })?
                }
                None => DEFAULT_JS_TRACER_TIMEOUT,
            };
            return Ok(Self { js: Some((JsInspectorInterrupt::new(), timeout)) })
        }
        Ok(Self::default())
    }

    /// Lets this interrupt stop the JS tracers of `inspector`, including those in a mux tracer.
    #[cfg_attr(
        not(feature = "js-tracer"),
        expect(
            unused_mut,
            clippy::missing_const_for_fn,
            reason = "only JS tracers can be interrupted"
        )
    )]
    fn attach(&self, mut inspector: DebugInspector) -> DebugInspector {
        #[cfg(feature = "js-tracer")]
        if let Some((interrupt, _)) = &self.js {
            inspector.set_js_interrupt(interrupt);
        }
        inspector
    }

    /// Awaits `trace`, interrupting the tracer if the returned future is dropped or the timeout
    /// expires.
    ///
    /// The interrupt is armed before the future is first polled, so dropping it unpolled still
    /// stops a trace that is already running on a blocking task.
    #[cfg_attr(
        not(feature = "js-tracer"),
        expect(
            clippy::manual_async_fn,
            clippy::redundant_async_block,
            reason = "only JS tracers can be interrupted"
        )
    )]
    fn run<T, E: FromEthApiError>(
        &self,
        trace: impl Future<Output = Result<T, E>>,
    ) -> impl Future<Output = Result<T, E>> {
        #[cfg(feature = "js-tracer")]
        let js = self.js.as_ref().map(|(interrupt, timeout)| (interrupt.drop_guard(), *timeout));
        async move {
            #[cfg(feature = "js-tracer")]
            if let Some((_interrupt_on_drop, timeout)) = js {
                return tokio::time::timeout(timeout, trace)
                    .await
                    .map_err(|_| E::from_eth_err(EthApiError::ExecutionTimedOut(timeout)))?
            }
            trace.await
        }
    }
}

/// The message of a `traceChain` subscription.
///
/// Serializes like a
/// [`ChainBlockTraceResult`](alloy_rpc_types_trace::geth::ChainBlockTraceResult), whose traces
/// can't hold raw struct logs.
#[derive(Debug, Serialize)]
struct ChainBlockTraces {
    block: U256,
    hash: B256,
    traces: Vec<Option<TraceResult<DebugTrace, String>>>,
}

/// Smallest JSON, in bytes, of a struct log, which geth's `limit` counts.
const MIN_STRUCT_LOG_JSON_LEN: u64 = 48;

/// How long a `traceChain` stream retries for the memory a block needs before it ends.
const TRACE_CHAIN_ADMISSION_WAIT: Duration = Duration::from_secs(30);

/// Memory, in bytes, a JS tracer is weighed at: three copies of the default response size,
/// as much as the largest struct-log trace.
const JS_TRACER_BYTES: u64 = 3 * 160 * 1024 * 1024;

/// Memory, in bytes, a recorded struct log step holds once converted.
const STRUCT_LOG_STEP_BYTES: u64 = 512;

/// Memory, in bytes, a recorded struct log step without its stack holds once converted.
const STRUCT_LOG_STEP_BYTES_WITHOUT_STACK: u64 = 128;

/// Memory, in bytes, a converted struct log needs per storage slot it lists.
const STRUCT_LOG_STORAGE_SLOT_BYTES: u64 = 140;

/// Gas of a cold `SLOAD`, the cheapest way to add a slot to a struct log's storage, see EIP-2929.
const COLD_SLOAD_GAS: u64 = 2100;

/// Returns the most memory, in MiB, that geth-style traces of `calls` calls with `gas` gas in
/// total may hold with `opts`, in a response of at most `max_response_size` bytes where each call
/// may record `max_trace_bytes`.
///
/// The struct logger writes its logs as JSON, a step per gas at most, with the memory and all
/// earlier storage slots of the contract in each; the trace byte and response limits bound what a
/// response holds, and the logs are serialized and copied once more when the response is sent. The
/// call, prestate and ERC-7562 tracers grow with the frames and state the execution touches, at
/// most a few bytes per gas.
fn geth_trace_weight_mib(
    opts: &GethDebugTracingOptions,
    gas: u64,
    calls: u64,
    max_trace_bytes: Option<usize>,
    max_response_size: Option<usize>,
) -> u64 {
    // An empty tracer name selects the struct logger, as `DebugInspector` does.
    let recorded = match opts.tracer.as_ref().filter(|tracer| !tracer.as_str().is_empty()) {
        None => {
            let config = &opts.config;
            // Each call applies the step limit on its own.
            let steps = match config.limit {
                Some(limit) if limit > 0 => {
                    (limit / MIN_STRUCT_LOG_JSON_LEN).saturating_mul(calls).min(gas)
                }
                _ => gas,
            };
            let step_bytes = if config.disable_stack == Some(true) {
                STRUCT_LOG_STEP_BYTES_WITHOUT_STACK
            } else {
                STRUCT_LOG_STEP_BYTES
            };
            let mut bytes = steps.saturating_mul(step_bytes);
            if config.disable_storage != Some(true) {
                // The n-th storage step lists n slots.
                let slots = (gas / COLD_SLOAD_GAS).min(steps);
                bytes = bytes.saturating_add(
                    slots.saturating_mul(slots / 2).saturating_mul(STRUCT_LOG_STORAGE_SLOT_BYTES),
                );
            }
            // Memory expansion costs at least words^2 / 512 gas, and return data comes from a
            // call's memory, so each step lists at most that much of either as hex.
            let memory_hex_bytes = gas.saturating_mul(512).isqrt().saturating_mul(64);
            // An explicit enableMemory wins over disableMemory, as in the recorder.
            if config.enable_memory.unwrap_or_else(|| config.disable_memory == Some(false)) {
                bytes = bytes.saturating_add(steps.saturating_mul(memory_hex_bytes));
            }
            // An explicit enableReturnData wins over disableReturnData, as for memory.
            if config
                .enable_return_data
                .unwrap_or_else(|| config.disable_return_data == Some(false))
            {
                bytes = bytes.saturating_add(steps.saturating_mul(memory_hex_bytes));
            }
            // Each call may record the trace byte limit, and all of them the response size.
            let limit = max_trace_bytes
                .map(|max| (max as u64).saturating_mul(calls))
                .into_iter()
                .chain(max_response_size.map(|max| max as u64))
                .min();
            // The logs, the response serialized from them and the copy sent.
            limit.map_or(bytes, |limit| bytes.min(limit)).saturating_mul(3)
        }
        Some(tracer) => tracer_recorded_bytes(tracer, &opts.tracer_config, gas, calls),
    };
    bytes_to_mib(traced_calls_bytes(calls).saturating_add(recorded))
}

/// Returns the most memory, in bytes, that `tracer` with `config` records over `calls` calls with
/// `gas` gas in total.
///
/// A mux tracer records what each of its tracers does.
fn tracer_recorded_bytes(
    tracer: &GethDebugTracerType,
    config: &GethDebugTracerConfig,
    gas: u64,
    calls: u64,
) -> u64 {
    match tracer {
        GethDebugTracerType::BuiltInTracer(tracer) => {
            match tracer {
                GethDebugBuiltInTracerType::NoopTracer |
                GethDebugBuiltInTracerType::StateGasTracer => 0,
                // Every distinct selector needs a call, at least 100 gas, and keeps an entry of
                // under 100 bytes keyed by its string.
                GethDebugBuiltInTracerType::FourByteTracer => gas,
                GethDebugBuiltInTracerType::CallTracer |
                GethDebugBuiltInTracerType::FlatCallTracer => gas.saturating_mul(10),
                GethDebugBuiltInTracerType::PreStateTracer |
                GethDebugBuiltInTracerType::Erc7562Tracer => gas.saturating_mul(20),
                // A config that is not a mux config fails the request before it traces.
                GethDebugBuiltInTracerType::MuxTracer => {
                    config.clone().into_mux_config().map_or(0, |mux| {
                        mux.0.iter().fold(0, |bytes, (tracer, config)| {
                            bytes.saturating_add(tracer_recorded_bytes(
                                tracer,
                                &config.clone().unwrap_or_default(),
                                gas,
                                calls,
                            ))
                        })
                    })
                }
            }
        }
        // The keccak256 preimage tracer is looked up by name before JavaScript. Each call records
        // up to its own byte limit, and its result, the response serialized from it and the copy
        // sent hold the preimages as hex, twice their size.
        GethDebugTracerType::JsTracer(name) if name == KECCAK256_PREIMAGE_TRACER => {
            (DEFAULT_MAX_RECORDED_BYTES as u64).saturating_mul(calls).saturating_mul(7)
        }
        // A JavaScript tracer keeps whatever its code collects, which no trace limit bounds; it is
        // weighed like the largest struct-log trace, so that it still runs next to other work.
        // Nodes that serve untrusted callers should not enable JavaScript tracers.
        GethDebugTracerType::JsTracer(_) => JS_TRACER_BYTES,
    }
}

/// Returns the most memory, in MiB, that the execution witness of a block of `transactions` with
/// `gas` gas used may hold.
///
/// Every slot or account the block touches costs at least a cold `SLOAD` and adds its trie path
/// to the witness, which the response holds once more as hex.
const fn execution_witness_weight_mib(transactions: u64, gas: u64) -> u64 {
    execution_weight_mib(transactions, gas, 1)
        .saturating_add(proof_weight_mib(0, gas / COLD_SLOAD_GAS).saturating_mul(3))
}

/// Returns the most gas the transactions of a block that was not validated can use: their gas
/// limits, at most the block's gas limit. Its header's gas used is whatever its sender wrote.
fn unvalidated_block_gas<B: BlockTrait>(block: &RecoveredBlock<B>) -> u64 {
    block
        .body()
        .transactions()
        .iter()
        .map(|tx| tx.gas_limit())
        .fold(0u64, u64::saturating_add)
        .min(block.header().gas_limit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{eth::helpers::types::EthRpcConverter, EthApi};
    use alloy_consensus::{Header, TxLegacy};
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_primitives::{bytes, keccak256, TxKind, U256};
    use alloy_rpc_types_eth::TransactionRequest;
    use evm2::{bytecode::Bytecode, evm::AccountInfo};
    use reth_chainspec::{ChainSpec, ChainSpecBuilder};
    use reth_db_api::{tables, transaction::DbTxMut};
    use reth_db_common::init::init_genesis;
    use reth_ethereum_primitives::{Block, BlockBody, Transaction};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::StorageEntry;
    use reth_provider::test_utils::{
        create_test_provider_factory, create_test_provider_factory_with_chain_spec,
        ExtendedAccount, MockEthProvider, NoopProvider,
    };
    use reth_rpc_eth_api::{helpers::SpawnBlocking, EthApiServer};
    use reth_testing_utils::generators::{self, generate_key, sign_tx_with_key_pair};
    use reth_transaction_pool::test_utils::testing_pool;
    use reth_trie_common::bundle_state::{AccountStatus, BundleAccount, BundleState, StorageSlot};
    use std::num::NonZeroU32;

    #[tokio::test]
    async fn trace_call_out_of_range_block_error() {
        let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            NoopProvider::default(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::mainnet(),
        )
        .build();
        let debug_api = DebugApi::new(
            eth_api.clone(),
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        );
        let block_id = BlockId::number(0xfffffffff);
        for tx_index in [None, Some(0)] {
            let mut opts: GethDebugTracingCallOptions =
                serde_json::from_value(serde_json::json!({ "tracer": "callTracer" })).unwrap();
            opts.tx_index = tx_index;
            let err = DebugApiServer::debug_trace_call(
                &debug_api,
                Default::default(),
                Some(block_id),
                Some(opts),
            )
            .await
            .unwrap_err();
            assert_eq!(err.code(), -32000);
            assert!(err.message().contains("not found"));
        }

        let err = EthApiServer::call(&eth_api, Default::default(), Some(block_id), None, None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), -32001);
    }

    #[tokio::test]
    async fn struct_logs_halt_past_byte_limit() {
        let provider = MockEthProvider::default();
        let target = Address::with_last_byte(0x42);
        // JUMPDEST PUSH1 0 JUMP: loops until out of gas, recording steps but no memory.
        provider.add_account(
            target,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(bytes!("5b600056")),
        );
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        provider.add_block(header.hash_slow(), Block { header, body: BlockBody::default() });
        let call = TransactionRequest::default().to(target).gas_limit(1_000_000);

        for max_trace_bytes in [None, Some(1 << 16)] {
            let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            )
            .max_trace_bytes(max_trace_bytes)
            .build();
            let debug_api = DebugApi::new(
                eth_api,
                BlockingTaskGuard::new(1),
                &Runtime::test(),
                futures::stream::empty(),
            );
            let result = debug_api.debug_trace_call(call.clone(), None, Default::default()).await;
            match max_trace_bytes {
                None => {
                    let DebugTrace::RawDefault(frame) = result.unwrap() else {
                        panic!("expected raw struct logs")
                    };
                    let logs =
                        serde_json::from_str::<Vec<serde_json::Value>>(frame.struct_logs.get());
                    assert!(logs.unwrap().len() > 100_000);
                }
                Some(_) => assert_eq!(
                    result.unwrap_err().to_string(),
                    "fatal error: trace recorded byte limit exceeded"
                ),
            }
        }
    }

    #[tokio::test]
    async fn struct_logs_share_response_size_limit() {
        let provider = MockEthProvider::default();
        let target = Address::with_last_byte(0x42);
        // JUMPDEST PUSH1 0 JUMP: loops until out of gas, recording steps but no memory.
        provider.add_account(
            target,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(bytes!("5b600056")),
        );
        // The block holds two transactions that call the loop.
        let key = generate_key(&mut generators::rng());
        let transactions = (0..2)
            .map(|nonce| {
                let tx = TxLegacy {
                    nonce,
                    gas_limit: 100_000,
                    to: TxKind::Call(target),
                    ..Default::default()
                };
                sign_tx_with_key_pair(key, Transaction::Legacy(tx))
            })
            .collect::<Vec<_>>();
        let tx_hash = *transactions[1].tx_hash();
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        let block_hash = header.hash_slow();
        let block = Block { header, body: BlockBody { transactions, ..Default::default() } };
        provider.add_block(block_hash, block.clone());
        let call = TransactionRequest::default().to(target).gas_limit(100_000);
        let debug_api = |max_response_size| {
            let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            )
            .max_response_size(max_response_size)
            .build();
            DebugApi::new(
                eth_api,
                BlockingTaskGuard::new(1),
                &Runtime::test(),
                futures::stream::empty(),
            )
        };
        let exceeded = "fatal error: trace recorded byte limit exceeded";

        let DebugTrace::RawDefault(frame) =
            debug_api(None).debug_trace_call(call.clone(), None, Default::default()).await.unwrap()
        else {
            panic!("expected raw struct logs")
        };
        let logs_len = frame.struct_logs.get().len();

        // The struct logs of one call fit in the response, those of two do not.
        let api = debug_api(Some(logs_len + logs_len / 2));
        api.debug_trace_call(call.clone(), None, Default::default()).await.unwrap();
        let bundles =
            vec![Bundle { transactions: vec![call.clone(), call.clone()], block_override: None }];
        let err = api.debug_trace_call_many(bundles, None, None).await.unwrap_err();
        assert_eq!(err.to_string(), exceeded);
        // Neither do those of the two transactions of the block, unless it is traced for a
        // `traceChain` notification, which the response size limit does not bound.
        let block_err =
            format!("internal EVM error occurred when executing transaction {tx_hash}: {exceeded}");
        let err = api.debug_trace_block(block_hash.into(), Default::default()).await.unwrap_err();
        assert_eq!(err.to_string(), block_err);
        let block = Arc::new(block.try_into_recovered().unwrap());
        let traces = api.trace_chain_block(block, Default::default()).await.unwrap();
        assert!(traces.iter().all(|trace| matches!(trace, Some(TraceResult::Success { .. }))));

        let api = debug_api(Some(logs_len / 2));
        let err = api.debug_trace_call(call.clone(), None, Default::default()).await.unwrap_err();
        assert_eq!(err.to_string(), exceeded);
        let err = api.debug_trace_transaction(tx_hash, Default::default()).await.unwrap_err();
        assert_eq!(err.to_string(), block_err);
        let opts = GethDebugTracingCallOptions { tx_index: Some(1), ..Default::default() };
        let err = api.debug_trace_call(call.clone(), None, opts).await.unwrap_err();
        assert_eq!(err.to_string(), exceeded);

        // An empty tracer name selects the default struct logger too.
        let opts: GethDebugTracingCallOptions =
            serde_json::from_value(serde_json::json!({ "tracer": "" })).unwrap();
        let err = api.debug_trace_call(call, None, opts).await.unwrap_err();
        assert_eq!(err.to_string(), exceeded);

        // Other tracers have no budget. The call tracer records the 32 bytes of input of the call
        // this contract makes: PUSH1 0, 0, 32, 0, 0, 0x99, PUSH2 0x1000, CALL, STOP.
        let caller = Address::with_last_byte(0x43);
        provider.add_account(
            caller,
            ExtendedAccount::new(0, U256::ZERO)
                .with_bytecode(bytes!("600060006020600060006099611000f100")),
        );
        let call = TransactionRequest::default().to(caller).gas_limit(100_000);
        let opts: GethDebugTracingCallOptions =
            serde_json::from_value(serde_json::json!({ "tracer": "callTracer" })).unwrap();
        debug_api(Some(1)).debug_trace_call(call, None, opts).await.unwrap();
    }

    #[cfg(feature = "js-tracer")]
    fn js_tracer_opts(timeout: Option<&str>) -> GethDebugTracingOptions {
        GethDebugTracingOptions {
            tracer: Some(GethDebugTracerType::JsTracer(
                "{ fault: function() {}, result: function() { return null; } }".into(),
            )),
            timeout: timeout.map(Into::into),
            ..Default::default()
        }
    }

    #[cfg(feature = "js-tracer")]
    #[test]
    fn js_trace_interrupt_stops_attached_js_tracer() {
        let opts = js_tracer_opts(None);
        let interrupt = JsTraceInterrupt::new(&opts).unwrap();
        let inspector = interrupt.attach(DebugInspector::new(opts).unwrap());
        interrupt.js.as_ref().unwrap().0.interrupt();

        let config = EthEvmConfig::mainnet();
        let mut evm = config.evm_with_env(
            evm2::evm::CacheDB::<evm2::evm::EmptyDB>::default(),
            reth_evm_ethereum::EthEvmEnv::new(evm2::SpecId::CANCUN, Default::default(), 1),
        );
        let tx = alloy_consensus::transaction::Recovered::new_unchecked(
            evm2::ethereum::TxEnvelope::Legacy(alloy_consensus::TxLegacy {
                gas_limit: 1_000_000,
                to: alloy_primitives::TxKind::Call(Address::with_last_byte(1)),
                ..Default::default()
            }),
            Address::ZERO,
        );
        let err = Evm::transact_with_inspector(&mut evm, &tx, inspector).unwrap_err();
        assert_eq!(err.to_string(), "fatal error: JavaScript tracing interrupted");
    }

    #[cfg(feature = "js-tracer")]
    #[test]
    fn js_trace_interrupt_covers_mux_tracers_with_js_children() {
        let mux = |config: serde_json::Value| GethDebugTracingOptions {
            tracer: Some(GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::MuxTracer)),
            tracer_config: serde_json::from_value(config).unwrap(),
            ..Default::default()
        };
        let js = "{ fault: function() {}, result: function() { return null; } }";
        let nested = mux(serde_json::json!({ "muxTracer": { (js): {} } }));
        let nested = serde_json::json!({ "muxTracer": nested.tracer_config });
        for (config, interrupted) in [
            (serde_json::json!({ (js): {} }), true),
            (nested, true),
            (serde_json::json!({ "callTracer": {} }), false),
        ] {
            let opts = mux(config);
            let interrupt = JsTraceInterrupt::new(&opts).unwrap();
            assert_eq!(interrupt.js.is_some(), interrupted);
        }
    }

    #[cfg(feature = "js-tracer")]
    #[tokio::test]
    async fn js_trace_interrupt_times_out_and_interrupts_tracer() {
        let interrupt = JsTraceInterrupt::new(&js_tracer_opts(Some("10ms"))).unwrap();
        let err =
            interrupt.run(std::future::pending::<Result<(), EthApiError>>()).await.unwrap_err();
        assert!(
            matches!(err, EthApiError::ExecutionTimedOut(timeout) if timeout == Duration::from_millis(10))
        );
        assert!(interrupt.js.unwrap().0.is_interrupted());
    }

    #[cfg(feature = "js-tracer")]
    #[test]
    fn js_trace_interrupt_interrupts_tracer_when_dropped_unpolled() {
        let interrupt = JsTraceInterrupt::new(&js_tracer_opts(None)).unwrap();
        let (tracer_interrupt, _) = interrupt.js.clone().unwrap();
        let trace = interrupt.run(std::future::pending::<Result<(), EthApiError>>());
        assert!(!tracer_interrupt.is_interrupted());
        drop(trace);
        assert!(tracer_interrupt.is_interrupted());
    }

    #[test]
    fn witness_preserves_parent_storage_and_code_reads() {
        let address = Address::with_last_byte(1);
        let slots = [B256::with_last_byte(1), B256::with_last_byte(2)];
        let genesis = Genesis::default().extend_accounts([(
            address,
            GenesisAccount::default().with_nonce(Some(1)).with_storage(Some(
                slots.into_iter().map(|slot| (slot, B256::with_last_byte(10))).collect(),
            )),
        )]);
        let factory = create_test_provider_factory_with_chain_spec(Arc::new(
            ChainSpecBuilder::mainnet().genesis(genesis).build(),
        ));
        init_genesis(&factory).unwrap();
        let provider = factory.latest().unwrap();
        let proof = provider.proof(Default::default(), address, &slots).unwrap();
        let mut state = evm2::evm::CacheDB::<evm2::evm::EmptyDB>::default();
        state.cache.accounts.insert(address, None);
        state.cache.storage.entry(address).or_default().wipe();

        let read_code = Bytecode::new_raw(alloy_primitives::bytes!("600100"));
        let created_code = Bytecode::new_raw(alloy_primitives::bytes!("600200"));
        state.cache.contracts.insert(read_code.hash_slow(), read_code.clone());
        let mut output = BundleState::default();
        // Recreating code already read from parent state must not remove it from the witness.
        output.contracts.insert(read_code.hash_slow(), read_code.clone());
        output.contracts.insert(created_code.hash_slow(), created_code.clone());
        let codes = ExecutionWitnessRecord::commit_execution(&mut state, &output);

        for mode in [ExecutionWitnessMode::Legacy, ExecutionWitnessMode::Canonical] {
            let witness = ExecutionWitnessRecord::new(&state)
                .with_canonical_codes(codes.clone())
                .into_execution_witness_without_headers(&provider, mode)
                .unwrap();
            // Canonical mode needs only parent code; legacy also includes execution output.
            let mut expected_codes = vec![read_code.original_bytes()];
            if !mode.is_canonical() {
                expected_codes.push(created_code.original_bytes());
                expected_codes.push(Bytes::new());
                expected_codes.sort_unstable();
            }
            let mut actual_codes = witness.codes;
            actual_codes.sort_unstable();
            assert_eq!(actual_codes, expected_codes);
            for storage in &proof.storage_proofs {
                assert!(!storage.proof.is_empty());
                assert!(storage.proof.iter().all(|node| witness.state.contains(node)));
            }
        }
    }

    #[test]
    fn hashed_post_state_zeroes_destroyed_account_parent_storage() {
        let factory = create_test_provider_factory();
        let address = Address::with_last_byte(1);
        let old_slot = U256::ONE;
        let new_slot = U256::from(2);
        let old_value = U256::from(10);
        let new_value = U256::from(20);
        let hashed_address = keccak256(address);
        let hashed_old_slot = keccak256(B256::from(old_slot));
        let hashed_new_slot = keccak256(B256::from(new_slot));

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .tx_ref()
            .put::<tables::HashedStorages>(
                hashed_address,
                StorageEntry { key: hashed_old_slot, value: old_value },
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let mut bundle_state = BundleState::default();
        bundle_state.state.insert(
            address,
            BundleAccount::new(
                Some(AccountInfo::default()),
                Some(AccountInfo::default()),
                std::iter::once((new_slot, StorageSlot::new_changed(U256::ZERO, new_value)))
                    .collect(),
                AccountStatus::DestroyedChanged,
            ),
        );

        let provider = factory.latest().unwrap();
        let hashed_state = provider.hashed_post_state(&bundle_state).unwrap();
        let storage = &hashed_state.storages[&hashed_address];

        assert_eq!(storage.storage[&hashed_old_slot], U256::ZERO);
        assert_eq!(storage.storage[&hashed_new_slot], new_value);
    }

    #[tokio::test(start_paused = true)]
    async fn trace_call_fails_while_memory_budget_is_in_use() {
        let provider = MockEthProvider::default();
        let target = Address::with_last_byte(0x42);
        provider
            .add_account(target, ExtendedAccount::new(0, U256::ZERO).with_bytecode(bytes!("00")));
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        provider.add_block(header.hash_slow(), Block { header, body: BlockBody::default() });
        let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .memory_budget_mb(NonZeroU32::new(64))
        .build();
        let debug_api = DebugApi::new(
            eth_api.clone(),
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        );
        let call = TransactionRequest::default().to(target).gas_limit(1_000_000);
        let opts: GethDebugTracingCallOptions =
            serde_json::from_value(serde_json::json!({ "tracer": "callTracer" })).unwrap();

        let held = eth_api.memory_budget().unwrap().acquire(64).await.unwrap();
        let err = debug_api.debug_trace_call(call.clone(), None, opts.clone()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "request needs 26 MiB of the RPC memory budget, which is in use"
        );

        drop(held);
        debug_api.debug_trace_call(call, None, opts).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn raw_block_trace_weighs_transaction_gas() {
        let provider = MockEthProvider::default();
        let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .memory_budget_mb(NonZeroU32::new(64))
        .build();
        let debug_api = DebugApi::new(
            eth_api.clone(),
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        );
        // The header claims no gas used, but its transaction may use 1M gas.
        let tx = TxLegacy {
            gas_limit: 1_000_000,
            to: TxKind::Call(Address::with_last_byte(0x42)),
            ..Default::default()
        };
        let transactions = vec![sign_tx_with_key_pair(
            generate_key(&mut generators::rng()),
            Transaction::Legacy(tx),
        )];
        let header = Header { number: 1, gas_limit: 30_000_000, gas_used: 0, ..Default::default() };
        let block = Block { header, body: BlockBody { transactions, ..Default::default() } };
        let opts = serde_json::from_value(serde_json::json!({ "tracer": "callTracer" })).unwrap();

        let _held = eth_api.memory_budget().unwrap().acquire(64).await.unwrap();
        let err = debug_api
            .debug_trace_raw_block(alloy_rlp::encode(&block).into(), opts)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "request needs 26 MiB of the RPC memory budget, which is in use"
        );
    }

    #[test]
    fn execution_witness_weights() {
        // Every touched slot's trie path, held once raw and twice as hex.
        assert_eq!(execution_witness_weight_mib(100, 30_000_000), 359);
        assert_eq!(execution_witness_weight_mib(0, 0), 13);
    }

    #[test]
    fn geth_trace_weights() {
        let opts = |json| serde_json::from_value::<GethDebugTracingOptions>(json).unwrap();
        let (max_trace_bytes, max_response_size) = (Some(320 << 20), Some(160 << 20));
        let weight = |json, gas| {
            geth_trace_weight_mib(&opts(json), gas, 1, max_trace_bytes, max_response_size)
        };

        assert_eq!(weight(serde_json::json!({ "tracer": "callTracer" }), 10_000_000), 112);
        assert_eq!(weight(serde_json::json!({ "tracer": "noopTracer" }), 10_000_000), 16);
        assert_eq!(weight(serde_json::json!({ "tracer": "4byteTracer" }), 10_000_000), 26);
        assert_eq!(
            weight(serde_json::json!({ "tracer": "", "disableStorage": true }), 50_000_000),
            496
        );
        // The keccak256 preimage tracer records up to its own byte limit.
        assert_eq!(
            weight(serde_json::json!({ "tracer": "keccak256PreimageTracer" }), 30_000_000),
            464
        );
        // A mux tracer weighs as much as its tracers together, a JavaScript one included.
        assert_eq!(
            weight(
                serde_json::json!({
                    "tracer": "muxTracer",
                    "tracerConfig": { "callTracer": {}, "prestateTracer": {} }
                }),
                10_000_000
            ),
            303
        );
        assert_eq!(
            weight(
                serde_json::json!({
                    "tracer": "muxTracer",
                    "tracerConfig": { "muxTracer": { "{ result: function() {} }": {} } }
                }),
                21_000
            ),
            496
        );
        assert_eq!(
            weight(serde_json::json!({ "disableStorage": true, "limit": 10_000 }), 10_000_000),
            17
        );
        // The response limit bounds the struct logs, their storage and memory included, which are
        // serialized and copied once more when sent.
        assert_eq!(weight(serde_json::json!({ "disableStorage": true }), 50_000_000), 496);
        assert_eq!(weight(serde_json::json!({ "disableStack": true }), 20_000_000), 496);
        assert_eq!(
            weight(serde_json::json!({ "disableStorage": true, "enableMemory": true }), 300_000),
            496
        );
        // Each call records up to the trace byte limit.
        assert_eq!(
            geth_trace_weight_mib(
                &opts(serde_json::json!({ "disableStorage": true })),
                50_000_000,
                4,
                Some(1 << 20),
                max_response_size
            ),
            40
        );
        assert_eq!(
            weight(
                serde_json::json!({
                    "disableStorage": true, "enableMemory": false, "disableMemory": false
                }),
                300_000
            ),
            weight(serde_json::json!({ "disableStorage": true }), 300_000)
        );
        assert_eq!(
            weight(
                serde_json::json!({ "disableStorage": true, "disableReturnData": false }),
                10_000
            ),
            weight(serde_json::json!({ "disableStorage": true, "enableReturnData": true }), 10_000)
        );
        // Return data adds as much as memory does.
        assert_eq!(
            geth_trace_weight_mib(
                &opts(serde_json::json!({ "disableStorage": true, "enableReturnData": true })),
                10_000,
                1,
                None,
                None
            ),
            geth_trace_weight_mib(
                &opts(serde_json::json!({ "disableStorage": true, "enableMemory": true })),
                10_000,
                1,
                None,
                None
            )
        );
        // Without limits, the estimate stands.
        assert_eq!(
            geth_trace_weight_mib(
                &opts(serde_json::json!({ "disableStack": true })),
                20_000_000,
                1,
                None,
                None
            ),
            25501
        );
        assert_eq!(
            weight(serde_json::json!({ "tracer": "{ result: function() {} }" }), 21_000),
            496
        );
    }
}
