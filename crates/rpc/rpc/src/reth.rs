use std::{future::Future, sync::Arc};

use alloy_consensus::BlockHeader;
use alloy_eips::BlockId;
use alloy_primitives::{map::AddressMap, U256, U64};
use futures::{Stream, StreamExt};
use jsonrpsee::{core::RpcResult, PendingSubscriptionSink, SubscriptionMessage, SubscriptionSink};
use reth_chain_state::{
    CanonStateNotification, CanonStateSubscriptions, ForkChoiceSubscriptions,
    PersistedBlockSubscriptions,
};
use reth_errors::{RethError, RethResult};
use reth_evm::{database::StateProviderDatabase, execute::Executor, ConfigureEvm};
use reth_execution_types::{Chain, ExecutionOutcome};
use reth_primitives_traits::{NodePrimitives, SealedHeader};
use reth_rpc_api::{RethApiServer, RethJitAction};
use reth_rpc_eth_types::{EthApiError, EthResult};
use reth_storage_api::{
    BlockHashReader, BlockIdReader, BlockReader, BlockReaderIdExt, ChangeSetReader, StateProvider,
    StateProviderFactory, TransactionVariant,
};
use reth_tasks::{pool::BlockingTaskGuard, CancelOnDrop, Runtime};
use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;

/// `reth` API implementation.
///
/// This type provides the functionality for handling `reth` prototype RPC requests.
pub struct RethApi<Provider, EvmConfig> {
    inner: Arc<RethApiInner<Provider, EvmConfig>>,
}

// === impl RethApi ===

impl<Provider, EvmConfig> RethApi<Provider, EvmConfig> {
    /// The provider that can interact with the chain.
    pub fn provider(&self) -> &Provider {
        &self.inner.provider
    }

    /// The evm config.
    pub fn evm_config(&self) -> &EvmConfig {
        &self.inner.evm_config
    }

    /// Create a new instance of the [`RethApi`]
    pub fn new(
        provider: Provider,
        evm_config: EvmConfig,
        blocking_task_guard: BlockingTaskGuard,
        task_spawner: Runtime,
    ) -> Self {
        let inner =
            Arc::new(RethApiInner { provider, evm_config, blocking_task_guard, task_spawner });
        Self { inner }
    }
}

impl<Provider, EvmConfig> RethApi<Provider, EvmConfig>
where
    Provider: BlockReaderIdExt + ChangeSetReader + StateProviderFactory + 'static,
    EvmConfig: Send + Sync + 'static,
{
    /// Executes the future on a new blocking task.
    async fn on_blocking_task<C, F, R>(&self, c: C) -> EthResult<R>
    where
        C: FnOnce(Self) -> F,
        F: Future<Output = EthResult<R>> + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let this = self.clone();
        let f = c(this);
        self.inner.task_spawner.spawn_blocking_task(async move {
            let res = f.await;
            let _ = tx.send(res);
        });
        rx.await.map_err(|_| EthApiError::InternalEthError)?
    }

    /// Returns post-block balances for accounts whose balance changed in the block.
    ///
    /// Missing accounts are treated as having zero balance.
    pub async fn balance_changes_in_block(&self, block_id: BlockId) -> EthResult<AddressMap<U256>> {
        self.on_blocking_task(async move |this| this.try_balance_changes_in_block(block_id)).await
    }

    fn try_balance_changes_in_block(&self, block_id: BlockId) -> EthResult<AddressMap<U256>> {
        let Some(header) = self.provider().sealed_header_by_id(block_id)? else {
            return Err(EthApiError::HeaderNotFound(block_id))
        };
        let block_number = header.number();
        let block_hash = header.hash();

        let state = self.provider().history_by_block_hash(block_hash)?;
        let accounts_before = self.provider().account_block_changeset(block_number)?;
        // `account_block_changeset` only reads by canonical block number, so verify the block
        // hash still identifies that canonical block.
        if self.provider().block_hash(block_number)? != Some(block_hash) {
            return Err(EthApiError::HeaderNotFound(block_hash.into()))
        }

        let hash_map = accounts_before.iter().try_fold(
            AddressMap::default(),
            |mut hash_map, account_before| -> RethResult<_> {
                let current_balance =
                    state.account_balance(&account_before.address)?.unwrap_or_default();
                let prev_balance =
                    account_before.info.as_ref().map(|info| info.balance).unwrap_or_default();
                if current_balance != prev_balance {
                    hash_map.insert(account_before.address, current_balance);
                }
                Ok(hash_map)
            },
        )?;
        Ok(hash_map)
    }
}

impl<N, Provider, EvmConfig> RethApi<Provider, EvmConfig>
where
    N: NodePrimitives,
    Provider: BlockReaderIdExt
        + ChangeSetReader
        + StateProviderFactory
        + BlockReader<Block = N::Block>
        + CanonStateSubscriptions<Primitives = N>
        + 'static,
    EvmConfig: ConfigureEvm<Primitives = N> + 'static,
{
    /// Re-executes one or more consecutive blocks and returns the execution outcome.
    pub async fn block_execution_outcome(
        &self,
        block_id: BlockId,
        count: Option<U64>,
    ) -> EthResult<Option<ExecutionOutcome<N::Receipt>>> {
        const MAX_BLOCK_COUNT: u64 = 128;

        let block_count = count.map(|c| c.to::<u64>()).unwrap_or(1);
        if block_count == 0 || block_count > MAX_BLOCK_COUNT {
            return Err(EthApiError::InvalidParams(format!(
                "block count must be between 1 and {MAX_BLOCK_COUNT}, got {block_count}"
            )))
        }

        let permit = self
            .inner
            .blocking_task_guard
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| EthApiError::InternalEthError)?;
        let guard = CancelOnDrop::default();
        let cancel = guard.clone();
        let outcome = self
            .on_blocking_task(async move |this| {
                let _permit = permit;
                this.try_block_execution_outcome(block_id, block_count, &cancel)
            })
            .await;
        drop(guard);
        outcome
    }

    fn try_block_execution_outcome(
        &self,
        block_id: BlockId,
        block_count: u64,
        cancel: &CancelOnDrop,
    ) -> EthResult<Option<ExecutionOutcome<N::Receipt>>> {
        let first_block = if let Some(start_hash) = self.provider().block_hash_for_id(block_id)? &&
            let Some(block) = self
                .provider()
                .sealed_block_with_senders(start_hash.into(), TransactionVariant::WithHash)?
        {
            block
        } else {
            return Ok(None)
        };

        let start_block = first_block.number();
        if start_block == 0 {
            return Ok(Some(ExecutionOutcome::default()))
        }

        let state_provider = self.provider().history_by_block_hash(first_block.parent_hash())?;
        let db = StateProviderDatabase::new((&state_provider).into_evm_state_provider());

        let mut blocks = Vec::with_capacity(block_count as usize);
        let mut expected_parent_hash = first_block.hash();
        blocks.push(first_block);

        for block_number in start_block.saturating_add(1)..start_block.saturating_add(block_count) {
            let Some(block) = self
                .provider()
                .sealed_block_with_senders(block_number.into(), TransactionVariant::WithHash)?
            else {
                break;
            };
            if block.parent_hash() != expected_parent_hash {
                return Err(EthApiError::Internal(RethError::msg(format!(
                    "block {block_number} parent hash mismatch: expected {expected_parent_hash}, got {}",
                    block.parent_hash()
                ))))
            }
            expected_parent_hash = block.hash();
            blocks.push(block);
        }

        // stop between blocks once the request is dropped
        let blocks = blocks.iter().take_while(|_| !cancel.is_cancelled());
        let outcome = self.evm_config().executor(db).execute_batch(blocks).map_err(
            |e: reth_evm::execute::BlockExecutionError| {
                EthApiError::Internal(reth_errors::RethError::Other(e.into()))
            },
        )?;
        if cancel.is_cancelled() {
            return Err(EthApiError::InternalEthError)
        }

        Ok(Some(outcome))
    }
}

impl<Provider, EvmConfig> RethApiServer for RethApi<Provider, EvmConfig>
where
    Provider: BlockReaderIdExt
        + ChangeSetReader
        + StateProviderFactory
        + BlockReader<
            Block = <<Provider as CanonStateSubscriptions>::Primitives as NodePrimitives>::Block,
        > + CanonStateSubscriptions
        + ForkChoiceSubscriptions<
            Header = <<Provider as CanonStateSubscriptions>::Primitives as NodePrimitives>::BlockHeader,
        >
        + PersistedBlockSubscriptions
        + 'static,
    EvmConfig: ConfigureEvm<Primitives = <Provider as CanonStateSubscriptions>::Primitives> + 'static,
{
    /// Handler for `reth_getBalanceChangesInBlock`
    async fn reth_get_balance_changes_in_block(
        &self,
        block_id: BlockId,
    ) -> RpcResult<AddressMap<U256>> {
        Ok(Self::balance_changes_in_block(self, block_id).await?)
    }

    /// Handler for `reth_getBlockExecutionOutcome`
    async fn reth_get_block_execution_outcome(
        &self,
        block_id: BlockId,
        count: Option<U64>,
    ) -> RpcResult<Option<Box<RawValue>>> {
        let outcome = Self::block_execution_outcome(self, block_id, count).await?;
        match outcome {
            Some(outcome) => {
                let raw = serde_json::value::to_raw_value(&outcome).map_err(|e| {
                    EthApiError::Internal(reth_errors::RethError::msg(e.to_string()))
                })?;
                Ok(Some(raw))
            }
            None => Ok(None),
        }
    }

    /// Handler for `reth_jit`
    async fn reth_jit(&self, action: RethJitAction) -> RpcResult<()> {
        let Some(jit_backend) = self.evm_config().jit_backend() else {
            return Ok(());
        };

        match action {
            RethJitAction::Enable => jit_backend
                .set_enabled(true)
                .map_err(|err| EthApiError::Internal(RethError::msg(err)))?,
            RethJitAction::Disable => jit_backend
                .set_enabled(false)
                .map_err(|err| EthApiError::Internal(RethError::msg(err)))?,
            RethJitAction::Pause => jit_backend.pause(),
            RethJitAction::Unpause => jit_backend.resume(),
            RethJitAction::Clear => jit_backend.clear(),
        }

        Ok(())
    }

    /// Handler for `reth_subscribeChainNotifications`
    async fn reth_subscribe_chain_notifications(
        &self,
        pending: PendingSubscriptionSink,
    ) -> jsonrpsee::core::SubscriptionResult {
        let sink = pending.accept().await?;
        let stream = self.provider().canonical_state_stream();
        self.inner.task_spawner.spawn_task(pipe_from_stream(sink, stream));

        Ok(())
    }

    /// Handler for `reth_subscribePersistedBlock`
    async fn reth_subscribe_persisted_block(
        &self,
        pending: PendingSubscriptionSink,
    ) -> jsonrpsee::core::SubscriptionResult {
        let sink = pending.accept().await?;
        let stream = self.provider().persisted_block_stream();
        self.inner.task_spawner.spawn_task(pipe_from_stream(sink, stream));

        Ok(())
    }

    /// Handler for `reth_subscribeFinalizedChainNotifications`
    async fn reth_subscribe_finalized_chain_notifications(
        &self,
        pending: PendingSubscriptionSink,
    ) -> jsonrpsee::core::SubscriptionResult {
        let sink = pending.accept().await?;
        let canon_stream = self.provider().canonical_state_stream();
        let finalized_stream = self.provider().finalized_block_stream();
        self.inner.task_spawner.spawn_task(finalized_chain_notifications(
            sink,
            canon_stream,
            finalized_stream,
        ));

        Ok(())
    }
}

/// Pipes all stream items to the subscription sink.
async fn pipe_from_stream<S, T>(sink: SubscriptionSink, mut stream: S)
where
    S: Stream<Item = T> + Unpin,
    T: Serialize,
{
    loop {
        reth_concurrency::_async::select! {
            _ = sink.closed() => {
                break
            }
            maybe_item = stream.next() => {
                let Some(item) = maybe_item else {
                    break
                };
                let msg = match SubscriptionMessage::new(sink.method_name(), sink.subscription_id(), &item) {
                    Ok(msg) => msg,
                    Err(err) => {
                        tracing::error!(target: "rpc::reth", %err, "Failed to serialize subscription message");
                        break
                    }
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Buffers committed chain notifications and emits them when a new finalized block is received.
async fn finalized_chain_notifications<N>(
    sink: SubscriptionSink,
    mut canon_stream: reth_chain_state::CanonStateNotificationStream<N>,
    mut finalized_stream: reth_chain_state::ForkChoiceStream<SealedHeader<N::BlockHeader>>,
) where
    N: NodePrimitives,
{
    let mut buffered: Vec<CanonStateNotification<N>> = Vec::new();

    loop {
        reth_concurrency::_async::select! {
            _ = sink.closed() => {
                break
            }
            maybe_canon = canon_stream.next() => {
                let Some(notification) = maybe_canon else { break };
                match &notification {
                    CanonStateNotification::Commit { .. } => {
                        buffered.push(notification);
                    }
                    CanonStateNotification::Reorg { old, new } => {
                        let first_reverted = old.first().number();
                        buffered.retain_mut(|notification| {
                            let chain = notification.committed();
                            if chain.first().number() >= first_reverted {
                                return false
                            }
                            // Preserve the canonical prefix of a segment crossing the fork.
                            if chain.tip().number() >= first_reverted {
                                let (blocks, mut outcome, mut trie_data) = (*chain).clone().into_inner();
                                outcome.revert_to(first_reverted - 1);
                                trie_data.split_off(&first_reverted);
                                *notification = CanonStateNotification::Commit {
                                    new: Arc::new(Chain::new(
                                        blocks.into_blocks().take_while(|b| b.number() < first_reverted),
                                        outcome,
                                        trie_data,
                                    )),
                                };
                            }
                            true
                        });
                        if !new.is_empty() {
                            buffered.push(CanonStateNotification::Commit { new: new.clone() });
                        }
                    }
                }
            }
            maybe_finalized = finalized_stream.next() => {
                let Some(finalized_header) = maybe_finalized else { break };
                let finalized_num = finalized_header.number();

                let mut committed = Vec::new();
                buffered.retain(|n| {
                    if *n.committed().range().end() <= finalized_num {
                        committed.push(n.clone());
                        false
                    } else {
                        true
                    }
                });

                if committed.is_empty() {
                    continue;
                }

                committed.sort_by_key(|n| *n.committed().range().start());

                let msg = match SubscriptionMessage::new(
                    sink.method_name(),
                    sink.subscription_id(),
                    &committed,
                ) {
                    Ok(msg) => msg,
                    Err(err) => {
                        tracing::error!(target: "rpc::reth", %err, "Failed to serialize finalized chain notification");
                        break
                    }
                };
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        }
    }
}

impl<Provider, EvmConfig> std::fmt::Debug for RethApi<Provider, EvmConfig> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RethApi").finish_non_exhaustive()
    }
}

impl<Provider, EvmConfig> Clone for RethApi<Provider, EvmConfig> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

struct RethApiInner<Provider, EvmConfig> {
    /// The provider that can interact with the chain.
    provider: Provider,
    /// The EVM configuration used to create block executors.
    evm_config: EvmConfig,
    /// Guard to restrict the number of concurrent block re-execution requests.
    blocking_task_guard: BlockingTaskGuard,
    /// The type that can spawn tasks which would otherwise block.
    task_spawner: Runtime,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{constants::ETH_TO_WEI, transaction::TransactionMeta, Block, Header};
    use alloy_eips::{BlockHashOrNumber, BlockNumHash, BlockNumberOrTag};
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_primitives::{Address, BlockHash, BlockNumber, TxHash, TxNumber, B256};
    use evm2::evm::AccountInfo;
    use parking_lot::Mutex;
    use reth_chain_state::{CanonStateNotifications, ExecutedBlock};
    use reth_chainspec::{ChainInfo, ChainSpecBuilder};
    use reth_db_api::models::{AccountBeforeTx, StoredBlockBodyIndices};
    use reth_db_common::init::init_genesis;
    use reth_errors::ProviderResult;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_execution_types::RecoveredBlockAndExecutionOutput;
    use reth_primitives_traits::{Block as _, RecoveredBlock, SealedOrRecoveredBlock};
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{create_test_provider_factory_with_chain_spec, MockEthProvider},
        BlockWriter,
    };
    use reth_storage_api::{
        BlockBodyIndicesProvider, BlockNumReader, BlockSource, HeaderProvider, ReceiptProvider,
        ReceiptProviderIdExt, StateProviderBox, TransactionsProvider,
    };
    use reth_trie_common::{bundle_state::BundleState, HashedPostState, KeccakKeyHasher};
    use std::{
        collections::BTreeMap,
        ops::{RangeBounds, RangeInclusive},
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ReorgHook {
        SealedHeaderById,
        BlockHashForId,
        HistoryByBlockHash,
        AccountBlockChangeset,
    }

    type HookFn = Box<dyn FnOnce() + Send>;

    #[derive(Clone)]
    struct ReorgProvider<P> {
        inner: P,
        canonical_hashes: Arc<Mutex<BTreeMap<BlockNumber, B256>>>,
        recorded_history_hashes: Arc<Mutex<Vec<B256>>>,
        hook: Arc<Mutex<Option<(ReorgHook, HookFn)>>>,
    }

    impl<P> ReorgProvider<P> {
        fn new(inner: P) -> Self {
            Self {
                inner,
                canonical_hashes: Default::default(),
                recorded_history_hashes: Default::default(),
                hook: Default::default(),
            }
        }

        fn set_canonical_hashes(&self, hashes: impl IntoIterator<Item = (BlockNumber, B256)>) {
            let mut guard = self.canonical_hashes.lock();
            guard.clear();
            guard.extend(hashes);
        }

        fn set_hook(&self, target: ReorgHook, f: impl FnOnce() + Send + 'static) {
            *self.hook.lock() = Some((target, Box::new(f)));
        }

        fn take_recorded_history_hashes(&self) -> Vec<B256> {
            std::mem::take(&mut *self.recorded_history_hashes.lock())
        }

        fn run_hook(&self, target: ReorgHook) {
            let callback = {
                let mut guard = self.hook.lock();
                if guard.as_ref().is_some_and(|(hook, _)| *hook == target) {
                    guard.take().map(|(_, f)| f)
                } else {
                    None
                }
            };
            if let Some(f) = callback {
                f();
            }
        }
    }

    impl<P: BlockHashReader> BlockHashReader for ReorgProvider<P> {
        fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
            if let Some(&hash) = self.canonical_hashes.lock().get(&number) {
                return Ok(Some(hash))
            }
            self.inner.block_hash(number)
        }

        fn canonical_hashes_range(
            &self,
            start: BlockNumber,
            end: BlockNumber,
        ) -> ProviderResult<Vec<B256>> {
            self.inner.canonical_hashes_range(start, end)
        }
    }

    impl<P: BlockNumReader> BlockNumReader for ReorgProvider<P> {
        fn chain_info(&self) -> ProviderResult<ChainInfo> {
            self.inner.chain_info()
        }

        fn best_block_number(&self) -> ProviderResult<BlockNumber> {
            self.inner.best_block_number()
        }

        fn last_block_number(&self) -> ProviderResult<BlockNumber> {
            self.inner.last_block_number()
        }

        fn earliest_block_number(&self) -> ProviderResult<BlockNumber> {
            self.inner.earliest_block_number()
        }

        fn block_number(&self, hash: B256) -> ProviderResult<Option<BlockNumber>> {
            self.inner.block_number(hash)
        }
    }

    impl<P: BlockIdReader> BlockIdReader for ReorgProvider<P> {
        fn block_hash_for_id(&self, block_id: BlockId) -> ProviderResult<Option<B256>> {
            let hash = if let BlockId::Number(BlockNumberOrTag::Number(number)) = block_id &&
                let Some(&hash) = self.canonical_hashes.lock().get(&number)
            {
                Some(hash)
            } else {
                self.inner.block_hash_for_id(block_id)?
            };
            self.run_hook(ReorgHook::BlockHashForId);
            Ok(hash)
        }

        fn pending_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
            self.inner.pending_block_num_hash()
        }

        fn safe_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
            self.inner.safe_block_num_hash()
        }

        fn finalized_block_num_hash(&self) -> ProviderResult<Option<BlockNumHash>> {
            self.inner.finalized_block_num_hash()
        }
    }

    impl<P: HeaderProvider> HeaderProvider for ReorgProvider<P> {
        type Header = P::Header;

        fn header(&self, block_hash: BlockHash) -> ProviderResult<Option<Self::Header>> {
            self.inner.header(block_hash)
        }

        fn header_by_number(&self, num: u64) -> ProviderResult<Option<Self::Header>> {
            self.inner.header_by_number(num)
        }

        fn headers_range(
            &self,
            range: impl RangeBounds<BlockNumber>,
        ) -> ProviderResult<Vec<Self::Header>> {
            self.inner.headers_range(range)
        }

        fn sealed_header(
            &self,
            number: BlockNumber,
        ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
            self.inner.sealed_header(number)
        }

        fn sealed_headers_while(
            &self,
            range: impl RangeBounds<BlockNumber>,
            predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
        ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
            self.inner.sealed_headers_while(range, predicate)
        }
    }

    impl<P: BlockBodyIndicesProvider> BlockBodyIndicesProvider for ReorgProvider<P> {
        fn block_body_indices(&self, num: u64) -> ProviderResult<Option<StoredBlockBodyIndices>> {
            self.inner.block_body_indices(num)
        }

        fn block_body_indices_range(
            &self,
            range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
            self.inner.block_body_indices_range(range)
        }
    }

    impl<P: TransactionsProvider> TransactionsProvider for ReorgProvider<P> {
        type Transaction = P::Transaction;

        fn transaction_id(&self, tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
            self.inner.transaction_id(tx_hash)
        }

        fn transaction_by_id(&self, id: TxNumber) -> ProviderResult<Option<Self::Transaction>> {
            self.inner.transaction_by_id(id)
        }

        fn transaction_by_id_unhashed(
            &self,
            id: TxNumber,
        ) -> ProviderResult<Option<Self::Transaction>> {
            self.inner.transaction_by_id_unhashed(id)
        }

        fn transaction_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
            self.inner.transaction_by_hash(hash)
        }

        fn transaction_by_hash_with_meta(
            &self,
            hash: TxHash,
        ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta)>> {
            self.inner.transaction_by_hash_with_meta(hash)
        }

        fn transactions_by_block(
            &self,
            block: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
            self.inner.transactions_by_block(block)
        }

        fn transactions_by_block_range(
            &self,
            range: impl RangeBounds<BlockNumber>,
        ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
            self.inner.transactions_by_block_range(range)
        }

        fn transactions_by_tx_range(
            &self,
            range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Self::Transaction>> {
            self.inner.transactions_by_tx_range(range)
        }

        fn senders_by_tx_range(
            &self,
            range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Address>> {
            self.inner.senders_by_tx_range(range)
        }

        fn transaction_sender(&self, id: TxNumber) -> ProviderResult<Option<Address>> {
            self.inner.transaction_sender(id)
        }
    }

    impl<P: ReceiptProvider> ReceiptProvider for ReorgProvider<P> {
        type Receipt = P::Receipt;

        fn receipt(&self, id: TxNumber) -> ProviderResult<Option<Self::Receipt>> {
            self.inner.receipt(id)
        }

        fn receipt_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
            self.inner.receipt_by_hash(hash)
        }

        fn receipts_by_block(
            &self,
            block: BlockHashOrNumber,
        ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
            self.inner.receipts_by_block(block)
        }

        fn receipts_by_tx_range(
            &self,
            range: impl RangeBounds<TxNumber>,
        ) -> ProviderResult<Vec<Self::Receipt>> {
            self.inner.receipts_by_tx_range(range)
        }

        fn receipts_by_block_range(
            &self,
            block_range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
            self.inner.receipts_by_block_range(block_range)
        }
    }

    impl<P: ReceiptProviderIdExt> ReceiptProviderIdExt for ReorgProvider<P> {}

    impl<P: BlockReader> BlockReader for ReorgProvider<P> {
        type Block = P::Block;

        fn find_block_by_hash(
            &self,
            hash: B256,
            source: BlockSource,
        ) -> ProviderResult<Option<Self::Block>> {
            self.inner.find_block_by_hash(hash, source)
        }

        fn find_sealed_or_recovered_block(
            &self,
            hash: B256,
            source: BlockSource,
        ) -> ProviderResult<Option<SealedOrRecoveredBlock<Self::Block>>> {
            self.inner.find_sealed_or_recovered_block(hash, source)
        }

        fn block(&self, id: BlockHashOrNumber) -> ProviderResult<Option<Self::Block>> {
            self.inner.block(id)
        }

        fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
            self.inner.pending_block()
        }

        fn pending_block_and_receipts(
            &self,
        ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>>
        {
            self.inner.pending_block_and_receipts()
        }

        fn recovered_block(
            &self,
            id: BlockHashOrNumber,
            transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            self.inner.recovered_block(id, transaction_kind)
        }

        fn sealed_block_with_senders(
            &self,
            id: BlockHashOrNumber,
            transaction_kind: TransactionVariant,
        ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
            let id = match id {
                BlockHashOrNumber::Number(number) => self
                    .canonical_hashes
                    .lock()
                    .get(&number)
                    .copied()
                    .map_or(id, BlockHashOrNumber::Hash),
                BlockHashOrNumber::Hash(_) => id,
            };
            self.inner.sealed_block_with_senders(id, transaction_kind)
        }

        fn block_range(
            &self,
            range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<Self::Block>> {
            self.inner.block_range(range)
        }

        fn block_with_senders_range(
            &self,
            range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            self.inner.block_with_senders_range(range)
        }

        fn recovered_block_range(
            &self,
            range: RangeInclusive<BlockNumber>,
        ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
            self.inner.recovered_block_range(range)
        }

        fn block_by_transaction_id(&self, id: TxNumber) -> ProviderResult<Option<BlockNumber>> {
            self.inner.block_by_transaction_id(id)
        }
    }

    impl<P: BlockReaderIdExt> BlockReaderIdExt for ReorgProvider<P> {
        fn block_by_id(&self, id: BlockId) -> ProviderResult<Option<Self::Block>> {
            self.inner.block_by_id(id)
        }

        fn sealed_header_by_id(
            &self,
            id: BlockId,
        ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
            let header = self.inner.sealed_header_by_id(id)?;
            self.run_hook(ReorgHook::SealedHeaderById);
            Ok(header)
        }

        fn header_by_id(&self, id: BlockId) -> ProviderResult<Option<Self::Header>> {
            self.inner.header_by_id(id)
        }
    }

    impl<P: ChangeSetReader> ChangeSetReader for ReorgProvider<P> {
        fn account_block_changeset(
            &self,
            block_number: BlockNumber,
        ) -> ProviderResult<Vec<AccountBeforeTx>> {
            let changeset = self.inner.account_block_changeset(block_number)?;
            self.run_hook(ReorgHook::AccountBlockChangeset);
            Ok(changeset)
        }

        fn get_account_before_block(
            &self,
            block_number: BlockNumber,
            address: Address,
        ) -> ProviderResult<Option<AccountBeforeTx>> {
            self.inner.get_account_before_block(block_number, address)
        }

        fn account_changesets_range(
            &self,
            range: impl RangeBounds<BlockNumber>,
        ) -> ProviderResult<Vec<(BlockNumber, AccountBeforeTx)>> {
            self.inner.account_changesets_range(range)
        }
    }

    impl<P: StateProviderFactory> StateProviderFactory for ReorgProvider<P> {
        type Primitives = P::Primitives;

        fn latest(&self) -> ProviderResult<StateProviderBox> {
            self.inner.latest()
        }

        fn state_with_block_appended(
            &self,
            parent_hash: BlockHash,
            block: ExecutedBlock<Self::Primitives>,
        ) -> ProviderResult<StateProviderBox> {
            self.inner.state_with_block_appended(parent_hash, block)
        }

        fn state_by_block_number_or_tag(
            &self,
            number_or_tag: BlockNumberOrTag,
        ) -> ProviderResult<StateProviderBox> {
            self.inner.state_by_block_number_or_tag(number_or_tag)
        }

        fn history_by_block_number(&self, block: BlockNumber) -> ProviderResult<StateProviderBox> {
            self.inner.history_by_block_number(block)
        }

        fn history_by_block_hash(&self, block: BlockHash) -> ProviderResult<StateProviderBox> {
            self.recorded_history_hashes.lock().push(block);
            let state = self.inner.history_by_block_hash(block)?;
            self.run_hook(ReorgHook::HistoryByBlockHash);
            Ok(state)
        }

        fn state_by_block_hash(&self, block: BlockHash) -> ProviderResult<StateProviderBox> {
            self.inner.state_by_block_hash(block)
        }

        fn pending(&self) -> ProviderResult<StateProviderBox> {
            self.inner.pending()
        }

        fn pending_state_by_hash(
            &self,
            block_hash: B256,
        ) -> ProviderResult<Option<StateProviderBox>> {
            self.inner.pending_state_by_hash(block_hash)
        }

        fn maybe_pending(&self) -> ProviderResult<Option<StateProviderBox>> {
            self.inner.maybe_pending()
        }
    }

    impl<P: CanonStateSubscriptions> CanonStateSubscriptions for ReorgProvider<P> {
        type Primitives = P::Primitives;

        fn subscribe_to_canonical_state(&self) -> CanonStateNotifications<Self::Primitives> {
            self.inner.subscribe_to_canonical_state()
        }
    }

    #[reth_concurrency::test]
    fn balance_changes_ignore_account_existence() {
        let transitions = [
            (1, None, Some(0)),      // Zero-balance creation.
            (2, Some(0), None),      // Zero-balance deletion.
            (3, None, Some(10)),     // Funded creation.
            (4, Some(10), None),     // Funded deletion.
            (5, Some(10), Some(20)), // Balance increase.
            (6, Some(10), Some(0)),  // Existing account emptied.
            (7, Some(10), Some(10)), // Nonce-only change.
        ]
        .map(|(id, before, after)| {
            (
                Address::with_last_byte(id),
                before.map(|balance| AccountInfo {
                    balance: U256::from(balance),
                    nonce: 1,
                    ..Default::default()
                }),
                after.map(|balance| AccountInfo {
                    balance: U256::from(balance),
                    nonce: 2,
                    ..Default::default()
                }),
            )
        });
        let genesis = Genesis::default().extend_accounts(transitions.iter().filter_map(
            |(address, before, _)| {
                before.as_ref().map(|account| {
                    (
                        *address,
                        GenesisAccount::default()
                            .with_balance(account.balance)
                            .with_nonce(Some(account.nonce)),
                    )
                })
            },
        ));
        let factory = create_test_provider_factory_with_chain_spec(Arc::new(
            ChainSpecBuilder::mainnet().genesis(genesis).build(),
        ));
        let genesis_hash = init_genesis(&factory).unwrap();
        let block = Block {
            header: Header { parent_hash: genesis_hash, number: 1, ..Default::default() },
            body: Default::default(),
        };
        let outcome = ExecutionOutcome {
            bundle: BundleState::new(
                transitions.iter().map(|(address, before, after)| {
                    (*address, before.clone(), after.clone(), Default::default())
                }),
                [transitions
                    .iter()
                    .map(|(address, before, _)| (*address, Some(before.clone()), []))],
                [],
            ),
            first_block: 1,
            receipts: vec![vec![]],
            ..Default::default()
        };
        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .append_blocks_with_state(
                vec![block.seal_slow().try_recover().unwrap()],
                &outcome,
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(&outcome.bundle.state)
                    .into_sorted(),
            )
            .unwrap();
        provider_rw.commit().unwrap();
        let api = RethApi::new(
            BlockchainProvider::new(factory).unwrap(),
            (),
            BlockingTaskGuard::new(1),
            Runtime::test(),
        );

        assert_eq!(
            api.try_balance_changes_in_block(1.into()).unwrap(),
            AddressMap::from_iter([
                (Address::with_last_byte(3), U256::from(10)),
                (Address::with_last_byte(4), U256::ZERO),
                (Address::with_last_byte(5), U256::from(20)),
                (Address::with_last_byte(6), U256::ZERO),
            ])
        );
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn block_execution_outcome_at_tip() {
        let provider = MockEthProvider::default();
        let beneficiary = Address::with_last_byte(0x42);
        let first = Header { number: 1, ..Default::default() };
        let second =
            Header { number: 2, parent_hash: first.hash_slow(), beneficiary, ..Default::default() };
        for header in [first, second] {
            provider.add_block(header.hash_slow(), Block { header, body: Default::default() });
        }
        let api = RethApi::new(
            provider,
            EthEvmConfig::mainnet(),
            BlockingTaskGuard::new(1),
            Runtime::test(),
        );

        // The default one-block request includes the mining reward.
        let single = api.block_execution_outcome(2.into(), None).await.unwrap().unwrap();
        assert_eq!(single.first_block(), 2);
        assert_eq!(single.len(), 1);
        assert_eq!(
            single.account(&beneficiary).unwrap().unwrap().balance,
            U256::from(5 * ETH_TO_WEI)
        );

        // A batch ending past the tip returns the same single block.
        let two = Some(U64::from(2));
        assert_eq!(api.block_execution_outcome(2.into(), two).await.unwrap(), Some(single));
        let batch = api.block_execution_outcome(1.into(), two).await.unwrap().unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.first_block(), 1);
        assert_eq!(api.block_execution_outcome(3.into(), two).await.unwrap(), None);

        let cancel = CancelOnDrop::default();
        drop(cancel.clone());
        assert!(matches!(
            api.try_block_execution_outcome(2.into(), 1, &cancel),
            Err(EthApiError::InternalEthError)
        ));
    }

    #[reth_concurrency::test]
    fn balance_changes_in_block_pins_header_across_tip_advance_and_reorg() {
        let address = Address::with_last_byte(1);
        let factory = create_test_provider_factory_with_chain_spec(Arc::new(
            ChainSpecBuilder::mainnet().genesis(Genesis::default()).build(),
        ));
        let genesis_hash = init_genesis(&factory).unwrap();

        let block1 = Block {
            header: Header { parent_hash: genesis_hash, number: 1, ..Default::default() },
            body: Default::default(),
        }
        .seal_slow()
        .try_recover()
        .unwrap();
        let block1_hash = block1.hash();
        let after_block1 = AccountInfo { balance: U256::from(10), nonce: 1, ..Default::default() };
        let outcome1 = ExecutionOutcome {
            bundle: BundleState::new(
                [(address, None, Some(after_block1.clone()), Default::default())],
                [[(address, Some(None), [])]],
                [],
            ),
            first_block: 1,
            receipts: vec![vec![]],
            ..Default::default()
        };
        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .append_blocks_with_state(
                vec![block1],
                &outcome1,
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(&outcome1.bundle.state)
                    .into_sorted(),
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let wrapper = ReorgProvider::new(BlockchainProvider::new(factory.clone()).unwrap());
        let api = RethApi::new(wrapper.clone(), (), BlockingTaskGuard::new(1), Runtime::test());

        let factory_for_hook = factory.clone();
        wrapper.set_hook(ReorgHook::SealedHeaderById, move || {
            let block2 = Block {
                header: Header { parent_hash: block1_hash, number: 2, ..Default::default() },
                body: Default::default(),
            }
            .seal_slow()
            .try_recover()
            .unwrap();
            let after_block2 =
                AccountInfo { balance: U256::from(25), nonce: 2, ..Default::default() };
            let outcome2 = ExecutionOutcome {
                bundle: BundleState::new(
                    [(address, Some(after_block1.clone()), Some(after_block2), Default::default())],
                    [[(address, Some(Some(after_block1)), [])]],
                    [],
                ),
                first_block: 2,
                receipts: vec![vec![]],
                ..Default::default()
            };
            let provider_rw = factory_for_hook.provider_rw().unwrap();
            provider_rw
                .append_blocks_with_state(
                    vec![block2],
                    &outcome2,
                    HashedPostState::from_bundle_state::<KeccakKeyHasher>(&outcome2.bundle.state)
                        .into_sorted(),
                )
                .unwrap();
            provider_rw.commit().unwrap();
        });

        assert_eq!(
            api.try_balance_changes_in_block(BlockId::latest()).unwrap(),
            AddressMap::from_iter([(address, U256::from(10))])
        );
        assert_eq!(wrapper.take_recorded_history_hashes(), vec![block1_hash]);

        let canonical_hashes = Arc::clone(&wrapper.canonical_hashes);
        wrapper.set_hook(ReorgHook::AccountBlockChangeset, move || {
            canonical_hashes.lock().insert(1, B256::with_last_byte(0xff));
        });
        assert!(matches!(
            api.try_balance_changes_in_block(block1_hash.into()),
            Err(EthApiError::HeaderNotFound(id)) if id == BlockId::from(block1_hash)
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn block_execution_outcome_pins_block_hash_and_checks_continuity() {
        let provider = MockEthProvider::default();
        let beneficiary_a = Address::with_last_byte(0x0a);
        let beneficiary_b = Address::with_last_byte(0x0b);

        let header_1a = Header { number: 1, extra_data: vec![0x0a].into(), ..Default::default() };
        let hash_1a = header_1a.hash_slow();
        let header_2a = Header {
            number: 2,
            parent_hash: hash_1a,
            beneficiary: beneficiary_a,
            ..Default::default()
        };
        let hash_2a = header_2a.hash_slow();

        let header_1b = Header { number: 1, extra_data: vec![0x0b].into(), ..Default::default() };
        let hash_1b = header_1b.hash_slow();
        let header_2b = Header {
            number: 2,
            parent_hash: hash_1b,
            beneficiary: beneficiary_b,
            ..Default::default()
        };
        let hash_2b = header_2b.hash_slow();

        for (hash, header) in
            [(hash_1a, header_1a), (hash_2a, header_2a), (hash_1b, header_1b), (hash_2b, header_2b)]
        {
            provider.add_block(hash, Block { header, body: Default::default() });
        }

        let wrapper = ReorgProvider::new(provider);
        wrapper.set_canonical_hashes([(1, hash_1a), (2, hash_2a)]);
        let api = RethApi::new(
            wrapper.clone(),
            EthEvmConfig::mainnet(),
            BlockingTaskGuard::new(1),
            Runtime::test(),
        );

        let canonical_hashes = Arc::clone(&wrapper.canonical_hashes);
        wrapper.set_hook(ReorgHook::BlockHashForId, move || {
            let mut guard = canonical_hashes.lock();
            guard.insert(1, hash_1b);
            guard.insert(2, hash_2b);
        });
        let single =
            api.block_execution_outcome(hash_2a.into(), Some(U64::from(1))).await.unwrap().unwrap();
        assert_eq!(wrapper.take_recorded_history_hashes(), vec![hash_1a]);
        assert_eq!(
            single.account(&beneficiary_a).unwrap().unwrap().balance,
            U256::from(5 * ETH_TO_WEI)
        );
        assert!(single.account(&beneficiary_b).is_none());

        wrapper.set_canonical_hashes([(1, hash_1a), (2, hash_2a)]);
        let canonical_hashes = Arc::clone(&wrapper.canonical_hashes);
        wrapper.set_hook(ReorgHook::HistoryByBlockHash, move || {
            canonical_hashes.lock().insert(2, hash_2b);
        });
        let err =
            api.block_execution_outcome(hash_1a.into(), Some(U64::from(2))).await.unwrap_err();
        let EthApiError::Internal(inner) = err else {
            panic!("expected internal error, got {err:?}")
        };
        assert_eq!(
            inner.to_string(),
            format!("block 2 parent hash mismatch: expected {hash_1a}, got {hash_1b}")
        );
    }
}
