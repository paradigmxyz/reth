use std::{collections::VecDeque, future::Future, sync::Arc};

use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, NumHash};
use alloy_primitives::{map::AddressMap, BlockNumber, U256, U64};
use futures::{Stream, StreamExt};
use jsonrpsee::{
    core::{RpcResult, SubscriptionError, SubscriptionResult},
    PendingSubscriptionSink, SubscriptionMessage, SubscriptionSink,
};
use reth_chain_state::{
    CanonStateNotification, CanonStateSubscriptions, ForkChoiceSubscriptions,
    PersistedBlockSubscriptions,
};
use reth_errors::{ProviderError, ProviderResult, RethError, RethResult};
use reth_evm::{database::StateProviderDatabase, execute::Executor, ConfigureEvm};
use reth_execution_types::{Chain, ExecutionOutcome};
use reth_primitives_traits::{NodePrimitives, SealedHeader};
use reth_rpc_api::{RethApiServer, RethJitAction};
use reth_rpc_eth_types::{EthApiError, EthResult};
use reth_rpc_server_types::result::internal_rpc_err;
use reth_storage_api::{
    BlockHashReader, BlockReader, BlockReaderIdExt, ChangeSetReader, StateProvider,
    StateProviderFactory, TransactionVariant,
};
use reth_tasks::{pool::BlockingTaskGuard, CancelOnDrop, Runtime};
use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};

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
        let Some(block_number) = self.provider().block_number_for_id(block_id)? else {
            return Err(EthApiError::HeaderNotFound(block_id))
        };

        let state = self.provider().state_by_block_id(block_id)?;
        let accounts_before = self.provider().account_block_changeset(block_number)?;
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
        let Some(start_block) = self.provider().block_number_for_id(block_id)? else {
            return Ok(None)
        };

        if start_block == 0 {
            return Ok(Some(ExecutionOutcome::default()))
        }

        let state_provider = self.provider().history_by_block_number(start_block - 1)?;
        let db = StateProviderDatabase::new((&state_provider).into_evm_state_provider());

        let mut blocks = Vec::with_capacity(block_count as usize);
        for block_number in start_block..start_block + block_count {
            let Some(block) = self
                .provider()
                .recovered_block(block_number.into(), TransactionVariant::WithHash)?
            else {
                if block_number == start_block {
                    return Ok(None)
                }
                break;
            };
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
        // Keep broadcast lag visible: a missed reorg must end the subscription, not leave a gap.
        let canon_stream = BroadcastStream::new(self.provider().subscribe_to_canonical_state());
        let finalized_stream = self.provider().finalized_block_stream();
        // Runs inline so a lag error closes the subscription; jsonrpsee already spawns this future.
        finalized_chain_notifications(sink, canon_stream, finalized_stream, self.provider()).await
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

// Buffers committed chains and emits them once they are finalized and canonical.
//
// Ends with an error when canonical notifications were missed, since a lost reorg can't be undone.
async fn finalized_chain_notifications<N: NodePrimitives>(
    sink: SubscriptionSink,
    mut canon_stream: impl Stream<Item = Result<CanonStateNotification<N>, BroadcastStreamRecvError>>
        + Unpin,
    mut finalized_stream: impl Stream<Item = SealedHeader<N::BlockHeader>> + Unpin,
    provider: impl BlockHashReader,
) -> SubscriptionResult {
    let mut buffer = FinalizedChainBuffer::default();

    loop {
        reth_concurrency::_async::select! {
            _ = sink.closed() => {
                break
            }
            maybe_canon = canon_stream.next() => match maybe_canon {
                Some(Ok(notification)) => buffer.on_canon_state(notification),
                Some(Err(BroadcastStreamRecvError::Lagged(skipped))) => {
                    tracing::debug!(target: "rpc::reth", skipped, "Finalized chain subscription lagged");
                    let error = internal_rpc_err(format!(
                        "missed {skipped} canonical state notifications, resync and resubscribe"
                    ));
                    return Err(SubscriptionError::from_json(serde_json::value::to_raw_value(&error)?))
                }
                None => break,
            },
            maybe_finalized = finalized_stream.next() => {
                let Some(finalized_header) = maybe_finalized else { break };
                buffer.finalized = Some(finalized_header.num_hash());
            }
        }

        // Either event can release buffered chains: a new commit, reorg or finalized block.
        let committed = buffer.drain_finalized(&provider);
        if committed.is_empty() {
            continue
        }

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

    Ok(())
}

// Committed chains waiting until they are finalized and canonical.
#[derive(Debug, Default)]
struct FinalizedChainBuffer<N: NodePrimitives> {
    // Undelivered chains in canonical order.
    chains: VecDeque<Arc<Chain<N>>>,
    // Latest finalized block received.
    finalized: Option<NumHash>,
    // Highest delivered block, so readopted or overlapping blocks are not sent twice.
    delivered: Option<BlockNumber>,
}

impl<N: NodePrimitives> FinalizedChainBuffer<N> {
    // Drops reverted blocks from the buffer and queues newly committed ones.
    fn on_canon_state(&mut self, notification: CanonStateNotification<N>) {
        let new = match notification {
            CanonStateNotification::Commit { new } => new,
            CanonStateNotification::Reorg { old, new } => {
                // Keep the canonical prefix of a chain crossing the fork.
                let first_reverted = old.first().number();
                self.chains = std::mem::take(&mut self.chains)
                    .into_iter()
                    .filter_map(|chain| split_chain(chain, first_reverted).0)
                    .collect();
                new
            }
        };
        // Commits extend the tip and reorgs truncate first, so the buffer stays ordered.
        if !new.is_empty() {
            self.chains.push_back(new);
        }
    }

    // Removes buffered chains up to the finalized block once they are canonical.
    fn drain_finalized(
        &mut self,
        provider: &impl BlockHashReader,
    ) -> Vec<CanonStateNotification<N>> {
        let mut drained = Vec::new();
        // The finalized marker can run ahead of the provider's canonical view.
        let Some(finalized) = self.finalized else { return drained };
        match is_canonical(provider, finalized) {
            Ok(true) => {}
            Ok(false) => return drained,
            Err(err) => {
                tracing::debug!(target: "rpc::reth", %err, "Failed to check finalized block");
                return drained
            }
        }

        // Stop at the first unresolved chain so `delivered` never skips over its blocks.
        while let Some(chain) = self.chains.front() &&
            chain.tip().number() <= finalized.number
        {
            let fork = match first_noncanonical_block(provider, chain) {
                Ok(fork) => fork,
                Err(err) => {
                    tracing::debug!(target: "rpc::reth", %err, "Failed to check buffered chain");
                    break
                }
            };
            let mut chain = Arc::clone(chain);
            self.chains.pop_front();

            // Blocks reorged away below finality are dropped, even if their reorg was never seen.
            if let Some(fork) = fork {
                let Some(canonical) = split_chain(chain, fork).0 else { continue };
                chain = canonical;
            }
            if let Some(delivered) = self.delivered {
                let Some(undelivered) = split_chain(chain, delivered + 1).1 else { continue };
                chain = undelivered;
            }
            self.delivered = Some(chain.tip().number());
            drained.push(CanonStateNotification::Commit { new: chain });
        }
        drained
    }
}

// Blocks of a shared chain below and from a split point; empty sides are `None`.
type ChainHalves<N> = (Option<Arc<Chain<N>>>, Option<Arc<Chain<N>>>);

// Splits a shared chain into the blocks below `at` and from `at` onwards.
//
// Clones the chain only when both sides are non-empty.
fn split_chain<N: NodePrimitives>(chain: Arc<Chain<N>>, at: BlockNumber) -> ChainHalves<N> {
    if at <= chain.first().number() {
        return (None, Some(chain))
    }
    if at > chain.tip().number() {
        return (Some(chain), None)
    }
    let (lower, higher) = Arc::unwrap_or_clone(chain).split_at(at);
    (lower.map(Arc::new), higher.map(Arc::new))
}

// Returns the first block of `chain` that is not canonical, or `None` if all of it is.
fn first_noncanonical_block<N: NodePrimitives>(
    provider: &impl BlockHashReader,
    chain: &Chain<N>,
) -> ProviderResult<Option<BlockNumber>> {
    // Blocks are hash-linked, so a canonical tip makes the whole chain canonical.
    if is_canonical(provider, chain.tip().num_hash())? {
        return Ok(None)
    }
    for block in chain.blocks_iter() {
        if !is_canonical(provider, block.num_hash())? {
            return Ok(Some(block.number()))
        }
    }
    Ok(None)
}

// Returns whether `block` is canonical.
//
// Only asked at or below the finalized block, so a missing hash is a lookup error, not a fork.
fn is_canonical(provider: &impl BlockHashReader, block: NumHash) -> ProviderResult<bool> {
    let hash = provider
        .block_hash(block.number)?
        .ok_or_else(|| ProviderError::HeaderNotFound(block.number.into()))?;
    Ok(hash == block.hash)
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
    use alloy_consensus::{Block, Header};
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_primitives::{Address, B256};
    use evm2::evm::AccountInfo;
    use jsonrpsee::types::error::INTERNAL_ERROR_CODE;
    use reth_chainspec::ChainSpecBuilder;
    use reth_db_common::init::init_genesis;
    use reth_ethereum_primitives::EthPrimitives;
    use reth_primitives_traits::{Block as _, RecoveredBlock};
    use reth_provider::{
        providers::BlockchainProvider, test_utils::create_test_provider_factory_with_chain_spec,
        BlockWriter,
    };
    use reth_testing_utils::generators::{self, random_block_range, BlockRangeParams};
    use reth_trie_common::{bundle_state::BundleState, HashedPostState, KeccakKeyHasher};
    use std::{collections::BTreeMap, ops::RangeInclusive};
    use tokio::sync::broadcast;

    // Canonical hashes by number; a `None` hash makes the lookup fail.
    #[derive(Default)]
    struct CanonicalHashes(BTreeMap<BlockNumber, Option<B256>>);

    impl CanonicalHashes {
        // Marks `blocks` as canonical at their heights.
        fn extend(&mut self, blocks: &[RecoveredBlock<reth_ethereum_primitives::Block>]) {
            self.0.extend(blocks.iter().map(|block| (block.number(), Some(block.hash()))));
        }
    }

    impl BlockHashReader for CanonicalHashes {
        fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
            match self.0.get(&number) {
                Some(Some(hash)) => Ok(Some(*hash)),
                Some(None) => Err(ProviderError::UnsupportedProvider),
                None => Ok(None),
            }
        }

        fn canonical_hashes_range(
            &self,
            start: BlockNumber,
            end: BlockNumber,
        ) -> ProviderResult<Vec<B256>> {
            (start..end).filter_map(|number| self.block_hash(number).transpose()).collect()
        }
    }

    // Returns linked empty blocks at `numbers` on top of `parent`.
    fn random_blocks(
        numbers: RangeInclusive<BlockNumber>,
        parent: B256,
    ) -> Vec<RecoveredBlock<reth_ethereum_primitives::Block>> {
        let params =
            BlockRangeParams { parent: Some(parent), tx_count: 0..1, ..Default::default() };
        random_block_range(&mut generators::rng(), numbers, params)
            .into_iter()
            .map(|block| block.try_recover().unwrap())
            .collect()
    }

    // Commits `blocks` as one chain with one empty receipt list per block.
    fn commit(
        blocks: &[RecoveredBlock<reth_ethereum_primitives::Block>],
    ) -> CanonStateNotification {
        let outcome = ExecutionOutcome::new(
            Default::default(),
            vec![vec![]; blocks.len()],
            blocks[0].number(),
            vec![],
        );
        CanonStateNotification::Commit {
            new: Arc::new(Chain::new(blocks.to_vec(), outcome, BTreeMap::new())),
        }
    }

    // Drains the buffer and returns the range and tip hash of each delivered chain.
    fn drain(
        buffer: &mut FinalizedChainBuffer<EthPrimitives>,
        provider: &CanonicalHashes,
    ) -> Vec<(RangeInclusive<BlockNumber>, B256)> {
        buffer
            .drain_finalized(provider)
            .iter()
            .map(|notification| (notification.committed().range(), notification.tip().hash()))
            .collect()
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

    #[test]
    fn finalized_buffer_waits_for_rewind_of_unfinalized_tip() {
        let blocks = random_blocks(1..=10, B256::ZERO);
        let mut provider = CanonicalHashes::default();
        provider.extend(&blocks);
        let mut buffer = FinalizedChainBuffer::default();
        buffer.on_canon_state(commit(&blocks));
        buffer.finalized = Some(blocks[4].num_hash());

        // Blocks above finality wait for the rewind that removes them.
        assert_eq!(drain(&mut buffer, &provider), vec![]);
        provider.0.split_off(&6);
        buffer.on_canon_state(CanonStateNotification::Reorg {
            old: commit(&blocks[5..]).committed(),
            new: Default::default(),
        });
        assert_eq!(drain(&mut buffer, &provider), vec![(1..=5, blocks[4].hash())]);
    }

    #[test]
    fn finalized_buffer_waits_for_finalized_block_to_be_canonical() {
        let blocks = random_blocks(1..=5, B256::ZERO);
        let fork = random_blocks(5..=5, blocks[3].hash());
        let mut provider = CanonicalHashes::default();
        provider.extend(&blocks);
        let mut buffer = FinalizedChainBuffer::default();
        buffer.on_canon_state(commit(&blocks));
        buffer.finalized = Some(fork[0].num_hash());

        // The marker for the fork arrives before the provider and the reorg switch to it.
        assert_eq!(drain(&mut buffer, &provider), vec![]);
        provider.extend(&fork);
        buffer.on_canon_state(CanonStateNotification::Reorg {
            old: commit(&blocks[4..]).committed(),
            new: commit(&fork).committed(),
        });
        assert_eq!(
            drain(&mut buffer, &provider),
            vec![(1..=4, blocks[3].hash()), (5..=5, fork[0].hash())]
        );
    }

    #[test]
    fn finalized_buffer_drops_noncanonical_blocks_without_reorg() {
        let blocks = random_blocks(1..=6, B256::ZERO);
        let fork = random_blocks(5..=7, blocks[3].hash());
        let mut provider = CanonicalHashes::default();
        provider.extend(&blocks[..4]);
        provider.extend(&fork);
        let mut buffer = FinalizedChainBuffer::default();
        buffer.on_canon_state(commit(&blocks));
        buffer.on_canon_state(commit(&fork[2..]));
        buffer.finalized = Some(fork[2].num_hash());

        // The orphaned tip must not block the canonical prefix or later chains.
        assert_eq!(
            drain(&mut buffer, &provider),
            vec![(1..=4, blocks[3].hash()), (7..=7, fork[2].hash())]
        );
    }

    #[test]
    fn finalized_buffer_skips_delivered_blocks() {
        let blocks = random_blocks(1..=3, B256::ZERO);
        let mut provider = CanonicalHashes::default();
        provider.extend(&blocks);
        let mut buffer =
            FinalizedChainBuffer { finalized: Some(blocks[2].num_hash()), ..Default::default() };
        buffer.on_canon_state(commit(&blocks[..2]));
        assert_eq!(drain(&mut buffer, &provider), vec![(1..=2, blocks[1].hash())]);

        // A queued rewind and readoption must not resend blocks 1 and 2.
        buffer.on_canon_state(CanonStateNotification::Reorg {
            old: commit(&blocks[..2]).committed(),
            new: Default::default(),
        });
        buffer.on_canon_state(commit(&blocks[..2]));
        buffer.on_canon_state(commit(&blocks[1..]));
        assert_eq!(drain(&mut buffer, &provider), vec![(3..=3, blocks[2].hash())]);
    }

    #[test]
    fn finalized_buffer_retains_chains_after_failed_lookup() {
        for lookup in [None, Some(None)] {
            let blocks = random_blocks(1..=3, B256::ZERO);
            let mut provider = CanonicalHashes::default();
            provider.extend(&blocks);
            let mut buffer = FinalizedChainBuffer::default();
            for block in &blocks {
                buffer.on_canon_state(commit(std::slice::from_ref(block)));
            }
            buffer.finalized = Some(blocks[2].num_hash());

            // A missing or failed lookup at block 1 holds back the later chains too.
            match lookup {
                Some(hash) => provider.0.insert(1, hash),
                None => provider.0.remove(&1),
            };
            assert_eq!(drain(&mut buffer, &provider), vec![]);
            provider.extend(&blocks[..1]);
            assert_eq!(
                drain(&mut buffer, &provider),
                blocks
                    .iter()
                    .map(|block| (block.number()..=block.number(), block.hash()))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[tokio::test]
    async fn finalized_subscription_ends_on_lag() {
        let (canon_tx, _) = broadcast::channel(1);
        let mut module = jsonrpsee::RpcModule::new(canon_tx.clone());
        module
            .register_subscription("sub", "notif", "unsub", |_, pending, canon_tx| async move {
                let canon_stream = BroadcastStream::new(canon_tx.subscribe());
                finalized_chain_notifications::<EthPrimitives>(
                    pending.accept().await?,
                    canon_stream,
                    futures::stream::pending(),
                    CanonicalHashes::default(),
                )
                .await
            })
            .unwrap();
        let (_, mut notifications) =
            module.raw_json_request(r#"{"jsonrpc":"2.0","id":1,"method":"sub"}"#, 8).await.unwrap();

        // Two sends into a capacity-one channel make the subscriber miss one notification.
        let blocks = random_blocks(1..=2, B256::ZERO);
        canon_tx.send(commit(&blocks[..1])).unwrap();
        canon_tx.send(commit(&blocks[1..])).unwrap();
        let notification =
            serde_json::from_str::<serde_json::Value>(&notifications.recv().await.unwrap())
                .unwrap();
        assert_eq!(
            notification["params"]["error"],
            serde_json::json!({
                "code": INTERNAL_ERROR_CODE,
                "message": "missed 1 canonical state notifications, resync and resubscribe",
            })
        );
        assert_eq!(notifications.recv().await, None);
        assert_eq!(canon_tx.receiver_count(), 0);
    }
}
