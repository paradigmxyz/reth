use std::{collections::VecDeque, sync::Arc};

use alloy_consensus::BlockHeader;
use alloy_eips::BlockId;
use alloy_primitives::{map::AddressMap, U256, U64};
use futures::{Stream, StreamExt};
use jsonrpsee::{core::RpcResult, PendingSubscriptionSink, SubscriptionMessage, SubscriptionSink};
use reth_chain_state::{
    CanonStateNotification, CanonStateSubscriptions, ForkChoiceSubscriptions,
    PersistedBlockSubscriptions,
};
use reth_errors::RethError;
use reth_evm::{database::StateProviderDatabase, execute::Executor, ConfigureEvm};
use reth_execution_types::{Chain, ExecutionOutcome};
use reth_primitives_traits::{NodePrimitives, SealedHeader};
use reth_rpc_api::{RethApiServer, RethJitAction};
use reth_rpc_eth_types::{EthApiError, EthResult};
use reth_storage_api::{
    BlockReader, BlockReaderIdExt, ChangeSetReader, StateProvider, StateProviderFactory,
    TransactionVariant,
};
use reth_tasks::{pool::BlockingTaskGuard, CancelOnDrop, Runtime};
use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;

/// Most committed chain notifications that `reth_subscribeFinalizedChainNotifications` buffers
/// while it waits for a finalized block.
///
/// A buffered notification keeps the blocks, state and trie data of its chain alive, so a chain
/// that does not finalize must not grow the buffer without limit. This is the capacity of the ExEx
/// manager buffer for the same notifications, and it is far above the finality lag of Ethereum.
const MAX_BUFFERED_FINALIZED_CHAIN_NOTIFICATIONS: usize = 1024;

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
    /// Executes the closure on a new blocking task once a permit is available.
    ///
    /// The task keeps running and holds its permit when the returned future is dropped, so long
    /// running work in `f` should check the given [`CancelOnDrop`] to stop early.
    async fn on_blocking_task<F, R>(&self, f: F) -> EthResult<R>
    where
        F: FnOnce(&Self, &CancelOnDrop) -> EthResult<R> + Send + 'static,
        R: Send + 'static,
    {
        let permit = self
            .inner
            .blocking_task_guard
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| EthApiError::InternalEthError)?;
        let (tx, rx) = oneshot::channel();
        let this = self.clone();
        // cancels the blocking task once the request is dropped
        let guard = CancelOnDrop::default();
        let cancel = guard.clone();
        self.inner.task_spawner.spawn_blocking_task(async move {
            let _permit = permit;
            let res = f(&this, &cancel);
            let _ = tx.send(res);
        });
        rx.await.map_err(|_| EthApiError::InternalEthError)?
    }

    /// Returns post-block balances for accounts whose balance changed in the block.
    ///
    /// Missing accounts are treated as having zero balance.
    pub async fn balance_changes_in_block(&self, block_id: BlockId) -> EthResult<AddressMap<U256>> {
        self.on_blocking_task(move |this, cancel| {
            this.try_balance_changes_in_block(block_id, cancel)
        })
        .await
    }

    fn try_balance_changes_in_block(
        &self,
        block_id: BlockId,
        cancel: &CancelOnDrop,
    ) -> EthResult<AddressMap<U256>> {
        let Some(block_number) = self.provider().block_number_for_id(block_id)? else {
            return Err(EthApiError::HeaderNotFound(block_id))
        };

        let state = self.provider().state_by_block_id(block_id)?;
        let accounts_before = self.provider().account_block_changeset(block_number)?;
        let hash_map = accounts_before.iter().try_fold(
            AddressMap::default(),
            |mut hash_map, account_before| -> EthResult<_> {
                // stop between accounts once the request is dropped
                if cancel.is_cancelled() {
                    return Err(EthApiError::InternalEthError)
                }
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

        self.on_blocking_task(move |this, cancel| {
            this.try_block_execution_outcome(block_id, block_count, cancel)
        })
        .await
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
                .sealed_block_with_senders(block_number.into(), TransactionVariant::WithHash)?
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
///
/// The buffer holds at most [`MAX_BUFFERED_FINALIZED_CHAIN_NOTIFICATIONS`] notifications. If the
/// chain does not finalize for longer, the oldest notifications are dropped and never emitted.
async fn finalized_chain_notifications<N>(
    sink: SubscriptionSink,
    mut canon_stream: reth_chain_state::CanonStateNotificationStream<N>,
    mut finalized_stream: reth_chain_state::ForkChoiceStream<SealedHeader<N::BlockHeader>>,
) where
    N: NodePrimitives,
{
    let mut buffered = VecDeque::<CanonStateNotification<N>>::new();

    loop {
        reth_concurrency::_async::select! {
            // A pending finalized block is handled before a pending commit. A commit into a full
            // buffer then cannot drop a notification that this finalized block covers.
            biased;
            _ = sink.closed() => {
                break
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
            maybe_canon = canon_stream.next() => {
                let Some(notification) = maybe_canon else { break };
                match &notification {
                    CanonStateNotification::Commit { .. } => {
                        buffered.push_back(notification);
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
                            buffered.push_back(CanonStateNotification::Commit { new: new.clone() });
                        }
                    }
                }
                // Each notification adds at most one entry, and the oldest one is at the front.
                if buffered.len() > MAX_BUFFERED_FINALIZED_CHAIN_NOTIFICATIONS &&
                    let Some(dropped) = buffered.pop_front()
                {
                    tracing::debug!(
                        target: "rpc::reth",
                        blocks = ?dropped.committed().range(),
                        "Dropped the oldest buffered chain notification before it was finalized"
                    );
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
    /// Guard to restrict the number of concurrent blocking requests.
    blocking_task_guard: BlockingTaskGuard,
    /// The type that can spawn tasks which would otherwise block.
    task_spawner: Runtime,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{constants::ETH_TO_WEI, Block, Header};
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_primitives::Address;
    use evm2::evm::AccountInfo;
    use jsonrpsee::RpcModule;
    use reth_chain_state::{CanonStateNotificationStream, ForkChoiceStream};
    use reth_chainspec::ChainSpecBuilder;
    use reth_db_common::init::init_genesis;
    use reth_ethereum_primitives::EthPrimitives;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_primitives_traits::Block as _;
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{create_test_provider_factory_with_chain_spec, MockEthProvider},
        BlockWriter,
    };
    use reth_trie_common::{bundle_state::BundleState, HashedPostState, KeccakKeyHasher};
    use std::{collections::BTreeMap, time::Duration};
    use tokio::sync::{broadcast, watch};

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

        let cancel = CancelOnDrop::default();
        assert_eq!(
            api.try_balance_changes_in_block(1.into(), &cancel).unwrap(),
            AddressMap::from_iter([
                (Address::with_last_byte(3), U256::from(10)),
                (Address::with_last_byte(4), U256::ZERO),
                (Address::with_last_byte(5), U256::from(20)),
                (Address::with_last_byte(6), U256::ZERO),
            ])
        );

        drop(cancel.clone());
        assert!(matches!(
            api.try_balance_changes_in_block(1.into(), &cancel),
            Err(EthApiError::InternalEthError)
        ));
    }

    /// `reth_getBalanceChangesInBlock` moves its permit into the blocking task, so dropping the
    /// request does not free the permit while that task still runs.
    #[reth_concurrency::test]
    async fn balance_changes_permit_stays_with_blocking_task() {
        const TIMEOUT: Duration = Duration::from_secs(5);

        let provider = MockEthProvider::default();
        let header = Header { number: 1, ..Default::default() };
        let block_hash = header.hash_slow();
        provider.add_block(block_hash, Block { header, body: Default::default() });
        let api = RethApi::new(provider.clone(), (), BlockingTaskGuard::new(1), Runtime::test());

        // The paused state lookup shows that the blocking task started and stalls it there.
        let (started, resume) = provider.pause_next_state_lookup();
        let mut request = Box::pin(api.balance_changes_in_block(block_hash.into()));
        reth_concurrency::_async::time::timeout(TIMEOUT, async {
            reth_concurrency::_async::select! {
                _ = &mut request => panic!("request finished before its blocking task paused"),
                _ = started => {}
            }
        })
        .await
        .unwrap();
        drop(request);

        // The next request waits for the permit of the dropped one.
        let mut next = Box::pin(api.balance_changes_in_block(block_hash.into()));
        assert!(reth_concurrency::_async::time::timeout(Duration::from_millis(200), &mut next)
            .await
            .is_err());

        resume.send(()).unwrap();
        let changes = reth_concurrency::_async::time::timeout(TIMEOUT, next).await.unwrap();
        assert_eq!(changes.unwrap(), AddressMap::default());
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

    /// A chain that does not finalize must not grow the buffer of the finalized chain subscription
    /// without limit.
    #[reth_concurrency::test]
    async fn finalized_chain_notifications_buffer_is_bounded() {
        const DROPPED: usize = 3;
        const UNFINALIZED: usize = MAX_BUFFERED_FINALIZED_CHAIN_NOTIFICATIONS + DROPPED;

        let (canon_tx, _) = broadcast::channel(UNFINALIZED);
        let (finalized_tx, _) = watch::channel(None);
        let mut module = RpcModule::new((canon_tx.clone(), finalized_tx.clone()));
        module
            .register_subscription("sub", "notif", "unsub", |_, pending, streams| async move {
                let canon_stream =
                    CanonStateNotificationStream::<EthPrimitives>::new(streams.0.subscribe());
                let finalized_stream = ForkChoiceStream::new(streams.1.subscribe());
                if let Ok(sink) = pending.accept().await {
                    finalized_chain_notifications(sink, canon_stream, finalized_stream).await
                }
            })
            .unwrap();
        let (_, mut notifications) =
            module.raw_json_request(r#"{"jsonrpc":"2.0","id":1,"method":"sub"}"#, 1).await.unwrap();

        let headers = (1..=UNFINALIZED as u64 + 1)
            .map(|number| Header { number, ..Default::default() })
            .collect::<Vec<_>>();
        let chains = headers
            .iter()
            .map(|header| {
                let block = Block { header: header.clone(), body: Default::default() };
                Arc::new(Chain::new(
                    [block.seal_slow().try_recover().unwrap()],
                    ExecutionOutcome { first_block: header.number, ..Default::default() },
                    BTreeMap::new(),
                ))
            })
            .collect::<Vec<_>>();
        let (next_chain, chains) = chains.split_last().unwrap();
        for chain in chains {
            canon_tx.send(CanonStateNotification::Commit { new: chain.clone() }).unwrap();
        }
        while !canon_tx.is_empty() {
            tokio::task::yield_now().await;
        }

        // The subscription holds one reference to each chain that it still buffers.
        let buffered = chains.iter().filter(|chain| Arc::strong_count(chain) > 1).count();
        assert_eq!(buffered, MAX_BUFFERED_FINALIZED_CHAIN_NOTIFICATIONS);

        // Finality emits the newest chains in order, without the dropped oldest ones. A commit
        // that is pending together with the finalized block does not drop one more chain.
        let finalized = headers[UNFINALIZED - 1].clone();
        finalized_tx.send(Some(SealedHeader::seal_slow(finalized))).unwrap();
        canon_tx.send(CanonStateNotification::Commit { new: next_chain.clone() }).unwrap();
        let notification =
            serde_json::from_str::<serde_json::Value>(&notifications.recv().await.unwrap())
                .unwrap();
        let emitted = notification["params"]["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|chain| chain["Commit"]["new"]["execution_outcome"]["first_block"].clone())
            .collect::<Vec<_>>();
        assert_eq!(emitted, (DROPPED as u64 + 1..=UNFINALIZED as u64).collect::<Vec<_>>());
    }
}
