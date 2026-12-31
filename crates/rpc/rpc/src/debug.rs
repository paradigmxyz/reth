use alloy_consensus::{
    transaction::{SignerRecoverable, TxHashRef},
    BlockHeader, Sealable, TxReceipt,
};
use alloy_eips::{eip2718::Encodable2718, BlockId, BlockNumberOrTag};
use alloy_genesis::ChainConfig;
use alloy_primitives::{bytes, hex::decode, uint, Address, BlockNumber, Bytes, B256, U256, U64};
use alloy_rlp::{Decodable, Encodable};
use alloy_rpc_types::BlockTransactionsKind;
use alloy_rpc_types_debug::ExecutionWitness;
use alloy_rpc_types_eth::{
    state::EvmOverrides, Account, AccountInfo, BlockError, Bundle, Index, StateContext,
};
use alloy_rpc_types_trace::{
    common::TraceResult,
    geth::{
        GethDebugBuiltInTracerType, GethDebugTracerType, GethDebugTracingCallOptions,
        GethDebugTracingOptions,
    },
};
use evm2::evm::StateChangeSource;
use evm2_inspectors::tracing::{
    DebugInspector, DebugInspectorError, DebugTrace, StructLogMode, TraceLimits, TransactionContext,
};
use futures::Stream;
use jsonrpsee::{
    core::RpcResult, PendingSubscriptionSink, ResponseSink, ResponseStream, SubscriptionMessage,
};
use parking_lot::RwLock;
use reth_chainspec::{chain_config, ChainSpecProvider, EthereumHardforks};
use reth_consensus::ConsensusError;
use reth_engine_primitives::ConsensusEngineEvent;
use reth_errors::{ProviderError, ProviderResult, RethError};
use reth_evm::{
    execute::{BlockExecutor, BlockTransactionResult, Executor},
    witness::ExecutionWitnessRecord,
    BlockExecutionError, ConfigureEvm, DynDatabase, Evm, EvmEnv, EvmEnvFor,
};
use reth_primitives_traits::{
    constants::GAS_LIMIT_BOUND_DIVISOR, Block as BlockTrait, BlockBody, BlockTy, ReceiptWithBloom,
    Recovered, RecoveredBlock, SealedBlock,
};
use reth_prune_types::PruneSegment;
use reth_rpc_api::DebugApiServer;
use reth_rpc_convert::RpcTxReq;
use reth_rpc_eth_api::{
    helpers::{EthTransactions, InspectedTx, TraceExt},
    AsEthApiError, BoundedCallMany, FromEthApiError, FromEvmError, RpcConvert, RpcNodeCore,
};
use reth_rpc_eth_types::{
    cache::db::apply_block_overrides, simulate::SimulatedState, utils::CallManyBudget, EthApiError,
    StateCacheDb, TransactionSource,
};
use reth_rpc_server_types::{result::internal_rpc_err, ToRpcResult};
use reth_storage_api::{
    BlockBodyIndicesProvider, BlockHashReader, BlockIdReader, BlockReaderIdExt, HeaderProvider,
    ProviderBlock, ProviderHeader, PruneCheckpointReader, ReceiptProviderIdExt,
    StateProviderFactory, StateRootProvider, StorageRootProvider, TransactionVariant,
};
use reth_tasks::{cancel::is_cancelled, pool::BlockingTaskGuard, Runtime};
use reth_transaction_pool::TransactionPool;
use reth_trie_common::{
    root::storage_root_unsorted, updates::TrieUpdates, ExecutionWitnessMode, HashedPostState,
    HashedStorage,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{collections::VecDeque, io, sync::Arc, time::Duration};
use tokio::sync::{AcquireError, OwnedSemaphorePermit};
use tokio_stream::StreamExt;

#[cfg(feature = "js-tracer")]
use alloy_rpc_types_trace::geth::GethDebugTracerConfig;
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

    /// Keep the IO permit with the blocking task even if the caller drops the request.
    async fn read_raw_blocking<R: Send + 'static>(
        &self,
        read: impl FnOnce(&Eth::Provider) -> Result<R, EthApiError> + Send + 'static,
    ) -> RpcResult<R> {
        let eth = self.eth_api();
        let permit =
            eth.acquire_owned_blocking_io().await.map_err(|_| EthApiError::InternalEthError)?;
        let task = eth.spawn_blocking_io(move |eth| {
            let _permit = permit;
            Ok(read(eth.provider()))
        });
        task.await.map_err(Into::into)?.map_err(Into::into)
    }

    /// Traces every transaction of a block through the block executor, see
    /// [`Call::block_executor`](reth_rpc_eth_api::helpers::Call::block_executor).
    ///
    /// A supplied permit stays with the worker if the waiting request times out or is dropped.
    ///
    /// The replay recovers the sender of a transaction the block holds no sender for when it
    /// reaches the transaction. A block from `debug_traceBlock` holds no senders, so overrides of
    /// the pre-execution and block executor hooks it reaches should read `block.sealed_block()`.
    async fn trace_block(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        evm_env: EvmEnvFor<Eth::Evm>,
        opts: GethDebugTracingOptions,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<Vec<TraceResult<DebugTrace, String>>, Eth::Error> {
        let results = Vec::with_capacity(block.body().transactions().len());
        self.trace_block_with(block, evm_env, opts, permit, results, |results, result| {
            results.push(result);
            Ok(())
        })
        .await
    }

    /// Same as [`Self::trace_block`], but passes the result of each transaction to `push`, in block
    /// order, as soon as the transaction is traced, and returns `results` after the last one.
    ///
    /// `push` runs on the tracing thread, so it may block. An error from `push` stops the trace
    /// and is returned.
    async fn trace_block_with<T, F>(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        evm_env: EvmEnvFor<Eth::Evm>,
        opts: GethDebugTracingOptions,
        permit: Option<OwnedSemaphorePermit>,
        mut results: T,
        mut push: F,
    ) -> Result<T, Eth::Error>
    where
        T: Send + 'static,
        F: FnMut(&mut T, TraceResult<DebugTrace, String>) -> Result<(), Eth::Error>
            + Send
            + 'static,
    {
        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                let _permit = permit;

                eth_api.apply_pre_execution_changes(&block, &mut db)?;

                let block_env = *evm_env.block_env();
                let homestead = eth_api
                    .provider()
                    .chain_spec()
                    .is_homestead_active_at_block(block.header().number());

                let mut transactions = block.body().transactions().iter().enumerate().peekable();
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
                    let sender = match block.senders().get(index) {
                        Some(sender) => Ok(*sender),
                        // Depending on EIP-2 we need to recover the transactions differently.
                        None if homestead => tx.recover_signer(),
                        None => tx.recover_signer_unchecked(),
                    }
                    .map_err(Eth::Error::from_eth_err)?;
                    let tx = Recovered::new_unchecked(tx, sender);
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

                    push(&mut results, TraceResult::Success { result, tx_hash: Some(tx_hash) })?;
                    if transactions.peek().is_some() {
                        inspector.fuse().map_err(Eth::Error::from_eth_err)?;
                        inspector.set_limits(response.limit(trace_limits));
                        // need to apply the state changes of this transaction before executing the
                        // next transaction
                        executor.commit_transaction(output).map_err(Eth::Error::from_evm_err)?;
                        inspector.set_next_log_index(
                            executor.receipts().iter().map(|receipt| receipt.logs().len()).sum(),
                        );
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
                        inspector.set_next_log_index(
                            executor.receipts().iter().map(|receipt| receipt.logs().len()).sum(),
                        );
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
    /// Note, the parent of this block must be present, or it will fail. Unless the block is
    /// already stored, its header must extend its parent: the next block number, a timestamp no
    /// earlier than the parent's and a gas limit within the parent's bound or the RPC gas cap.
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
        let permit =
            self.acquire_trace_permit().await.map_err(|_| EthApiError::InternalEthError)?;
        let block: ProviderBlock<Eth::Provider> = Decodable::decode(&mut rlp_block.as_ref())
            .map_err(BlockError::RlpDecodeRawBlock)
            .map_err(Eth::Error::from_eth_err)?;
        // A stored header already passed consensus, which may allow gas limit changes the check
        // doesn't, such as the London elasticity doubling.
        if self
            .provider()
            .header(block.header().hash_slow())
            .map_err(Eth::Error::from_eth_err)?
            .is_none()
        {
            self.ensure_header_extends_parent(block.header())?;
        }

        let evm_env = self
            .eth_api()
            .evm_config()
            .evm_env(block.header())
            .map_err(RethError::other)
            .map_err(Eth::Error::from_eth_err)?;

        // The replay recovers each sender when it reaches its transaction, so a transaction that
        // fails stops the recovery of the rest.
        let block = RecoveredBlock::new_sealed(SealedBlock::seal_slow(block), Vec::new());

        // Dropping the replay cancels it before its next transaction.
        reth_concurrency::_async::time::timeout(
            RAW_BLOCK_TRACE_TIMEOUT,
            self.trace_block(Arc::new(block), evm_env, opts, Some(permit)),
        )
        .await
        .map_err(|_| {
            Eth::Error::from_eth_err(EthApiError::ExecutionTimedOut(RAW_BLOCK_TRACE_TIMEOUT))
        })?
    }

    /// Checks that a header consensus has not validated extends its parent, so the block is not
    /// traced with a hardfork older than its parent's or a gas limit the chain wouldn't allow.
    ///
    /// The header must have the next block number and a timestamp no earlier than its parent's;
    /// chains with sub-second blocks give consecutive blocks the same timestamp. Its gas limit may
    /// exceed the parent's by the consensus bound, or reach the RPC gas cap.
    fn ensure_header_extends_parent(
        &self,
        header: &ProviderHeader<Eth::Provider>,
    ) -> Result<(), Eth::Error> {
        let parent = self
            .provider()
            .header(header.parent_hash())
            .map_err(Eth::Error::from_eth_err)?
            .ok_or_else(|| EthApiError::HeaderNotFound(header.parent_hash().into()))?;
        let max_gas_limit = parent
            .gas_limit()
            .saturating_add(parent.gas_limit() / GAS_LIMIT_BOUND_DIVISOR)
            .max(self.eth_api().call_gas_limit());

        let err = if parent.number().checked_add(1) != Some(header.number()) {
            ConsensusError::ParentBlockNumberMismatch {
                parent_block_number: parent.number(),
                block_number: header.number(),
            }
        } else if header.timestamp() < parent.timestamp() {
            ConsensusError::TimestampIsInPast {
                parent_timestamp: parent.timestamp(),
                timestamp: header.timestamp(),
            }
        } else if header.gas_limit() > max_gas_limit {
            ConsensusError::GasLimitInvalidIncrease {
                parent_gas_limit: parent.gas_limit(),
                child_gas_limit: header.gas_limit(),
            }
        } else {
            return Ok(())
        };
        Err(EthApiError::InvalidParams(err.to_string()).into())
    }

    /// Replays a block and returns the trace of each transaction.
    pub async fn debug_trace_block(
        &self,
        block_id: BlockId,
        opts: GethDebugTracingOptions,
    ) -> Result<Vec<TraceResult<DebugTrace, String>>, Eth::Error> {
        let (block, evm_env) = self.block_to_trace(block_id).await?;
        self.trace_block(block, evm_env, opts, None).await
    }

    /// Same as [`Self::debug_trace_block`], but sends the JSON-RPC result in parts: the list
    /// opens with the trace of the first transaction and every other trace follows as soon as its
    /// transaction is traced.
    ///
    /// The tracing permit is acquired before the block is looked up and held until the last
    /// transaction is traced, which doesn't wait for the client to read the parts. Dropping the
    /// stream cancels the replay before its next transaction.
    pub async fn debug_trace_block_stream(
        &self,
        block_id: BlockId,
        opts: GethDebugTracingOptions,
    ) -> Result<ResponseStream, Eth::Error> {
        let permit = self.acquire_trace_permit().await.ok();
        let (block, evm_env) = self.block_to_trace(block_id).await?;
        let this = self.clone();
        Ok(ResponseStream::new(move |tx| async move {
            let parts = tx.clone();
            let first = this
                .trace_block_with(block, evm_env, opts, permit, true, move |first, result| {
                    let prefix: &[u8] = if std::mem::take(first) { b"[" } else { b"," };
                    // If the response was dropped or exceeds the size limit, the client gets
                    // that instead of this error.
                    send_trace(&parts, prefix, result).map_err(|err| {
                        Eth::Error::from_eth_err(EthApiError::Internal(RethError::other(err)))
                    })
                })
                .await?;
            let end: &'static [u8] = if first { b"[]" } else { b"]" };
            tx.send(end.into()).map_err(|_| Eth::Error::from_eth_err(EthApiError::InternalEthError))
        }))
    }

    /// Looks up a block to replay and the EVM environment to replay it in.
    async fn block_to_trace(
        &self,
        block_id: BlockId,
    ) -> Result<(Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>, EvmEnvFor<Eth::Evm>), Eth::Error>
    {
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
        Ok((block, evm_env))
    }

    /// Trace the transaction according to the provided options.
    ///
    /// Ref: <https://geth.ethereum.org/docs/developers/evm-tracing/built-in-tracers>
    pub async fn debug_trace_transaction(
        &self,
        tx_hash: B256,
        opts: GethDebugTracingOptions,
    ) -> Result<DebugTrace, Eth::Error> {
        let permit = self.acquire_trace_permit().await;
        let Some((TransactionSource::Block { transaction: tx, index, .. }, block, mut bal)) =
            self.eth_api().transaction_and_block_and_maybe_bal(tx_hash).await?
        else {
            return Err(EthApiError::TracingTransactionNotFound.into())
        };
        let index = index as usize;

        // Only these tracers can report call logs, a new tracer that does must be added here.
        let needs_log_index = matches!(
            opts.tracer,
            Some(GethDebugTracerType::BuiltInTracer(
                GethDebugBuiltInTracerType::CallTracer |
                    GethDebugBuiltInTracerType::Erc7562Tracer |
                    GethDebugBuiltInTracerType::MuxTracer
            ))
        );
        // On the BAL path, use receipts for block-level log indices or replay if they are missing.
        let mut next_log_index = 0;
        if needs_log_index && index > 0 && bal.is_some() {
            if let Some(receipts) = self
                .eth_api()
                .cache()
                .get_receipts(block.hash())
                .await
                .map_err(Eth::Error::from_eth_err)?
            {
                next_log_index =
                    receipts.iter().take(index).map(|receipt| receipt.logs().len()).sum();
            } else {
                bal = None;
            }
        }

        let interrupt = JsTraceInterrupt::new(&opts)?;
        let tracer_interrupt = interrupt.clone();
        let trace = self.eth_api().spawn_with_state_at_block(
            block.parent_hash(),
            move |eth_api, mut db| {
                let _permit = permit;
                let inspector = new_debug_inspector(opts).map_err(Eth::Error::from_eth_err)?;
                let limits =
                    ResponseBudget::new(&inspector, eth_api.eth_api_settings().max_response_size)
                        .limit(eth_api.trace_limits());
                let mut inspector = tracer_interrupt.attach(inspector.with_limits(limits));
                // configure env for the target transaction
                let tx_env = eth_api.evm_config().tx_env(tx);
                let InspectedTx { mut inspector, result, evm_env } = eth_api
                    .inspect_transaction_in_block(
                        &block,
                        &mut db,
                        |replayed_logs| {
                            inspector.set_next_log_index(next_log_index + replayed_logs);
                            inspector
                        },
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
                        &result,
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

        // Check if we need to replay transactions for a specific tx_index
        if let Some(tx_idx) = tx_index {
            return self
                .debug_trace_call_at_tx_index(call, at, tx_idx as usize, tracing_options, overrides)
                .await;
        }

        let permit = self.acquire_trace_permit().await;
        let interrupt = JsTraceInterrupt::new(&tracing_options)?;
        let tracer_interrupt = interrupt.clone();
        let this = self.clone();
        let trace =
            self.eth_api().spawn_with_call_at(call, at, overrides, move |db, evm_env, tx_env| {
                let _permit = permit;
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
    ) -> Result<DebugTrace, Eth::Error> {
        let permit = self.acquire_trace_permit().await;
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
                let _permit = permit;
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
        let permit = self.acquire_trace_permit().await;
        let mut budget = CallManyBudget::for_bundles(&bundles, self.eth_api().call_gas_limit())?;

        let StateContext { transaction_index, block_number } = state_context.unwrap_or_default();
        let transaction_index = transaction_index.unwrap_or_default();

        let target_block = block_number.unwrap_or_default();
        let block = self
            .eth_api()
            .recovered_block(target_block)
            .await?
            .ok_or(EthApiError::HeaderNotFound(target_block))?;
        let mut evm_env =
            self.eth_api().evm_env_for_header(block.sealed_block().sealed_header())?;

        let opts = opts.unwrap_or_default();
        let GethDebugTracingCallOptions { tracing_options, mut state_overrides, .. } = opts;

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
                let _permit = permit;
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

                    // The block overrides hold for every transaction in the bundle, so apply them
                    // once rather than before each call. An empty bundle applies none, as before,
                    // when its overrides were only applied with a transaction.
                    let mut bundle_evm_env = evm_env.clone();
                    if let Some(block_override) = block_override &&
                        !transactions.is_empty()
                    {
                        apply_block_overrides(block_override, &mut db, &mut bundle_evm_env);
                    }

                    let mut transactions = transactions.into_iter().peekable();
                    while let Some(tx) = transactions.next() {
                        if is_cancelled() {
                            return Err(EthApiError::InternalEthError.into())
                        }
                        // apply state overrides only once, before the first transaction
                        let state_overrides = state_overrides.take();
                        let overrides = EvmOverrides::state(state_overrides);

                        let (evm_env, mut tx_env) = eth_api.prepare_call_env(
                            bundle_evm_env.clone(),
                            tx,
                            &mut db,
                            overrides,
                        )?;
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
        self.execution_witness(hash.into(), mode, None).await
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
        self.execution_witness(block_id, mode, None).await
    }

    /// Generates an execution witness, using the given recovered block.
    pub async fn debug_execution_witness_for_block(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        mode: ExecutionWitnessMode,
    ) -> Result<ExecutionWitness, Eth::Error> {
        self.execution_witness_for_block(block, mode, None).await
    }

    /// Generates an execution witness for the block with the given id, see
    /// [`Self::execution_witness_for_block`].
    async fn execution_witness(
        &self,
        block_id: BlockId,
        mode: Option<ExecutionWitnessMode>,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<ExecutionWitness, Eth::Error> {
        let block = self
            .eth_api()
            .recovered_block(block_id)
            .await?
            .ok_or(EthApiError::HeaderNotFound(block_id))?;

        self.execution_witness_for_block(block, mode.unwrap_or_default(), permit).await
    }

    /// Generates an execution witness, using the given recovered block.
    ///
    /// The block executes without cancellation checks, so a supplied permit stays with the worker
    /// if the waiting request is dropped.
    async fn execution_witness_for_block(
        &self,
        block: Arc<RecoveredBlock<ProviderBlock<Eth::Provider>>>,
        mode: ExecutionWitnessMode,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Result<ExecutionWitness, Eth::Error> {
        let block_number = block.header().number();
        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                let _permit = permit;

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
        let permit = self.acquire_trace_permit().await;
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
                let _permit = permit;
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
        let permit = self.acquire_trace_permit().await;
        self.inner
            .eth_api
            .spawn_blocking_io(move |this| {
                let _permit = permit;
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
    /// holds the roots before that transaction. A bad block's header must extend its parent like a
    /// raw block's, see [`Self::debug_trace_raw_block`].
    pub async fn intermediate_roots(&self, block_hash: B256) -> Result<Vec<B256>, Eth::Error> {
        let permit = self.acquire_trace_permit().await;
        let block = match self.eth_api().recovered_block(block_hash.into()).await? {
            Some(block) => block,
            None => {
                let block = self
                    .inner
                    .bad_block_store
                    .get(block_hash)
                    .ok_or(EthApiError::HeaderNotFound(block_hash.into()))?
                    .block;
                // Bad blocks include blocks that failed header validation against their parent.
                self.ensure_header_extends_parent(block.header())?;
                block
            }
        };
        let evm_env = self.eth_api().evm_env_for_header(block.sealed_block().sealed_header())?;

        self.eth_api()
            .spawn_with_state_at_block(block.parent_hash(), move |eth_api, mut db| {
                let _permit = permit;
                let tx_count = block.body().transactions().len();
                let state = eth_api.apply_pre_execution_changes(&block, &mut db)?;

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

                let provider = &***db.db.inner();
                let mut simulated = SimulatedState::default();
                simulated.extend(provider, &state).map_err(Eth::Error::from_eth_err)?;
                simulated
                    .intermediate_roots(provider, &transaction_states)
                    .map_err(Eth::Error::from_eth_err)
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

/// Sends `result` after `prefix` as the next parts of a streamed block trace.
///
/// The struct logs of a default trace are already JSON, which can be most of the trace, so they
/// are sent as a part of their own instead of being copied into the serialized trace.
fn send_trace(
    sink: &ResponseSink,
    prefix: &[u8],
    result: TraceResult<DebugTrace, String>,
) -> Result<(), serde_json::Error> {
    /// The struct logs are the last field of the frame, and the hex `txHash` that may follow it
    /// can't contain this.
    const EMPTY_LOGS: &[u8] = br#""structLogs":[]"#;

    let TraceResult::Success { result: DebugTrace::RawDefault(mut frame), tx_hash } = result else {
        return sink.send_json(prefix, &result)
    };
    let logs = std::mem::replace(&mut frame.struct_logs, RawValue::from_string("[]".to_owned())?);
    let mut head = prefix.to_vec();
    serde_json::to_writer(
        &mut head,
        &TraceResult::<_, String>::Success { result: DebugTrace::RawDefault(frame), tx_hash },
    )?;
    let Some(at) = head.windows(EMPTY_LOGS.len()).rposition(|field| field == EMPTY_LOGS) else {
        return Err(serde_json::Error::io(io::Error::other("struct logs not found in the trace")))
    };
    // The struct logs replace the empty list at the end of the field.
    let end = at + EMPTY_LOGS.len();
    let mut head = bytes::Bytes::from(head);
    let tail = head.split_off(end);
    head.truncate(end - b"[]".len());
    let logs = bytes::Bytes::from(Box::<str>::from(logs).into_boxed_bytes());
    [head, logs, tail].into_iter().try_for_each(|part| {
        sink.send(part).map_err(|_| serde_json::Error::io(io::ErrorKind::BrokenPipe.into()))
    })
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
            .read_raw_blocking(move |provider| {
                let block = expired_or_unknown(provider, provider.block_by_id(block_id))?;
                let Some(block) = block else { return Ok(None) };
                let mut res = Vec::new();
                block.encode(&mut res);
                Ok(Some(res.into()))
            })
            .await?
            .ok_or(EthApiError::HeaderNotFound(block_id))?;
        Ok(block)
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
        self.read_raw_blocking(move |provider| {
            let block = provider.block_with_senders_by_id(block_id, TransactionVariant::NoHash);
            let block = expired_or_unknown(provider, block)?;
            let txs = block.unwrap_or_default().into_transactions_recovered();
            Ok(txs.map(|tx| tx.encoded_2718().into()).collect())
        })
        .await
    }

    /// Handler for `debug_getRawReceipts`
    async fn raw_receipts(&self, block_id: BlockId) -> RpcResult<Vec<Bytes>> {
        self.read_raw_blocking(move |provider| {
            let Some(receipts) = provider.receipts_by_block_id(block_id)? else {
                // Receipts missing below the prune checkpoint are pruned history. Any number
                // resolves, so the hash lookup tells whether the block is known.
                if let Some(number) = provider.block_number_for_id(block_id)? &&
                    provider.block_hash(number)?.is_some()
                {
                    ensure_receipts_not_pruned(provider, number)?;
                }
                return Err(EthApiError::HeaderNotFound(block_id))
            };
            let encode = |receipt| ReceiptWithBloom::from(receipt).encoded_2718().into();
            Ok(receipts.into_iter().map(encode).collect())
        })
        .await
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
                let permit = reth_concurrency::_async::select! {
                    _ = sink.closed() => break,
                    permit = this.acquire_trace_permit() => match permit {
                        Ok(permit) => permit,
                        Err(err) => {
                            tracing::debug!(target: "rpc::debug", %err, "Failed to acquire trace permit");
                            break
                        }
                    }
                };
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
                drop(permit);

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
    ) -> RpcResult<ResponseStream> {
        self.debug_trace_block_stream(block.into(), opts.unwrap_or_default())
            .await
            .map_err(Into::into)
    }

    /// Handler for `debug_traceBlockByNumber`
    async fn debug_trace_block_by_number(
        &self,
        block: BlockNumberOrTag,
        opts: Option<GethDebugTracingOptions>,
    ) -> RpcResult<ResponseStream> {
        self.debug_trace_block_stream(block.into(), opts.unwrap_or_default())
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
        bundles: BoundedCallMany<Vec<Bundle<RpcTxReq<Eth::NetworkTypes>>>>,
        state_context: Option<StateContext>,
        opts: Option<GethDebugTracingCallOptions>,
    ) -> RpcResult<Vec<Vec<DebugTrace>>> {
        Self::debug_trace_call_many(self, bundles.0, state_context, opts).await.map_err(Into::into)
    }

    /// Handler for `debug_executionWitness`
    async fn debug_execution_witness(
        &self,
        block: BlockId,
        mode: Option<ExecutionWitnessMode>,
    ) -> RpcResult<ExecutionWitness> {
        let permit = self.acquire_trace_permit().await.ok();
        self.execution_witness(block, mode, permit).await.map_err(Into::into)
    }

    /// Handler for `debug_executionWitnessByBlockHash`
    async fn debug_execution_witness_by_block_hash(
        &self,
        hash: B256,
        mode: Option<ExecutionWitnessMode>,
    ) -> RpcResult<ExecutionWitness> {
        let permit = self.acquire_trace_permit().await.ok();
        self.execution_witness(hash.into(), mode, permit).await.map_err(Into::into)
    }

    /// Handler for `debug_accountAt`
    async fn debug_account_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> RpcResult<Option<Account>> {
        Self::debug_account_at(self, block_id, tx_index, address).await.map_err(Into::into)
    }

    /// Handler for `debug_accountInfoAt`
    async fn debug_account_info_at(
        &self,
        block_id: BlockId,
        tx_index: Index,
        address: Address,
    ) -> RpcResult<Option<AccountInfo>> {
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
        Ok(chain_config(&*self.provider().chain_spec()))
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
        let permit = self.acquire_trace_permit().await.ok();
        let entry = self
            .inner
            .bad_block_store
            .get(block_hash)
            .ok_or_else(|| internal_rpc_err("bad block not found in cache"))?;
        // Bad blocks include blocks that failed header validation against their parent.
        self.ensure_header_extends_parent(entry.block.header()).map_err(Into::into)?;

        let evm_env = self
            .eth_api()
            .evm_config()
            .evm_env(entry.block.header())
            .map_err(RethError::other)
            .to_rpc_result()?;

        let opts = opts.map(|o| o.tracing_options).unwrap_or_default();
        self.trace_block(entry.block.clone(), evm_env, opts, permit).await.map_err(Into::into)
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

/// Turns [`ProviderError::BlockExpired`] into `None` if the block has no header.
///
/// The provider reports every number below its first body as expired. On a chain with a nonzero
/// genesis number, that includes blocks that never existed.
fn expired_or_unknown<B>(
    provider: &impl BlockHashReader,
    block: ProviderResult<Option<B>>,
) -> ProviderResult<Option<B>> {
    if let Err(ProviderError::BlockExpired { requested, .. }) = &block &&
        provider.block_hash(*requested)?.is_none()
    {
        return Ok(None)
    }
    block
}

/// Returns [`EthApiError::PrunedHistoryUnavailable`] if the receipts of `number` are pruned.
fn ensure_receipts_not_pruned(
    provider: &(impl PruneCheckpointReader + BlockBodyIndicesProvider),
    number: BlockNumber,
) -> Result<(), EthApiError> {
    let Some((_, checkpoint)) = provider
        .get_prune_checkpoints_for_availability()?
        .into_iter()
        .find(|(segment, _)| *segment == PruneSegment::Receipts)
    else {
        return Ok(())
    };
    let mut earliest_available = checkpoint.block_number.map_or(0, |block| block + 1);
    // An interrupted pruner saves the previous block, leaving this block partly pruned.
    if let Some(tx_number) = checkpoint.tx_number &&
        provider
            .block_body_indices(earliest_available)?
            .is_some_and(|indices| indices.tx_num_range().contains(&tx_number))
    {
        earliest_available += 1;
    }
    if number < earliest_available {
        return Err(EthApiError::PrunedHistoryUnavailable { requested: number, earliest_available })
    }
    Ok(())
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
                return reth_concurrency::_async::time::timeout(timeout, trace)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{eth::helpers::types::EthRpcConverter, EthApi};
    use alloy_consensus::{Header, TxLegacy};
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_primitives::{bytes, keccak256, Signature, TxKind, U256};
    use alloy_rpc_types_eth::{
        error::EthRpcErrorCode,
        state::{AccountOverride, StateOverride},
        TransactionRequest,
    };
    use alloy_rpc_types_trace::geth::{CallConfig, GethTrace};
    use evm2::{
        bytecode::Bytecode,
        evm::{AccountInfo, InMemoryDB},
    };
    use evm2_inspectors::tracing::RawDefaultFrame;
    use jsonrpsee::{types::ErrorCode, RpcModule};
    use reth_chain_state::{CanonicalInMemoryStateWriter, ExecutedBlock, NewCanonicalChain};
    use reth_chainspec::{ChainSpec, ChainSpecBuilder};
    use reth_db_api::{tables, transaction::DbTxMut};
    use reth_db_common::init::{init_genesis, init_genesis_with_settings};
    use reth_ethereum_primitives::{
        Block, BlockBody, EthPrimitives, Transaction, TransactionSigned,
    };
    use reth_evm_ethereum::EthEvmConfig;
    use reth_execution_types::BlockExecutionOutput;
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::StorageEntry;
    use reth_provider::{
        providers::BlockchainProvider,
        static_file::{SegmentHeader, SegmentRangeInclusive},
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_chain_spec,
            create_test_provider_factory_with_genesis_block_number,
            create_test_provider_factory_with_in_memory_state_writer, ExtendedAccount,
            MockEthProvider, MockNodeTypesWithDB, NoopProvider,
        },
        BlockWriter, ExecutionOutcome, ProviderFactory, PruneCheckpointWriter, SaveBlocksInput,
        StageCheckpointWriter, StaticFileProviderFactory, StaticFileSegment, StaticFileWriter,
    };
    use reth_prune_types::{PruneCheckpoint, PruneMode, PruneModes};
    use reth_rpc_eth_api::{
        helpers::GetBlockAccessList,
        node::{RpcNodeCoreAdapter, RpcNodeCoreExt},
        EthApiServer,
    };
    use reth_rpc_eth_types::cache::db::apply_state_overrides_with_state;
    use reth_storage_api::{HashedPostStateProvider, StateProviderBox, StorageSettings};
    use reth_testing_utils::generators::{
        self, generate_key, random_block, random_receipt, sign_tx_with_key_pair, BlockParams,
    };
    use reth_transaction_pool::test_utils::{testing_pool, TestPool};
    use reth_trie_common::{
        bundle_state::{AccountStatus, BundleAccount, BundleState, StorageSlot},
        SortedTrieData,
    };

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    type MockDebugApi = DebugApi<
        EthApi<
            RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
            EthRpcConverter<ChainSpec>,
        >,
    >;

    /// Parent of the blocks traced by the header tests: number 1 with a 30M gas limit.
    fn header_test_parent() -> Header {
        Header { number: 1, timestamp: 100, gas_limit: 30_000_000, ..Default::default() }
    }

    fn header_test_debug_api(
        gas_cap: u64,
        events: Vec<ConsensusEngineEvent<EthPrimitives>>,
    ) -> MockDebugApi {
        let provider = MockEthProvider::default();
        let parent = header_test_parent();
        provider.add_header(parent.hash_slow(), parent);
        let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .gas_cap(gas_cap.into())
        .build();
        DebugApi::new(
            eth_api,
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::iter(events),
        )
    }

    /// Returns a child of [`header_test_parent`] changed by `f`.
    fn header_test_block(f: impl FnOnce(&mut Header)) -> Block {
        let parent = header_test_parent();
        let mut header = Header {
            parent_hash: parent.hash_slow(),
            number: 2,
            timestamp: parent.timestamp,
            gas_limit: parent.gas_limit,
            ..Default::default()
        };
        f(&mut header);
        Block { header, body: Default::default() }
    }

    #[reth_concurrency::test]
    async fn trace_raw_block_requires_header_to_extend_parent() {
        let max_increase = 30_000_000 + 30_000_000 / GAS_LIMIT_BOUND_DIVISOR;
        for (gas_cap, block, expected) in [
            (1_000_000, header_test_block(|_| {}), None),
            (1_000_000, header_test_block(|h| h.gas_limit = max_increase), None),
            (100_000_000, header_test_block(|h| h.gas_limit = 100_000_000), None),
            (
                1_000_000,
                header_test_block(|h| h.gas_limit = max_increase + 1),
                Some("child gas_limit 30029297 exceeds the max allowed increase (30000000/1024)"),
            ),
            (
                100_000_000,
                header_test_block(|h| h.gas_limit = u64::MAX),
                Some(
                    "child gas_limit 18446744073709551615 exceeds the max allowed increase (30000000/1024)",
                ),
            ),
            (
                100_000_000,
                header_test_block(|h| h.timestamp = 99),
                Some("block timestamp 99 is in the past compared to the parent timestamp 100"),
            ),
            (
                100_000_000,
                header_test_block(|h| h.number = 3),
                Some("block number 3 does not match parent block number 1"),
            ),
        ] {
            let debug_api = header_test_debug_api(gas_cap, Vec::new());
            let rlp_block = alloy_rlp::encode(&block).into();
            let result = debug_api.debug_trace_raw_block(rlp_block, Default::default()).await;
            match expected {
                None => assert!(result.unwrap().is_empty()),
                Some(expected) => assert_eq!(result.unwrap_err().to_string(), expected),
            }
        }

        // A stored header passed consensus, so a gas limit jump past the bound still traces.
        let block = header_test_block(|h| h.gas_limit = 60_000_000);
        let debug_api = header_test_debug_api(1_000_000, Vec::new());
        debug_api.provider().add_header(block.header.hash_slow(), block.header.clone());
        let result =
            debug_api.debug_trace_raw_block(alloy_rlp::encode(&block).into(), Default::default());
        assert!(result.await.unwrap().is_empty());
    }

    #[reth_concurrency::test]
    async fn trace_raw_block_recovers_senders_as_replay_reaches_them() {
        let key = generate_key(&mut generators::rng());
        let mut block = header_test_block(|_| {});
        block.body.transactions = vec![
            sign_tx_with_key_pair(
                key,
                Transaction::Legacy(TxLegacy { gas_limit: 100_000_000, ..Default::default() }),
            ),
            // No sender can be recovered from this signature.
            TransactionSigned::new_unhashed(
                Transaction::Legacy(TxLegacy::default()),
                Signature::new(U256::ZERO, U256::ZERO, false),
            ),
        ];
        let debug_api = header_test_debug_api(1_000_000, Vec::new());
        let rlp_block = alloy_rlp::encode(&block).into();
        let err = debug_api.debug_trace_raw_block(rlp_block, Default::default()).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "transaction gas limit 100000000 is more than blocks available gas 30000000"
        );
    }

    #[reth_concurrency::test]
    async fn trace_bad_block_requires_header_to_extend_parent() {
        let block = SealedBlock::seal_slow(header_test_block(|h| h.gas_limit = u64::MAX));
        let hash = block.hash();
        let debug_api = header_test_debug_api(
            100_000_000,
            vec![ConsensusEngineEvent::InvalidBlock {
                block: Box::new(block),
                error: "invalid header".to_string(),
            }],
        );
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            while debug_api.inner.bad_block_store.get(hash).is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let expected =
            "child gas_limit 18446744073709551615 exceeds the max allowed increase (30000000/1024)";
        let err = DebugApiServer::debug_trace_bad_block(&debug_api, hash, None).await.unwrap_err();
        assert_eq!(err.code(), -32602);
        assert_eq!(err.message(), expected);
        let err =
            DebugApiServer::debug_intermediate_roots(&debug_api, hash, None).await.unwrap_err();
        assert_eq!(err.code(), -32602);
        assert_eq!(err.message(), expected);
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
    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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
        let proof = provider.proof(address, &slots).unwrap();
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
    async fn debug_trace_transaction_counts_pruned_logs() {
        // Cached BALs are only used from Cancun on.
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        let target = Address::with_last_byte(0x42);
        provider.add_account(
            target,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(bytes!("60006000a060006000a000")),
        );
        let key = generate_key(&mut generators::rng());
        let sender = Address::from_raw_public_key(&key.public_key().serialize_uncompressed()[1..]);
        let transactions = (0..2)
            .map(|nonce| {
                sign_tx_with_key_pair(
                    key,
                    Transaction::Legacy(TxLegacy {
                        nonce,
                        gas_limit: 100_000,
                        to: TxKind::Call(target),
                        ..Default::default()
                    }),
                )
            })
            .collect::<Vec<_>>();
        let tx_hash = *transactions[1].tx_hash();
        let header = Header {
            number: 1,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(0),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            ..Default::default()
        };
        let block_hash = header.hash_slow();
        provider.add_block(
            block_hash,
            Block { header, body: BlockBody { transactions, ..Default::default() } },
        );
        let evm_config = EthEvmConfig::new(provider.chain_spec());
        let api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            evm_config,
        )
        .modify_eth_state_cache_config(|config| config.cache_computed_bals = true)
        .build();
        assert!(!api.get_block_access_list(block_hash.into()).await.unwrap().unwrap().is_empty());
        let (_, cached_bal) =
            api.cache().get_recovered_block_and_maybe_bal(block_hash).await.unwrap().unwrap();
        assert!(cached_bal.is_some());
        assert!(api.cache().get_receipts(block_hash).await.unwrap().is_none());
        let debug = DebugApi::new(
            api,
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        );
        let trace = debug
            .debug_trace_transaction(
                tx_hash,
                GethDebugTracingOptions::call_tracer(CallConfig::default().with_log()),
            )
            .await
            .unwrap();
        let DebugTrace::Geth(GethTrace::CallTracer(frame)) = trace else {
            panic!("expected call trace")
        };
        assert_eq!(frame.logs.iter().map(|log| log.index.unwrap()).collect::<Vec<_>>(), [2, 3]);

        // The BAL has the sender's nonce at the target. Make ordinary replay fail on the prefix
        // so successful traces demonstrate that they kept using the cached BAL.
        provider.add_account(sender, ExtendedAccount::new(1, U256::ZERO));
        let noop = GethDebugTracingOptions::default()
            .with_tracer(GethDebugBuiltInTracerType::NoopTracer.into());
        let trace = debug.debug_trace_transaction(tx_hash, noop).await.unwrap();
        assert!(matches!(trace, DebugTrace::Geth(GethTrace::NoopTracer(_))));
        let trace = debug
            .debug_trace_transaction(tx_hash, GethDebugTracingOptions::default())
            .await
            .unwrap();
        assert!(matches!(trace, DebugTrace::RawDefault(_)));
    }

    #[reth_concurrency::test]
    async fn send_trace_matches_serialized_traces() {
        let frame = |gas_used| {
            DebugTrace::RawDefault(RawDefaultFrame {
                failed: false,
                gas: 21_000,
                execution_gas_used: gas_used,
                state_gas_used: gas_used,
                gas_refund: gas_used,
                return_value: bytes!("c0ffee"),
                struct_logs: RawValue::from_string(r#"[{"pc":0,"op":"STOP"}]"#.to_owned()).unwrap(),
            })
        };
        // Struct logs with and without the EIP-8037 gas fields and a transaction hash, and a trace
        // of another tracer.
        let traces = vec![
            TraceResult::Success { result: frame(None), tx_hash: Some(B256::repeat_byte(1)) },
            TraceResult::Success { result: frame(Some(7)), tx_hash: None },
            TraceResult::Success {
                result: DebugTrace::Geth(GethTrace::NoopTracer(Default::default())),
                tx_hash: Some(B256::repeat_byte(2)),
            },
        ];
        let expected = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{}}}"#,
            serde_json::to_string(&traces).unwrap()
        );

        let mut module = RpcModule::new(());
        module
            .register_streaming_method("trace", move |_, _| {
                let traces = traces.clone();
                async move {
                    Ok(ResponseStream::new(move |sink| async move {
                        for (index, trace) in traces.into_iter().enumerate() {
                            let prefix: &[u8] = if index == 0 { b"[" } else { b"," };
                            send_trace(&sink, prefix, trace)
                                .map_err(|_| ErrorCode::InternalError)?;
                        }
                        sink.send(bytes::Bytes::from_static(b"]"))
                            .map_err(|_| ErrorCode::InternalError)
                    }))
                }
            })
            .unwrap();
        let (response, _) = module
            .raw_json_request(r#"{"jsonrpc":"2.0","id":1,"method":"trace"}"#, 1)
            .await
            .unwrap();
        assert_eq!(response, expected);
    }

    /// Each intermediate root equals a full root over the cumulative changes. This holds for the
    /// latest state and for a historical parent, also with the state trie behind the database tip.
    #[reth_concurrency::test]
    fn intermediate_state_roots_match_cumulative_roots() {
        let [a, b, c, d, e, f, g, h, i] =
            [1, 2, 103, 4, 105, 6, 150, 50, 60].map(Address::with_last_byte);
        let slot = |n: u64| B256::from(U256::from(n));
        let slots = |slots: &[(u64, u64)]| {
            slots.iter().map(|(key, value)| (slot(*key), slot(*value))).collect::<Vec<_>>()
        };
        let fill = |keys: std::ops::RangeInclusive<u64>, value: u64| {
            keys.map(move |key| (slot(key), slot(value)))
        };
        let balance = |value: u64| AccountOverride::default().with_balance(U256::from(value));
        let storage = AccountOverride::default;

        // The account trie and the storage trie of `a` are large enough to store branch nodes.
        // `d` has one slot.
        let mut db = InMemoryDB::default();
        let mut genesis = Genesis::default();
        for byte in 1..=100 {
            let (address, balance) = (Address::with_last_byte(byte), U256::from(byte));
            let slots = if address == a { 64 } else { u64::from(address == d) };
            db.insert_account_info(&address, AccountInfo { balance, ..Default::default() });
            for (key, value) in fill(1..=slots, 1) {
                db.insert_account_storage(&address, &key.into(), &value.into());
            }
            let account = GenesisAccount::default().with_balance(balance);
            genesis.alloc.insert(address, account.with_storage(Some(fill(1..=slots, 1).collect())));
        }
        let chain_spec = Arc::new(ChainSpecBuilder::mainnet().genesis(genesis).build());
        let factory = create_test_provider_factory_with_chain_spec(chain_spec.clone());
        init_genesis(&factory).unwrap();
        let apply = |db: &mut InMemoryDB, overrides: Vec<(Address, AccountOverride)>| {
            let mut state = BundleState::default();
            let overrides = StateOverride::from_iter(overrides);
            apply_state_overrides_with_state(overrides, db, Some(&mut state)).unwrap();
            state
        };

        // Block 1 is the parent of the transactions. It changes enough accounts to rewrite stored
        // branch nodes. Blocks 2 to 5 make its state historical. They change accounts and slots
        // that the transactions change, and `f`, `h`, `i` and most slots of `a`, whose trie paths
        // the transactions do not revisit.
        let history = [
            (20..=50).map(|byte| (Address::with_last_byte(byte), balance(200))).collect(),
            vec![
                (a, storage().with_state_diff(slots(&[(1, 99), (3, 0)]))),
                (b, balance(9)),
                (d, storage().with_state_diff(slots(&[(1, 0)]))),
                (e, balance(5).with_state_diff(slots(&[(1, 3)]))),
                (f, balance(60)),
            ],
            // Clears the large storage trie of `a`. The storage tries of `e` and `g`, which do not
            // exist at the parent, get branch nodes.
            vec![
                (a, storage().with_state_diff(fill(1..=64, 0))),
                (e, storage().with_state_diff(fill(2..=41, 1))),
                (g, balance(7).with_state_diff(fill(1..=40, 1))),
            ],
            // Destroys `a`. The next block creates it again with other storage.
            vec![(a, balance(0)), (h, balance(52))],
            vec![
                (a, balance(1).with_state_diff(slots(&[(1, 7), (200, 5)]))),
                (b, balance(10)),
                (i, balance(0)),
            ],
        ];
        // The transactions change a slot, create `e` and `g`, replace the storage of `d`, clear a
        // slot and destroy `e`.
        let mut parent = db.clone();
        apply(&mut parent, history[0].clone());
        let pre_state = apply(&mut parent, vec![(c, balance(3))]);
        let transaction_states = [
            vec![
                (a, storage().with_state_diff(slots(&[(1, 11)]))),
                (e, balance(5).with_state_diff(slots(&[(1, 1)]))),
            ],
            vec![(d, balance(6).with_state(slots(&[(3, 7)]))), (b, balance(7))],
            vec![
                (a, storage().with_state_diff(slots(&[(2, 0)]))),
                (e, balance(0)),
                (d, storage().with_state_diff(slots(&[(3, 8)]))),
            ],
            vec![(b, balance(8)), (g, balance(9).with_state_diff(slots(&[(1, 4)])))],
        ]
        .map(|overrides| apply(&mut parent, overrides));
        let intermediate_roots = |provider: StateProviderBox| {
            let mut cumulative = pre_state.clone();
            let expected = transaction_states
                .iter()
                .map(|transaction_state| {
                    cumulative.extend(transaction_state.clone());
                    let hashed_state = provider.hashed_post_state(&cumulative).unwrap();
                    provider.state_root(hashed_state).unwrap()
                })
                .collect::<Vec<_>>();
            let mut simulated = SimulatedState::default();
            simulated.extend(&provider, &pre_state).unwrap();
            let roots = simulated.intermediate_roots(&provider, &transaction_states).unwrap();
            assert_eq!(roots, expected);
            roots
        };

        let mut blocks = Vec::new();
        let mut parent_hash = chain_spec.genesis_hash();
        let mut latest_roots = Vec::new();
        let mut storage_tries_with_nodes = Vec::new();
        for (number, overrides) in (1..).zip(history) {
            let block_state = apply(&mut db, overrides);
            let latest = factory.latest().unwrap();
            let hashed_state = latest.hashed_post_state(&block_state).unwrap();
            let (_, trie_updates) = latest.state_root_with_updates(hashed_state.clone()).unwrap();
            assert!(!trie_updates.account_nodes.is_empty());
            storage_tries_with_nodes.extend(trie_updates.storage_tries.iter().filter_map(
                |(address, trie)| (!trie.storage_nodes.is_empty()).then_some(*address),
            ));
            let block = SealedBlock::seal_slow(Block {
                header: Header { parent_hash, number, ..Default::default() },
                ..Default::default()
            });
            parent_hash = block.hash();
            let block = ExecutedBlock::new(
                Arc::new(RecoveredBlock::new_sealed(block, Vec::new())),
                Arc::new(BlockExecutionOutput { state: block_state, ..Default::default() }),
                SortedTrieData::new(
                    Arc::new(hashed_state.into_sorted()),
                    Arc::new(trie_updates.into_sorted()),
                ),
            );
            blocks.push(block.clone());
            let provider_rw = factory.provider_rw().unwrap();
            let input = SaveBlocksInput::new(vec![block], number - 1, number - 1, number, number);
            provider_rw.save_blocks(&input).unwrap();
            provider_rw.commit().unwrap();

            if number == 1 {
                latest_roots = intermediate_roots(factory.latest().unwrap());
            }
            let provider = BlockchainProvider::new(factory.clone()).unwrap();
            let roots = intermediate_roots(provider.history_by_block_number(1).unwrap());
            assert_eq!(roots, latest_roots, "database tip {number}");
        }
        // The reverts hold nodes of the storage tries of `a`, `e` and `g`.
        for address in [a, e, g] {
            assert!(storage_tries_with_nodes.contains(&keccak256(address)));
        }

        // The same history with the state trie behind the database tip, completed by the in-memory
        // blocks. With the state trie at genesis, the parent is an in-memory block, and in the
        // first case it is also the database tip.
        for (tip, state_trie_tip) in [(1, 0), (5, 0), (5, 1), (5, 3)] {
            let (factory, in_memory_state_writer) =
                create_test_provider_factory_with_in_memory_state_writer(chain_spec.clone());
            init_genesis(&factory).unwrap();
            let provider_rw = factory.provider_rw().unwrap();
            let saved = blocks[..tip].to_vec();
            let input = SaveBlocksInput::new(saved, 0, 0, tip as u64, state_trie_tip as u64);
            provider_rw.save_blocks(&input).unwrap();
            provider_rw.commit().unwrap();
            let headers = factory.chain_info_headers().unwrap();
            let mut writer = CanonicalInMemoryStateWriter::new(headers, in_memory_state_writer);
            let provider = BlockchainProvider::with_canonical_in_memory_state(
                factory,
                writer.canonical_in_memory_state().clone(),
            );
            let in_memory = blocks[state_trie_tip..tip].to_vec();
            writer.update_chain(NewCanonicalChain::Commit { new: in_memory });

            let roots = intermediate_roots(provider.history_by_block_number(1).unwrap());
            assert_eq!(roots, latest_roots, "tip {tip}, state trie tip {state_trie_tip}");
        }
    }

    /// `debug_executionWitness` moves its tracing permit into the blocking task that executes the
    /// block, so dropping the request does not free the permit while that task still runs.
    #[reth_concurrency::test]
    async fn execution_witness_permit_stays_with_blocking_task() {
        let provider = MockEthProvider::default();
        let key = generate_key(&mut generators::rng());
        let transaction = sign_tx_with_key_pair(
            key,
            Transaction::Legacy(TxLegacy {
                gas_limit: 21_000,
                to: TxKind::Call(Address::with_last_byte(0x42)),
                ..Default::default()
            }),
        );
        let header = Header { number: 1, gas_limit: 30_000_000, ..Default::default() };
        let block_hash = header.hash_slow();
        let block = Block {
            header,
            body: BlockBody { transactions: vec![transaction], ..Default::default() },
        };
        provider.add_block(block_hash, block);
        let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .build();
        let guard = BlockingTaskGuard::new(1);
        let debug_api =
            DebugApi::new(eth_api, guard.clone(), &Runtime::test(), futures::stream::empty());

        // The blocking task resolves the parent state itself, so the paused lookup shows that it
        // started and stalls it there.
        let (started, resume) = provider.pause_next_state_lookup();
        let mut request =
            Box::pin(DebugApiServer::debug_execution_witness(&debug_api, block_hash.into(), None));
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            reth_concurrency::_async::select! {
                _ = &mut request => panic!("request finished before its blocking task paused"),
                _ = started => {}
            }
        })
        .await
        .unwrap();
        drop(request);
        assert!(futures::FutureExt::now_or_never(guard.clone().acquire_owned()).is_none());

        resume.send(()).unwrap();
        // Completes once the execution has exited and released its permit.
        let permit =
            reth_concurrency::_async::time::timeout(Duration::from_secs(5), guard.acquire_owned())
                .await
                .unwrap();
        drop(permit.unwrap());
    }

    /// `debug_stateRootWithUpdates` computes the root under a tracing permit.
    #[reth_concurrency::test]
    async fn state_root_with_updates_waits_for_a_tracing_permit() {
        let provider = MockEthProvider::default();
        let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .build();
        let guard = BlockingTaskGuard::new(1);
        let debug_api =
            DebugApi::new(eth_api, guard.clone(), &Runtime::test(), futures::stream::empty());

        let held = guard.acquire_owned().await.unwrap();
        let mut request = Box::pin(DebugApiServer::debug_state_root_with_updates(
            &debug_api,
            HashedPostState::default(),
            None,
        ));
        assert!(reth_concurrency::_async::time::timeout(Duration::from_secs(1), &mut request)
            .await
            .is_err());

        drop(held);
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), request)
            .await
            .unwrap()
            .unwrap();
    }

    #[reth_concurrency::test]
    async fn raw_block_reads_wait_for_blocking_io_permits() {
        let api = header_test_debug_api(1_000_000, Vec::new());
        let mut block = header_test_block(|_| {});
        let tx = Transaction::Legacy(TxLegacy::default());
        let tx = TransactionSigned::new_unhashed(tx, Signature::test_signature());
        block.body.transactions.push(tx.clone());
        let receipt = reth_ethereum_primitives::Receipt::default();
        let id = BlockId::number(block.header.number);
        api.provider().add_receipts(block.header.number, vec![receipt.clone()]);
        api.provider().add_block(block.header.hash_slow(), block.clone());

        let guard = api.eth_api().blocking_io_request_semaphore();
        let permits = guard.available_permits();
        let held = guard.try_acquire_many(permits.try_into().unwrap()).unwrap();
        let mut reads = std::pin::pin!(async {
            futures::join!(api.raw_block(id), api.raw_transactions(id), api.raw_receipts(id))
        });
        assert!(futures::poll!(&mut reads).is_pending());
        drop(held);
        // Each waiting request is assigned a permit before it is polled again.
        assert_eq!(guard.available_permits(), permits - 3);

        let (raw, transactions, receipts) =
            reth_concurrency::_async::time::timeout(Duration::from_secs(5), reads).await.unwrap();
        assert_eq!(raw.unwrap(), alloy_rlp::encode(block));
        assert_eq!(transactions.unwrap(), [tx.encoded_2718()]);
        assert_eq!(receipts.unwrap(), [ReceiptWithBloom::from(receipt).encoded_2718()]);
        assert_eq!(guard.available_permits(), permits);

        guard.close();
        assert_eq!(api.raw_block(id).await.unwrap_err(), EthApiError::InternalEthError.into());
    }

    type DatabaseDebugApi = DebugApi<
        EthApi<
            RpcNodeCoreAdapter<
                BlockchainProvider<MockNodeTypesWithDB>,
                TestPool,
                NoopNetwork,
                EthEvmConfig,
            >,
            EthRpcConverter<ChainSpec>,
        >,
    >;

    /// Builds a debug API over a database provider.
    fn database_debug_api(factory: ProviderFactory<MockNodeTypesWithDB>) -> DatabaseDebugApi {
        let provider = BlockchainProvider::new(factory).unwrap();
        let eth_api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .build();
        DebugApi::new(
            eth_api,
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        )
    }

    #[reth_concurrency::test]
    async fn raw_receipts_reports_pruned_receipts() {
        let chain_spec = Arc::new(ChainSpecBuilder::mainnet().genesis(Genesis::default()).build());
        let mut rng = generators::rng();
        // Receipts pruning keeps v1 receipts in the database.
        let factory =
            create_test_provider_factory_with_chain_spec(chain_spec).with_prune_modes(PruneModes {
                receipts: Some(PruneMode::Before(3)),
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
                block
                    .body()
                    .transactions
                    .iter()
                    .map(|tx| random_receipt(&mut rng, tx, Some(2), None))
                    .collect()
            })
            .collect();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .append_blocks_with_state(
                blocks,
                &ExecutionOutcome { first_block: 1, receipts, ..Default::default() },
                Default::default(),
            )
            .unwrap();
        // The pruner stopped inside block 2: it removed transactions 0 to 3 and saved block 1.
        for tx_number in 0..4 {
            provider_rw.tx_ref().delete::<tables::Receipts>(tx_number, None).unwrap();
        }
        provider_rw
            .save_prune_checkpoint(
                PruneSegment::Receipts,
                PruneCheckpoint {
                    block_number: Some(1),
                    tx_number: Some(3),
                    prune_mode: PruneMode::Before(3),
                },
            )
            .unwrap();
        provider_rw.update_pipeline_stages(3, false).unwrap();
        provider_rw.commit().unwrap();

        let api = database_debug_api(factory);
        for number in [1, 2] {
            let err = api.raw_receipts(BlockId::number(number)).await.unwrap_err();
            assert_eq!(err.code(), EthRpcErrorCode::PrunedHistory.code());
            assert_eq!(
                err.message(),
                format!("pruned history unavailable: requested {number}, earliest available 3")
            );
        }
        assert_eq!(api.raw_receipts(BlockId::number(3)).await.unwrap().len(), 3);
        let err = api.raw_receipts(BlockId::number(4)).await.unwrap_err();
        assert_eq!(err.code(), EthRpcErrorCode::ResourceNotFound.code());
    }

    #[reth_concurrency::test]
    async fn raw_block_reports_expired_history() {
        let factory = create_test_provider_factory();
        let mut rng = generators::rng();
        let provider_rw = factory.provider_rw().unwrap();
        let mut parent = None;
        for number in 0..4 {
            let block = random_block(
                &mut rng,
                number,
                BlockParams { parent, tx_count: Some(1), ..Default::default() },
            );
            parent = Some(block.hash());
            provider_rw.insert_block(&block.try_recover().unwrap()).unwrap();
        }
        provider_rw.update_pipeline_stages(3, false).unwrap();
        provider_rw.commit().unwrap();

        // The history below block 2 has expired.
        let static_provider = factory.static_file_provider();
        {
            let mut writer =
                static_provider.latest_writer(StaticFileSegment::Transactions).unwrap();
            let header = writer.user_header().clone();
            *writer.user_header_mut() = SegmentHeader::new(
                header.expected_block_range(),
                Some(SegmentRangeInclusive::new(2, 3)),
                header.tx_range(),
                StaticFileSegment::Transactions,
            );
            writer.inner().set_dirty();
            writer.commit().unwrap();
        }
        static_provider.initialize_index().unwrap();

        let api = database_debug_api(factory);
        let id = BlockId::number(1);
        for err in
            [api.raw_block(id).await.unwrap_err(), api.raw_transactions(id).await.unwrap_err()]
        {
            assert_eq!(err.code(), EthRpcErrorCode::PrunedHistory.code());
            assert_eq!(
                err.message(),
                "pruned history unavailable: requested 1, earliest available 2"
            );
        }
        assert!(api.raw_block(BlockId::number(2)).await.is_ok());
    }

    #[reth_concurrency::test]
    async fn raw_getters_report_blocks_below_genesis_as_unknown() {
        let factory = create_test_provider_factory_with_genesis_block_number(10);
        init_genesis_with_settings(&factory, StorageSettings::v2()).unwrap();
        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .save_prune_checkpoint(
                PruneSegment::Receipts,
                PruneCheckpoint {
                    block_number: Some(10),
                    tx_number: None,
                    prune_mode: PruneMode::Before(11),
                },
            )
            .unwrap();
        provider_rw.commit().unwrap();
        // A restarted node takes the first body from the static files, here the genesis block.
        let static_provider = factory.static_file_provider();
        static_provider.initialize_index().unwrap();
        assert_eq!(static_provider.earliest_history_height(), 10);

        let api = database_debug_api(factory);
        let id = BlockId::number(5);
        for err in [api.raw_block(id).await.unwrap_err(), api.raw_receipts(id).await.unwrap_err()] {
            assert_eq!(err.code(), EthRpcErrorCode::ResourceNotFound.code());
            assert_eq!(err.message(), "block not found: 0x5");
        }
        assert_eq!(api.raw_transactions(id).await.unwrap(), Vec::<Bytes>::new());
        assert!(api.raw_block(BlockId::number(10)).await.is_ok());
    }

    #[reth_concurrency::test]
    async fn cached_bal_is_not_used_before_cancun() {
        let provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().shanghai_activated().build());
        // Destroys itself, or returns slot 5 if it is called with data.
        let contract = bytes!("36600657" "33ff" "5b60055460005260206000f3");
        // Deploys the contract.
        let init_code = [&bytes!("71")[..], &contract, &bytes!("6000526012600ef3")].concat();
        // Creates the contract with `CREATE2`.
        let factory_code =
            [&bytes!("7a")[..], &init_code, &bytes!("6000526000601b60056000f500")].concat();
        let factory = Address::with_last_byte(0x42);
        let target = factory.create2_from_code(B256::ZERO, &init_code);
        provider.extend_accounts([
            (factory, ExtendedAccount::new(1, U256::ZERO).with_bytecode(factory_code.into())),
            (
                target,
                ExtendedAccount::new(1, U256::ZERO)
                    .with_bytecode(contract)
                    .extend_storage([(B256::with_last_byte(5), U256::from(5))]),
            ),
        ]);
        let key = generate_key(&mut generators::rng());
        let calls = [(target, Bytes::new()), (factory, Bytes::new()), (target, bytes!("01"))];
        let transactions = (0..)
            .zip(calls)
            .map(|(nonce, (to, input))| {
                sign_tx_with_key_pair(
                    key,
                    Transaction::Legacy(TxLegacy {
                        nonce,
                        gas_limit: 200_000,
                        to: to.into(),
                        input,
                        ..Default::default()
                    }),
                )
            })
            .collect::<Vec<_>>();
        let tx_hash = *transactions[2].tx_hash();
        let header = Header {
            number: 1,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(0),
            ..Default::default()
        };
        let block_hash = header.hash_slow();
        provider.add_block(
            block_hash,
            Block { header, body: BlockBody { transactions, ..Default::default() } },
        );
        let api = EthApi::<_, EthRpcConverter<ChainSpec>>::builder(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .modify_eth_state_cache_config(|config| config.cache_computed_bals = true)
        .build();
        api.get_block_access_list(block_hash.into()).await.unwrap().unwrap();
        assert!(api.cache().get_bal(block_hash).await.unwrap().is_some());

        let debug = DebugApi::new(
            api,
            BlockingTaskGuard::new(1),
            &Runtime::test(),
            futures::stream::empty(),
        );
        let trace = debug
            .debug_trace_transaction(tx_hash, GethDebugTracingOptions::default())
            .await
            .unwrap();
        // The same call on the state before the third transaction.
        let call = TransactionRequest::default().to(target).input(bytes!("01").into());
        let opts = GethDebugTracingCallOptions::default().with_tx_index(2);
        let call_trace = debug.debug_trace_call(call, Some(block_hash.into()), opts).await.unwrap();

        // The first two transactions destroy the contract and create it again, so slot 5 is zero.
        for trace in [trace, call_trace] {
            let DebugTrace::RawDefault(frame) = trace else { panic!("expected raw struct logs") };
            assert_eq!(frame.return_value, Bytes::from(B256::ZERO));
            assert!(!frame.failed);
        }
    }
}
