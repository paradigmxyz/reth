//! Loads a pending block from database. Helper trait for `eth_` call and trace RPC methods.

use super::{Call, LoadBlock, LoadState, LoadTransaction};
use crate::{FromEthApiError, FromEvmError};
use alloy_consensus::{transaction::TxHashRef, BlockHeader, TxReceipt};
use alloy_eip7928::{bal::DecodedBal, BlockAccessIndex};
use alloy_primitives::B256;
use alloy_rpc_types_eth::{BlockId, TransactionInfo};
use evm2::evm::Bal as EvmBal;
use evm2_inspectors::tracing::{
    TraceLimitBehavior, TraceLimits, TracingInspector, TracingInspectorConfig,
};
use futures::Future;
use reth_errors::RethError;
use reth_evm::{
    execute::{BlockExecutor, BlockTransactionResult},
    ConfigureEvm, Database, Evm, EvmEnvFor, EvmTypesFor, TxEnvFor, TxResultWithStateFor,
};
use reth_primitives_traits::{BlockBody, BlockTy, RecoveredBlock};
use reth_rpc_eth_types::{cache::db::attach_bal_before_tx, EthApiError, StateCacheDb};
use reth_storage_api::ProviderBlock;
use reth_tasks::cancel::is_cancelled;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

/// Context passed to per-transaction trace callbacks.
pub struct TracingCtx<'a, Insp, EvmTypes: evm2::EvmTypes> {
    /// Execution result and detached state changes for the transaction.
    pub result: &'a evm2::TxResultWithState<EvmTypes>,
    /// Database pointing to the transaction pre-state.
    pub db: &'a mut dyn evm2::evm::DynDatabase,
    /// Inspector used while executing the transaction.
    pub inspector: Insp,
}

impl<Insp, EvmTypes: evm2::EvmTypes> core::fmt::Debug for TracingCtx<'_, Insp, EvmTypes> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TracingCtx").finish_non_exhaustive()
    }
}

impl<Insp, EvmTypes: evm2::EvmTypes> TracingCtx<'_, Insp, EvmTypes> {
    /// Consumes this context and returns the inspector.
    pub fn take_inspector(self) -> Insp {
        self.inspector
    }
}

/// Executes CPU heavy trace tasks.
pub trait Trace: LoadState<Error: FromEvmError<Self::Evm>> + Call {
    /// Executes a transaction with the provided inspector without committing state changes.
    fn inspect<DB, I>(
        &self,
        db: DB,
        evm_env: EvmEnvFor<Self::Evm>,
        tx_env: &TxEnvFor<Self::Evm>,
        inspector: I,
    ) -> Result<(I, TxResultWithStateFor<Self::Evm>), Self::Error>
    where
        DB: Database,
        I: evm2::Inspector<EvmTypesFor<Self::Evm>> + 'static,
    {
        let mut evm = self.evm_config().evm_with_env(db, evm_env);
        evm.transact_with_inspector(tx_env, inspector).map_err(Self::Error::from_evm_err)
    }

    /// Executes the transaction on top of the given [`BlockId`] with a tracer configured by the
    /// config and provides the used database to the callback.
    fn spawn_trace_at_with_state<F, R>(
        &self,
        evm_env: EvmEnvFor<Self::Evm>,
        tx_env: TxEnvFor<Self::Evm>,
        config: TracingInspectorConfig,
        at: BlockId,
        f: F,
    ) -> impl Future<Output = Result<R, Self::Error>> + Send
    where
        F: FnOnce(
                TracingInspector,
                TxResultWithStateFor<Self::Evm>,
                StateCacheDb,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        R: Send + 'static,
    {
        self.spawn_with_state_at_block(at, move |this, mut db| {
            let inspector = this.tracing_inspector(config);
            let (inspector, result) = this.inspect(&mut db, evm_env, &tx_env, inspector)?;
            f(inspector, result, db)
        })
    }

    /// Retrieves the transaction if it exists and returns its trace.
    ///
    /// Before the transaction is traced, the state is positioned right before the transaction,
    /// either by attaching the block's cached BAL or by executing all previous transactions in
    /// the block.
    /// The callback `f` is invoked with the [`TxResultWithStateFor`] after the transaction was
    /// executed and the database that points to the beginning of the transaction. The database may
    /// have the block's BAL attached and must only be used for reads, because an attached BAL takes
    /// read precedence over state committed on top, see [`attach_bal_before_tx`].
    ///
    /// Note: Implementers should use a threadpool where blocking is allowed, such as
    /// [`BlockingTaskPool`](reth_tasks::pool::BlockingTaskPool).
    fn spawn_trace_transaction_in_block<F, R>(
        &self,
        hash: B256,
        config: TracingInspectorConfig,
        f: F,
    ) -> impl Future<Output = Result<Option<R>, Self::Error>> + Send
    where
        Self: LoadTransaction,
        F: FnOnce(
                TransactionInfo,
                TracingInspector,
                TxResultWithStateFor<Self::Evm>,
                StateCacheDb,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        R: Send + 'static,
    {
        self.spawn_trace_transaction_in_block_with_inspector(
            hash,
            self.tracing_inspector(config),
            f,
        )
    }

    /// Retrieves the transaction if it exists and returns its trace.
    ///
    /// Before the transaction is traced, the state is positioned right before the transaction,
    /// either by attaching the block's cached BAL or by executing all previous transactions in
    /// the block.
    /// The callback `f` is invoked with the [`TxResultWithStateFor`] after the transaction was
    /// executed and the database that points to the beginning of the transaction. The database may
    /// have the block's BAL attached and must only be used for reads, because an attached BAL takes
    /// read precedence over state committed on top, see [`attach_bal_before_tx`].
    ///
    /// Note: Implementers should use a threadpool where blocking is allowed, such as
    /// [`BlockingTaskPool`](reth_tasks::pool::BlockingTaskPool).
    fn spawn_trace_transaction_in_block_with_inspector<Insp, F, R>(
        &self,
        hash: B256,
        inspector: Insp,
        f: F,
    ) -> impl Future<Output = Result<Option<R>, Self::Error>> + Send
    where
        Self: LoadTransaction,
        F: FnOnce(
                TransactionInfo,
                Insp,
                TxResultWithStateFor<Self::Evm>,
                StateCacheDb,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        Insp: evm2::Inspector<EvmTypesFor<Self::Evm>> + Send + 'static,
        R: Send + 'static,
    {
        async move {
            let Some((transaction, block, bal)) =
                self.transaction_and_block_and_maybe_bal(hash).await?
            else {
                return Ok(None);
            };
            let (_, tx_info) = transaction.split();

            // we need to get the state of the parent block because we're essentially replaying the
            // block the transaction is included in
            self.spawn_with_state_at_block(block.parent_hash(), move |this, mut db| {
                let (inspector, result, _) = this.inspect_transaction_in_block(
                    &block,
                    &mut db,
                    inspector,
                    // index should always be available because `transaction_and_block` only
                    // returns transactions included in a block
                    tx_info.index.expect("transaction_and_block only returns block transactions")
                        as usize,
                    bal.as_deref(),
                )?;
                f(tx_info, inspector, result, db)
            })
            .await
            .map(Some)
        }
    }

    /// Positions the state of `db` right before the transaction at the target index.
    ///
    /// If the block's cached BAL is given, it is attached to the database at the target index and
    /// no transactions are executed, see [`attach_bal_before_tx`]. Otherwise all transactions
    /// before the target transaction are executed through the block executor, see
    /// [`Call::block_executor`], and their changes are written to the _runtime_ db
    /// ([`StateCacheDb`]).
    ///
    /// If the target index is greater than or equal to the block's transaction count, all
    /// transactions are replayed.
    fn replay_block_until(
        &self,
        db: &mut StateCacheDb,
        block: &RecoveredBlock<BlockTy<Self::Primitives>>,
        target_tx_index: usize,
        bal: Option<&DecodedBal<Arc<EvmBal>>>,
    ) -> Result<(), Self::Error> {
        if let Some(bal) = bal {
            attach_bal_before_tx(db, bal, target_tx_index);
            return Ok(())
        }

        self.apply_pre_execution_changes(block, db)?;

        let evm_env = self.evm_env_for_header(block.sealed_block().sealed_header())?;
        let mut executor = self.block_executor(block, db, evm_env)?;
        self.replay_transactions_until_with_executor(
            &mut executor,
            block.transactions_recovered(),
            target_tx_index,
        )?;
        let cache = executor.evm_mut().take_state_cache();
        drop(executor);
        db.cache.merge(cache);
        Ok(())
    }

    /// Executes the block's transaction at the target index with the configured inspector on the
    /// state right before the transaction.
    ///
    /// The transaction is executed through the block executor, see [`Call::block_executor`]. If
    /// the block's cached BAL is given, the state is positioned by attaching the BAL at the target
    /// index, see [`attach_bal_before_tx`], and the executor is told the transaction's position
    /// with [`BlockExecutor::set_block_access_index`]. Otherwise all transactions before the
    /// target transaction are replayed through the executor without inspection first.
    ///
    /// Returns [`EthApiError::InvalidParams`] if the block has no transaction at that index.
    #[expect(clippy::type_complexity)]
    fn inspect_transaction_in_block<I>(
        &self,
        block: &RecoveredBlock<BlockTy<Self::Primitives>>,
        db: &mut StateCacheDb,
        inspector: I,
        target_tx_index: usize,
        bal: Option<&DecodedBal<Arc<EvmBal>>>,
    ) -> Result<(I, TxResultWithStateFor<Self::Evm>, EvmEnvFor<Self::Evm>), Self::Error>
    where
        I: evm2::Inspector<EvmTypesFor<Self::Evm>> + 'static,
    {
        inspect_transaction_in_block_with_hook(
            self,
            block,
            db,
            inspector,
            target_tx_index,
            bal,
            |_, _| {},
        )
    }

    /// Configures the inspector before calling [`Self::inspect_transaction_in_block`].
    ///
    /// The default invokes `before_inspect` with zero replayed logs and preserves existing
    /// overrides of `inspect_transaction_in_block`. Implementors that support block-global log
    /// indices should override this method and invoke the hook after replay, with the committed
    /// prefix log count. Existing implementations can keep their previous log-index behavior.
    /// The default executor implementation is
    /// [`crate::helpers::trace::inspect_transaction_in_block_with_hook`].
    #[expect(clippy::type_complexity)]
    fn inspect_transaction_in_block_with_hook<I>(
        &self,
        block: &RecoveredBlock<BlockTy<Self::Primitives>>,
        db: &mut StateCacheDb,
        mut inspector: I,
        target_tx_index: usize,
        bal: Option<&DecodedBal<Arc<EvmBal>>>,
        before_inspect: impl FnOnce(&mut I, usize),
    ) -> Result<(I, TxResultWithStateFor<Self::Evm>, EvmEnvFor<Self::Evm>), Self::Error>
    where
        I: evm2::Inspector<EvmTypesFor<Self::Evm>> + 'static,
    {
        before_inspect(&mut inspector, 0);
        self.inspect_transaction_in_block(block, db, inspector, target_tx_index, bal)
    }

    /// Executes all transactions of a block up to a given index.
    ///
    /// If a `highest_index` is given, this will only execute the first `highest_index`
    /// transactions, in other words, it will stop executing transactions after the
    /// `highest_index`th transaction. If `highest_index` is `None`, all transactions
    /// are executed.
    fn trace_block_until<F, R>(
        &self,
        block_id: BlockId,
        block: Option<Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>>,
        highest_index: Option<u64>,
        config: TracingInspectorConfig,
        f: F,
    ) -> impl Future<Output = Result<Option<Vec<R>>, Self::Error>> + Send
    where
        Self: LoadBlock,
        F: Fn(
                TransactionInfo,
                TracingCtx<'_, TracingInspector, EvmTypesFor<Self::Evm>>,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        R: Send + 'static,
    {
        // The transactions of the block share one trace byte budget, since they share one response.
        let budget = Arc::new(RequestTraceBudget::new(self.trace_limits()));
        self.trace_block_until_with_inspector(
            block_id,
            block,
            highest_index,
            {
                let budget = Arc::clone(&budget);
                move || TracingInspector::new(config).with_limits(budget.limits())
            },
            move |tx_info, ctx| {
                budget.charge(ctx.inspector.recorded_bytes());
                f(tx_info, ctx)
            },
        )
    }

    /// Executes all transactions of a block.
    ///
    /// If a `highest_index` is given, this will only execute the first `highest_index`
    /// transactions, in other words, it will stop executing transactions after the
    /// `highest_index`th transaction.
    ///
    /// Note: This expect tx index to be 0-indexed, so the first transaction is at index 0.
    ///
    /// This accepts a `inspector_setup` closure that returns the inspector to be used for tracing
    /// the transactions.
    fn trace_block_until_with_inspector<Setup, Insp, F, R>(
        &self,
        block_id: BlockId,
        block: Option<Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>>,
        highest_index: Option<u64>,
        mut inspector_setup: Setup,
        f: F,
    ) -> impl Future<Output = Result<Option<Vec<R>>, Self::Error>> + Send
    where
        Self: LoadBlock,
        F: Fn(
                TransactionInfo,
                TracingCtx<'_, Insp, EvmTypesFor<Self::Evm>>,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        Setup: FnMut() -> Insp + Send + 'static,
        Insp: evm2::Inspector<EvmTypesFor<Self::Evm>> + 'static,
        R: Send + 'static,
    {
        async move {
            let block =
                if block.is_some() { block } else { self.recovered_block(block_id).await? };

            let Some(block) = block else { return Ok(None) };
            let evm_env = self.evm_env_for_header(block.sealed_block().sealed_header())?;

            if block.body().transactions().is_empty() {
                // nothing to trace
                return Ok(Some(Vec::new()))
            }

            // replay all transactions of the block
            // we need to get the state of the parent block because we're replaying this block
            // on top of its parent block's state
            self.spawn_with_state_at_block(block.parent_hash(), move |this, mut db| {
                let block_hash = block.hash();

                let block_number = block.number();
                let block_timestamp = block.timestamp();
                let base_fee = block.base_fee_per_gas();

                this.apply_pre_execution_changes(&block, &mut db)?;

                // prepare transactions, we do everything upfront to reduce time spent with open
                // state
                let max_transactions = highest_index.map_or_else(
                    || block.body().transaction_count(),
                    |highest| {
                        // we need + 1 because the index is 0-based
                        highest as usize + 1
                    },
                );
                let tx_count = max_transactions.min(block.body().transaction_count());

                let mut results = Vec::new();
                let mut executor = this.block_executor(&block, &mut db, evm_env)?;

                for (idx, tx) in block.transactions_recovered().take(max_transactions).enumerate() {
                    if is_cancelled() {
                        return Err(EthApiError::InternalEthError.into())
                    }
                    let tx_hash = *tx.tx_hash();
                    let (inspector, output) = executor
                        .inspect_transaction_without_commit(tx, inspector_setup())
                        .map_err(Self::Error::from_evm_err)?;
                    let tx_info = TransactionInfo {
                        hash: Some(tx_hash),
                        index: Some(idx as u64),
                        block_hash: Some(block_hash),
                        block_number: Some(block_number),
                        block_timestamp: Some(block_timestamp),
                        base_fee,
                    };
                    let item = f(
                        tx_info,
                        TracingCtx {
                            result: output.result(),
                            db: executor.evm_mut().state_db_mut(),
                            inspector,
                        },
                    )?;
                    // the executor is dropped after the last transaction, so its state needs no
                    // commit
                    if idx + 1 < tx_count {
                        executor.commit_transaction(output).map_err(Self::Error::from_evm_err)?;
                    }
                    results.push(item);
                }

                Ok(Some(results))
            })
            .await
        }
    }

    /// Executes all transactions of a block and returns a list of callback results invoked for each
    /// transaction in the block.
    ///
    /// This
    /// 1. fetches all transactions of the block
    /// 2. configures the EVM env
    /// 3. loops over all transactions and executes them
    /// 4. calls the callback with the transaction info, the execution result, the changed state
    ///    _after_ the transaction [`StateCacheDb`] and the database that points to the state right
    ///    _before_ the transaction.
    fn trace_block_with<F, R>(
        &self,
        block_id: BlockId,
        block: Option<Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>>,
        config: TracingInspectorConfig,
        f: F,
    ) -> impl Future<Output = Result<Option<Vec<R>>, Self::Error>> + Send
    where
        Self: LoadBlock,
        F: Fn(
                TransactionInfo,
                TracingCtx<'_, TracingInspector, EvmTypesFor<Self::Evm>>,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        R: Send + 'static,
    {
        self.trace_block_until(block_id, block, None, config, f)
    }

    /// Executes all transactions of a block and returns a list of callback results invoked for each
    /// transaction in the block.
    ///
    /// This
    /// 1. fetches all transactions of the block
    /// 2. configures the EVM env
    /// 3. loops over all transactions and executes them
    /// 4. calls the callback with the transaction info, the execution result, the changed state
    ///    _after_ the transaction `EvmState` and the database that points to the state right
    ///    _before_ the transaction, in other words the state the transaction was executed on:
    ///    `changed_state = tx(cached_state)`
    ///
    /// This accepts a `inspector_setup` closure that returns the inspector to be used for tracing
    /// a transaction. This is invoked for each transaction.
    fn trace_block_inspector<Setup, Insp, F, R>(
        &self,
        block_id: BlockId,
        block: Option<Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>>,
        insp_setup: Setup,
        f: F,
    ) -> impl Future<Output = Result<Option<Vec<R>>, Self::Error>> + Send
    where
        Self: LoadBlock,
        F: Fn(
                TransactionInfo,
                TracingCtx<'_, Insp, EvmTypesFor<Self::Evm>>,
            ) -> Result<R, Self::Error>
            + Send
            + 'static,
        Setup: FnMut() -> Insp + Send + 'static,
        Insp: evm2::Inspector<EvmTypesFor<Self::Evm>> + 'static,
        R: Send + 'static,
    {
        self.trace_block_until_with_inspector(block_id, block, None, insp_setup, f)
    }

    /// Returns the limits for the tracers of the trace and debug APIs.
    ///
    /// A traced transaction that records more than the configured
    /// [`max_trace_bytes`](reth_rpc_eth_types::EthApiSettings::max_trace_bytes) halts with an
    /// error.
    fn trace_limits(&self) -> TraceLimits {
        TraceLimits::default()
            .set_max_recorded_bytes(self.eth_api_settings().max_trace_bytes)
            .set_behavior(TraceLimitBehavior::Halt)
    }

    /// Returns a [`TracingInspector`] for the config, bounded by [`Self::trace_limits`].
    fn tracing_inspector(&self, config: TracingInspectorConfig) -> TracingInspector {
        TracingInspector::new(config).with_limits(self.trace_limits())
    }

    /// Applies chain-specific state transitions required before executing a block.
    ///
    /// Note: This should only be called when tracing an entire block vs individual transactions.
    /// When tracing transactions on top of an already committed block state, those transitions are
    /// already applied.
    fn apply_pre_execution_changes(
        &self,
        block: &RecoveredBlock<ProviderBlock<Self::Provider>>,
        db: &mut StateCacheDb,
    ) -> Result<reth_trie_common::bundle_state::BundleState, Self::Error> {
        let evm_env = self.evm_env_for_header(block.sealed_block().sealed_header())?;
        let ctx = self
            .evm_config()
            .context_for_block(block.sealed_block())
            .map_err(RethError::other)
            .map_err(Self::Error::from_eth_err)?;
        let changes = self
            .evm_config()
            .pre_block_state_changes(&mut *db, evm_env, ctx)
            .map_err(Self::Error::from_eth_err)?;
        db.commit_source(&reth_execution_types::BundleSource(&changes));
        Ok(changes)
    }
}

/// The trace bytes a request has left for the transactions it traces after each other.
///
/// The trace byte limit of [`Trace::trace_limits`] applies to each traced transaction, and a
/// tracer starts its count over for every transaction. Requests that trace several transactions
/// into one response take each one's limits from this budget and charge what it recorded, so that
/// together they record at most the limit.
#[derive(Debug)]
pub struct RequestTraceBudget {
    limits: TraceLimits,
    /// Bytes recorded by the transactions traced so far. They are traced one after the other, so
    /// relaxed ordering suffices.
    recorded: AtomicUsize,
}

impl RequestTraceBudget {
    /// Creates the budget of a request traced with `limits`.
    pub const fn new(limits: TraceLimits) -> Self {
        Self { limits, recorded: AtomicUsize::new(0) }
    }

    /// Returns the limits for the next transaction: the request's, with the byte limit lowered to
    /// the bytes left.
    pub fn limits(&self) -> TraceLimits {
        let recorded = self.recorded.load(Ordering::Relaxed);
        self.limits.set_max_recorded_bytes(
            self.limits.max_recorded_bytes.map(|max| max.saturating_sub(recorded)),
        )
    }

    /// Takes `recorded` bytes, what a transaction traced with [`Self::limits`] recorded.
    pub fn charge(&self, recorded: usize) {
        self.recorded.fetch_add(recorded, Ordering::Relaxed);
    }
}

/// Executes the default block-transaction inspection with a replay-aware inspector hook.
///
/// Positions `db` by replaying the prefix or using the cached BAL, then invokes `before_inspect`
/// with the inspector and the committed prefix log count (zero with a BAL), immediately before
/// the target runs. Implementors can use this to opt into the replay-aware hook without
/// duplicating the default executor logic. This does not call an override of
/// [`Trace::inspect_transaction_in_block`].
///
/// Returns [`EthApiError::InvalidParams`] for an out-of-bounds target index and propagates
/// state-provider and execution errors.
#[expect(clippy::type_complexity)]
pub fn inspect_transaction_in_block_with_hook<Eth, I>(
    eth: &Eth,
    block: &RecoveredBlock<BlockTy<Eth::Primitives>>,
    db: &mut StateCacheDb,
    mut inspector: I,
    target_tx_index: usize,
    bal: Option<&DecodedBal<Arc<EvmBal>>>,
    before_inspect: impl FnOnce(&mut I, usize),
) -> Result<(I, TxResultWithStateFor<Eth::Evm>, EvmEnvFor<Eth::Evm>), Eth::Error>
where
    Eth: Trace,
    I: evm2::Inspector<EvmTypesFor<Eth::Evm>> + 'static,
{
    let Some(target_tx) = block.transactions_recovered().nth(target_tx_index) else {
        return Err(EthApiError::InvalidParams(format!(
            "tx_index {target_tx_index} out of bounds for block with {} transactions",
            block.transaction_count()
        ))
        .into())
    };

    if let Some(bal) = bal {
        // The BAL also covers the block's pre-execution changes.
        attach_bal_before_tx(db, bal, target_tx_index);
    } else {
        eth.apply_pre_execution_changes(block, db)?;
    }

    let evm_env = eth.evm_env_for_header(block.sealed_block().sealed_header())?;
    let mut executor = eth.block_executor(block, db, evm_env.clone())?;

    if bal.is_some() {
        executor.set_block_access_index(BlockAccessIndex::from_tx_index(target_tx_index as u64));
    } else {
        eth.replay_transactions_until_with_executor(
            &mut executor,
            block.transactions_recovered(),
            target_tx_index,
        )?;
    }
    let replayed_logs = executor.receipts().iter().map(|receipt| receipt.logs().len()).sum();
    before_inspect(&mut inspector, replayed_logs);
    let (inspector, result) = executor
        .inspect_transaction_without_commit(target_tx, inspector)
        .map(|(inspector, output)| (inspector, output.into_result()))
        .map_err(Eth::Error::from_evm_err)?;
    let cache = executor.evm_mut().take_state_cache();
    drop(executor);
    db.cache.merge(cache);
    Ok((inspector, result, evm_env))
}
