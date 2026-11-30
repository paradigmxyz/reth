use crate::{
    manager::DEFAULT_EXEX_MANAGER_CAPACITY, BackfillJobFactory, ExExNotification,
    StreamBackfillJob, WalHandle,
};
use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumHash;
use futures::{Stream, StreamExt};
use reth_ethereum_primitives::EthPrimitives;
use reth_evm::ConfigureEvm;
use reth_exex_types::ExExHead;
use reth_node_api::NodePrimitives;
use reth_provider::{BlockNumReader, BlockReader, Chain, StateProviderFactory};
use reth_stages_api::ExecutionStageThresholds;
use std::{
    collections::VecDeque,
    fmt::Debug,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};
use tokio::sync::mpsc::Receiver;
use tracing::debug;

/// A stream of [`ExExNotification`]s. The stream will emit notifications for all blocks. If the
/// stream is configured with a head via [`ExExNotifications::set_with_head`] or
/// [`ExExNotifications::with_head`], it will run backfill jobs to catch up to the node head.
#[derive(Debug)]
pub struct ExExNotifications<P, E>
where
    E: ConfigureEvm,
{
    inner: ExExNotificationsInner<P, E>,
}

/// A trait, that represents a stream of [`ExExNotification`]s. The stream will emit notifications
/// for all blocks. If the stream is configured with a head via [`ExExNotifications::set_with_head`]
/// or [`ExExNotifications::with_head`], it will run backfill jobs to catch up to the node head.
pub trait ExExNotificationsStream<N: NodePrimitives = EthPrimitives>:
    Stream<Item = eyre::Result<ExExNotification<N>>> + Unpin
{
    /// Sets [`ExExNotificationsStream`] to a stream of [`ExExNotification`]s without a head.
    ///
    /// It's a no-op if the stream has already been configured without a head.
    ///
    /// See the documentation of [`ExExNotificationsWithoutHead`] for more details.
    fn set_without_head(&mut self);

    /// Sets [`ExExNotificationsStream`] to a stream of [`ExExNotification`]s with the provided
    /// head.
    ///
    /// It's a no-op if the stream has already been configured with a head.
    ///
    /// See the documentation of [`ExExNotificationsWithHead`] for more details.
    fn set_with_head(&mut self, exex_head: ExExHead);

    /// Returns a new [`ExExNotificationsStream`] without a head.
    ///
    /// See the documentation of [`ExExNotificationsWithoutHead`] for more details.
    fn without_head(self) -> Self
    where
        Self: Sized;

    /// Returns a new [`ExExNotificationsStream`] with the provided head.
    ///
    /// See the documentation of [`ExExNotificationsWithHead`] for more details.
    fn with_head(self, exex_head: ExExHead) -> Self
    where
        Self: Sized;

    /// Sets custom thresholds for the backfill job.
    ///
    /// These thresholds control how many blocks are included in each backfill notification.
    /// Only takes effect when the stream is configured with a head.
    ///
    /// By default, the backfill job uses [`BackfillJobFactory`] defaults (up to 500,000 blocks
    /// per batch, bounded by 30s execution time).
    fn set_backfill_thresholds(&mut self, _thresholds: ExecutionStageThresholds) {}
}

#[derive(Debug)]
enum ExExNotificationsInner<P, E>
where
    E: ConfigureEvm,
{
    /// A stream of [`ExExNotification`]s. The stream will emit notifications for all blocks.
    WithoutHead(ExExNotificationsWithoutHead<P, E>),
    /// A stream of [`ExExNotification`]s. The stream will only emit notifications for blocks that
    /// are committed or reverted after the given head.
    WithHead(Box<ExExNotificationsWithHead<P, E>>),
    /// Internal state used when transitioning between [`ExExNotificationsInner::WithoutHead`] and
    /// [`ExExNotificationsInner::WithHead`].
    Invalid,
}

impl<P, E> ExExNotificationsInner<P, E>
where
    E: ConfigureEvm,
{
    /// Returns the provider of the underlying stream.
    fn provider(&self) -> &P {
        match self {
            Self::WithoutHead(n) => &n.provider,
            Self::WithHead(n) => &n.provider,
            Self::Invalid => unreachable!(),
        }
    }
}

impl<P, E> ExExNotifications<P, E>
where
    E: ConfigureEvm,
{
    /// Creates a new stream of [`ExExNotifications`] without a head.
    pub const fn new(
        node_head: BlockNumHash,
        provider: P,
        evm_config: E,
        notifications: Receiver<ExExNotification<E::Primitives>>,
        wal_handle: WalHandle<E::Primitives>,
    ) -> Self {
        Self {
            inner: ExExNotificationsInner::WithoutHead(ExExNotificationsWithoutHead::new(
                node_head,
                provider,
                evm_config,
                notifications,
                wal_handle,
            )),
        }
    }

    /// As [`set_with_head`](ExExNotificationsStream::set_with_head), but backfills up to the
    /// node's current canonical head rather than the head captured at construction.
    pub fn catch_up_with_head(&mut self, exex_head: ExExHead) -> eyre::Result<()>
    where
        P: BlockNumReader,
    {
        // Resolve the current canonical head before tearing down the stream state, so a failed
        // lookup leaves the stream untouched.
        let local_head: BlockNumHash = self.inner.provider().chain_info()?.into();

        let current = std::mem::replace(&mut self.inner, ExExNotificationsInner::Invalid);
        let (provider, evm_config, notifications, wal_handle, backfill_thresholds) = match current {
            ExExNotificationsInner::WithoutHead(n) => {
                (n.provider, n.evm_config, n.notifications, n.wal_handle, None)
            }
            ExExNotificationsInner::WithHead(n) => {
                (n.provider, n.evm_config, n.notifications, n.wal_handle, n.backfill_thresholds)
            }
            ExExNotificationsInner::Invalid => unreachable!(),
        };
        let mut with_head = ExExNotificationsWithHead::new(
            local_head,
            provider,
            evm_config,
            notifications,
            wal_handle,
            exex_head,
        );
        // Preserve any custom backfill thresholds so the catch-up backfill respects the limits
        // the ExEx already configured.
        with_head.backfill_thresholds = backfill_thresholds;
        self.inner = ExExNotificationsInner::WithHead(Box::new(with_head));
        Ok(())
    }
}

impl<P, E> ExExNotificationsStream<E::Primitives> for ExExNotifications<P, E>
where
    P: BlockReader + StateProviderFactory + Clone + Unpin + 'static,
    E: ConfigureEvm<Primitives: NodePrimitives<Block = P::Block>> + 'static,
{
    fn set_without_head(&mut self) {
        let current = std::mem::replace(&mut self.inner, ExExNotificationsInner::Invalid);
        self.inner = ExExNotificationsInner::WithoutHead(match current {
            ExExNotificationsInner::WithoutHead(notifications) => notifications,
            ExExNotificationsInner::WithHead(notifications) => ExExNotificationsWithoutHead::new(
                notifications.initial_local_head,
                notifications.provider,
                notifications.evm_config,
                notifications.notifications,
                notifications.wal_handle,
            ),
            ExExNotificationsInner::Invalid => unreachable!(),
        });
    }

    fn set_with_head(&mut self, exex_head: ExExHead) {
        let current = std::mem::replace(&mut self.inner, ExExNotificationsInner::Invalid);
        self.inner = ExExNotificationsInner::WithHead(match current {
            ExExNotificationsInner::WithoutHead(notifications) => {
                Box::new(notifications.with_head(exex_head))
            }
            ExExNotificationsInner::WithHead(notifications) => {
                Box::new(ExExNotificationsWithHead::new(
                    notifications.initial_local_head,
                    notifications.provider,
                    notifications.evm_config,
                    notifications.notifications,
                    notifications.wal_handle,
                    exex_head,
                ))
            }
            ExExNotificationsInner::Invalid => unreachable!(),
        });
    }

    fn without_head(mut self) -> Self {
        self.set_without_head();
        self
    }

    fn with_head(mut self, exex_head: ExExHead) -> Self {
        self.set_with_head(exex_head);
        self
    }

    fn set_backfill_thresholds(&mut self, thresholds: ExecutionStageThresholds) {
        if let ExExNotificationsInner::WithHead(notifications) = &mut self.inner {
            notifications.backfill_thresholds = Some(thresholds);
        }
    }
}

impl<P, E> Stream for ExExNotifications<P, E>
where
    P: BlockReader + StateProviderFactory + Clone + Unpin + 'static,
    E: ConfigureEvm<Primitives: NodePrimitives<Block = P::Block>> + 'static,
{
    type Item = eyre::Result<ExExNotification<E::Primitives>>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match &mut self.get_mut().inner {
            ExExNotificationsInner::WithoutHead(notifications) => {
                notifications.poll_next_unpin(cx).map(|result| result.map(Ok))
            }
            ExExNotificationsInner::WithHead(notifications) => notifications.poll_next_unpin(cx),
            ExExNotificationsInner::Invalid => unreachable!(),
        }
    }
}

/// A stream of [`ExExNotification`]s. The stream will emit notifications for all blocks.
pub struct ExExNotificationsWithoutHead<P, E>
where
    E: ConfigureEvm,
{
    node_head: BlockNumHash,
    provider: P,
    evm_config: E,
    notifications: Receiver<ExExNotification<E::Primitives>>,
    wal_handle: WalHandle<E::Primitives>,
}

impl<P: Debug, E> Debug for ExExNotificationsWithoutHead<P, E>
where
    E: ConfigureEvm,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExExNotifications")
            .field("provider", &self.provider)
            .field("evm_config", &self.evm_config)
            .field("notifications", &self.notifications)
            .finish()
    }
}

impl<P, E> ExExNotificationsWithoutHead<P, E>
where
    E: ConfigureEvm,
{
    /// Creates a new instance of [`ExExNotificationsWithoutHead`].
    const fn new(
        node_head: BlockNumHash,
        provider: P,
        evm_config: E,
        notifications: Receiver<ExExNotification<E::Primitives>>,
        wal_handle: WalHandle<E::Primitives>,
    ) -> Self {
        Self { node_head, provider, evm_config, notifications, wal_handle }
    }

    /// Subscribe to notifications with the given head.
    fn with_head(self, head: ExExHead) -> ExExNotificationsWithHead<P, E> {
        ExExNotificationsWithHead::new(
            self.node_head,
            self.provider,
            self.evm_config,
            self.notifications,
            self.wal_handle,
            head,
        )
    }
}

impl<P: Unpin, E> Stream for ExExNotificationsWithoutHead<P, E>
where
    E: ConfigureEvm,
{
    type Item = ExExNotification<E::Primitives>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().notifications.poll_recv(cx)
    }
}

/// A stream of [`ExExNotification`]s. The stream will only emit notifications for blocks that are
/// committed or reverted after the given head. The head is the ExEx's latest view of the host
/// chain.
///
/// Notifications will be sent starting from the head, not inclusive. For example, if
/// `exex_head.number == 10`, then the first notification will be with `block.number == 11`. An
/// `exex_head.number` of 10 indicates that the ExEx has processed up to block 10, and is ready to
/// process block 11.
#[derive(Debug)]
pub struct ExExNotificationsWithHead<P, E>
where
    E: ConfigureEvm,
{
    /// The node's local head at launch.
    initial_local_head: BlockNumHash,
    provider: P,
    evm_config: E,
    notifications: Receiver<ExExNotification<E::Primitives>>,
    wal_handle: WalHandle<E::Primitives>,
    /// The last head delivered to the extension, including live and buffered notifications.
    initial_exex_head: ExExHead,

    /// If true, then we need to check if the ExEx head is on the canonical chain and if not,
    /// revert its head.
    pending_check_canonical: bool,
    /// If true, then we need to check if the ExEx head is behind the node head and if so, backfill
    /// the missing blocks.
    pending_check_backfill: bool,
    /// The backfill job to run before consuming any notifications.
    backfill_job: Option<StreamBackfillJob<E, P, Chain<E::Primitives>>>,
    /// Custom thresholds for the backfill job, if set.
    backfill_thresholds: Option<ExecutionStageThresholds>,
    /// Notifications that arrived during backfill and need to be delivered after it completes.
    /// These are notifications for blocks beyond the backfill range that we must not drop.
    pending_notifications: VecDeque<ExExNotification<E::Primitives>>,
}

impl<P, E> ExExNotificationsWithHead<P, E>
where
    E: ConfigureEvm,
{
    /// Creates a new [`ExExNotificationsWithHead`].
    const fn new(
        node_head: BlockNumHash,
        provider: P,
        evm_config: E,
        notifications: Receiver<ExExNotification<E::Primitives>>,
        wal_handle: WalHandle<E::Primitives>,
        exex_head: ExExHead,
    ) -> Self {
        Self {
            initial_local_head: node_head,
            provider,
            evm_config,
            notifications,
            wal_handle,
            initial_exex_head: exex_head,
            pending_check_canonical: true,
            pending_check_backfill: true,
            backfill_job: None,
            backfill_thresholds: None,
            pending_notifications: VecDeque::new(),
        }
    }

    /// Sets custom thresholds for the backfill job.
    ///
    /// These thresholds control how many blocks are included in each backfill notification.
    /// By default, the backfill job uses [`BackfillJobFactory`] defaults (up to 500,000 blocks
    /// per batch, bounded by 30s execution time).
    ///
    /// If your ExEx is memory-constrained, consider setting a lower `max_blocks` value to
    /// reduce the size of each backfill notification.
    pub const fn with_backfill_thresholds(mut self, thresholds: ExecutionStageThresholds) -> Self {
        self.backfill_thresholds = Some(thresholds);
        self
    }
}

impl<P, E> ExExNotificationsWithHead<P, E>
where
    P: BlockReader + StateProviderFactory + Clone + Unpin + 'static,
    E: ConfigureEvm<Primitives: NodePrimitives<Block = P::Block>> + 'static,
{
    /// Checks if the ExEx head is on the canonical chain.
    ///
    /// If the head block is not found in the database or it's ahead of the node head, it means
    /// we're not on the canonical chain and we need to revert the notification with the ExEx
    /// head block.
    fn check_canonical(&mut self) -> eyre::Result<Option<ExExNotification<E::Primitives>>> {
        if self.provider.is_known(self.initial_exex_head.block.hash)? &&
            self.initial_exex_head.block.number <= self.initial_local_head.number
        {
            // we have the targeted block and that block is below the current head
            debug!(target: "exex::notifications", "ExEx head is on the canonical chain");
            return Ok(None)
        }

        // If the head block is not found in the database, it means we're not on the canonical
        // chain.

        // Get the committed notification for the head block from the WAL.
        let Some(notification) = self
            .wal_handle
            .get_committed_notification_by_block_hash(&self.initial_exex_head.block.hash)?
        else {
            // it's possible that the exex head is further ahead
            if self.initial_exex_head.block.number > self.initial_local_head.number {
                debug!(target: "exex::notifications", "ExEx head is ahead of the canonical chain");
                return Ok(None);
            }

            return Err(eyre::eyre!(
                "Could not find notification for block hash {:?} in the WAL",
                self.initial_exex_head.block.hash
            ))
        };

        // Startup rollback must obey the same applied-prefix rule as live rewinds.
        Ok(self.project_notification(notification.into_inverted()))
    }

    /// Compares the node head against the ExEx head, and backfills if needed.
    ///
    /// CAUTION: This method assumes that the ExEx head is <= the node head, and that it's on the
    /// canonical chain.
    ///
    /// Possible situations are:
    /// - ExEx is behind the node head (`exex_head.number < node_head.number`). Backfill from the
    ///   node database.
    /// - ExEx is at the same block number as the node head (`exex_head.number ==
    ///   node_head.number`). Nothing to do.
    fn check_backfill(&mut self) -> eyre::Result<()> {
        let mut backfill_job_factory =
            BackfillJobFactory::new(self.evm_config.clone(), self.provider.clone());
        if let Some(thresholds) = self.backfill_thresholds.clone() {
            backfill_job_factory = backfill_job_factory.with_thresholds(thresholds);
        }
        match self.initial_exex_head.block.number.cmp(&self.initial_local_head.number) {
            std::cmp::Ordering::Less => {
                // ExEx is behind the node head, start backfill
                debug!(target: "exex::notifications", "ExEx is behind the node head and on the canonical chain, starting backfill");
                let backfill = backfill_job_factory
                    .backfill(
                        self.initial_exex_head.block.number + 1..=self.initial_local_head.number,
                    )
                    .into_stream();
                self.backfill_job = Some(backfill);
            }
            std::cmp::Ordering::Equal => {
                debug!(target: "exex::notifications", "ExEx is at the node head");
            }
            std::cmp::Ordering::Greater => {
                debug!(target: "exex::notifications", "ExEx is ahead of the node head");
            }
        };

        Ok(())
    }

    /// Projects a notification onto the branch prefix actually delivered to this extension.
    fn project_notification(
        &mut self,
        notification: ExExNotification<E::Primitives>,
    ) -> Option<ExExNotification<E::Primitives>> {
        project_notification(&mut self.initial_exex_head.block, notification)
    }
}

/// Moves `block` to the fork block of `reverted` if `reverted` contains it.
///
/// A reverted block no longer proves that the ExEx processed the blocks at its height, so it is
/// replaced by the fork block, which is on both branches. Otherwise, commits of the new branch at
/// or below the old block would be skipped.
pub(crate) fn rewind_to_fork_block<N: NodePrimitives>(
    block: &mut BlockNumHash,
    reverted: &Chain<N>,
) {
    if reverted.block_number(block.hash) == Some(block.number) {
        *block = reverted.fork_block();
    }
}

/// Keeps only blocks in the requested inclusive range, with their execution and cached data.
fn chain_segment<N: NodePrimitives>(chain: &Arc<Chain<N>>, start: u64, end: u64) -> Arc<Chain<N>> {
    if start == chain.first().number() && end == chain.tip().number() {
        return chain.clone()
    }
    let mut outcome = chain.execution_outcome().clone();
    if start > chain.first().number() && !outcome.is_empty() {
        outcome = outcome.split_at(start).1;
    }
    if end < chain.tip().number() {
        outcome.revert_to(end);
    }
    let mut segment = Chain::new(
        chain.blocks().range(start..=end).map(|(_, block)| block.clone()),
        outcome,
        chain
            .trie_data()
            .range(start..=end)
            .map(|(number, data)| (*number, data.clone()))
            .collect(),
    );
    for (number, bal) in chain.bals().range(start..=end) {
        segment.insert_bal(*number, bal.clone());
    }
    Arc::new(segment)
}

/// Removes a reverted suffix from buffered commits without discarding their rollback sides.
fn trim_pending<N: NodePrimitives>(pending: &mut VecDeque<ExExNotification<N>>, fork: u64) {
    pending.retain_mut(|notification| {
        let old = notification.reverted_chain();
        let new = notification.committed_chain().and_then(|new| {
            (new.first().number() <= fork)
                .then(|| chain_segment(&new, new.first().number(), new.tip().number().min(fork)))
        });
        *notification = match (old, new) {
            (Some(old), Some(new)) => ExExNotification::ChainReorged { old, new },
            (Some(old), None) => ExExNotification::ChainReverted { old },
            (None, Some(new)) => ExExNotification::ChainCommitted { new },
            (None, None) => return false,
        };
        true
    });
}

/// Reverts only applied blocks and suppresses already delivered commit prefixes.
fn project_notification<N: NodePrimitives>(
    head: &mut BlockNumHash,
    notification: ExExNotification<N>,
) -> Option<ExExNotification<N>> {
    // The replacement side may already have been backfilled on the new canonical branch.
    if notification.committed_chain().is_some_and(|new| new.tip().num_hash() == *head) {
        return None
    }
    let old = notification.reverted_chain().and_then(|old| {
        if old.block_number(head.hash) != Some(head.number) {
            return None
        }
        let applied = chain_segment(&old, old.first().number(), head.number);
        *head = old.fork_block();
        Some(applied)
    });
    let new = notification.committed_chain().and_then(|new| {
        (new.tip().number() > head.number).then(|| {
            chain_segment(&new, new.first().number().max(head.number + 1), new.tip().number())
        })
    });
    if let Some(new) = &new {
        *head = new.tip().num_hash();
    }
    match (old, new) {
        (Some(old), Some(new)) => Some(ExExNotification::ChainReorged { old, new }),
        (Some(old), None) => Some(ExExNotification::ChainReverted { old }),
        (None, Some(new)) => Some(ExExNotification::ChainCommitted { new }),
        (None, None) => None,
    }
}

impl<P, E> Stream for ExExNotificationsWithHead<P, E>
where
    P: BlockReader + StateProviderFactory + Clone + Unpin + 'static,
    E: ConfigureEvm<Primitives: NodePrimitives<Block = P::Block>> + 'static,
{
    type Item = eyre::Result<ExExNotification<E::Primitives>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        // 1. Check once whether we need to retrieve a notification gap from the WAL.
        if this.pending_check_canonical {
            if let Some(canonical_notification) = this.check_canonical()? {
                return Poll::Ready(Some(Ok(canonical_notification)))
            }

            // ExEx head is on the canonical chain, we no longer need to check it
            this.pending_check_canonical = false;
        }

        // 2. Check once whether we need to trigger backfill sync
        if this.pending_check_backfill {
            this.check_backfill()?;
            this.pending_check_backfill = false;
        }

        // 3. A rewind can invalidate unread backfill heights. Restart at the last block
        // yielded to the ExEx and stop at the fork before delivering the buffered revert.
        if this.backfill_job.is_some() {
            let mut restart = false;
            while this.pending_notifications.len() < DEFAULT_EXEX_MANAGER_CAPACITY &&
                let Poll::Ready(Some(notification)) = this.notifications.poll_recv(cx)
            {
                if let Some(reverted) = notification.reverted_chain() {
                    let fork = reverted.fork_block();
                    trim_pending(&mut this.pending_notifications, fork.number);
                    if fork.number < this.initial_local_head.number {
                        this.initial_local_head = fork;
                        restart = true;
                    }
                    this.pending_notifications.push_back(notification);
                } else if notification
                    .committed_chain()
                    .is_none_or(|chain| chain.tip().number() > this.initial_local_head.number)
                {
                    this.pending_notifications.push_back(notification);
                }
            }
            if restart {
                this.backfill_job = None;
                this.pending_check_backfill = true;
                cx.waker().wake_by_ref();
                return Poll::Pending
            }
        }
        if let Some(backfill_job) = &mut this.backfill_job {
            match ready!(backfill_job.poll_next_unpin(cx)) {
                Some(Ok(chain)) => {
                    this.initial_exex_head.block = chain.tip().num_hash();
                    return Poll::Ready(Some(Ok(ExExNotification::ChainCommitted {
                        new: Arc::new(chain),
                    })))
                }
                Some(Err(err)) => {
                    // The provider can publish the rewind before its notification reaches us.
                    // Retry only the retained prefix instead of failing on a removed height.
                    let head: BlockNumHash = this.provider.chain_info()?.into();
                    if head.number >= this.initial_local_head.number {
                        return Poll::Ready(Some(Err(err.into())))
                    }
                    trim_pending(&mut this.pending_notifications, head.number);
                    this.initial_local_head = head;
                    this.backfill_job = None;
                    this.pending_check_backfill = true;
                    cx.waker().wake_by_ref();
                    return Poll::Pending
                }
                None => {}
            }
            this.backfill_job = None;
        }

        // 4. Replay buffered and live notifications against the same delivered cursor.
        loop {
            let notification = if let Some(notification) = this.pending_notifications.pop_front() {
                notification
            } else {
                let Some(notification) = ready!(this.notifications.poll_recv(cx)) else {
                    return Poll::Ready(None)
                };
                notification
            };
            if let Some(notification) = this.project_notification(notification) {
                return Poll::Ready(Some(Ok(notification)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Wal;
    use alloy_consensus::Header;
    use alloy_eips::BlockNumHash;
    use alloy_primitives::B256;
    use eyre::OptionExt;
    use futures::StreamExt;
    use reth_chain_state::CanonicalInMemoryStateWriter;
    use reth_chainspec::MAINNET;
    use reth_db_common::init::init_genesis;
    use reth_ethereum_primitives::Block;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_execution_types::ExecutionOutcome;
    use reth_primitives_traits::{Block as _, RecoveredBlock};
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_in_memory_state_writer,
            MockNodeTypesWithDB,
        },
        BlockWriter, Chain, DBProvider, DatabaseProviderFactory,
    };
    use reth_testing_utils::generators::{self, random_block, BlockParams};
    use std::collections::BTreeMap;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn exex_notifications_behind_head_canonical() -> eyre::Result<()> {
        let mut rng = generators::rng();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();
        let genesis_hash = init_genesis(&provider_factory)?;
        let genesis_block = provider_factory
            .block(genesis_hash.into())?
            .ok_or_else(|| eyre::eyre!("genesis block not found"))?;

        let provider = BlockchainProvider::new(provider_factory.clone())?;

        let node_head_block = random_block(
            &mut rng,
            genesis_block.number + 1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let node_head = node_head_block.num_hash();
        let provider_rw = provider_factory.provider_rw()?;
        provider_rw.insert_block(&node_head_block)?;
        provider_rw.commit()?;
        let exex_head =
            ExExHead { block: BlockNumHash { number: genesis_block.number, hash: genesis_hash } };

        let notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![random_block(
                    &mut rng,
                    node_head.number + 1,
                    BlockParams { parent: Some(node_head.hash), ..Default::default() },
                )
                .try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };

        let (notifications_tx, notifications_rx) = mpsc::channel(1);

        notifications_tx.send(notification.clone()).await?;

        let mut notifications = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(exex_head);

        // First notification is the backfill of missing blocks from the canonical chain
        assert_eq!(
            notifications.next().await.transpose()?,
            Some(ExExNotification::ChainCommitted {
                new: Arc::new(
                    BackfillJobFactory::new(
                        notifications.evm_config.clone(),
                        notifications.provider.clone()
                    )
                    .backfill(1..=1)
                    .next()
                    .ok_or_eyre("failed to backfill")??
                )
            })
        );

        // Second notification is the actual notification that we sent before
        assert_eq!(notifications.next().await.transpose()?, Some(notification));

        Ok(())
    }

    #[tokio::test]
    async fn catch_up_with_head_after_pause_backfills_missed_blocks() -> eyre::Result<()> {
        let mut rng = generators::rng();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (provider_factory, in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        let genesis_hash = init_genesis(&provider_factory)?;
        let genesis_block = provider_factory
            .block(genesis_hash.into())?
            .ok_or_else(|| eyre::eyre!("genesis block not found"))?;
        let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
            provider_factory.chain_info_headers()?,
            in_memory_state_writer,
        );
        let provider = BlockchainProvider::with_canonical_in_memory_state(
            provider_factory.clone(),
            canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
        );

        let exex_head =
            ExExHead { block: BlockNumHash { number: genesis_block.number, hash: genesis_hash } };
        let (notifications_tx, notifications_rx) = mpsc::channel(1);

        let evm_config = EthEvmConfig::mainnet();
        let mut notifications = ExExNotifications::new(
            BlockNumHash { number: genesis_block.number, hash: genesis_hash },
            provider.clone(),
            evm_config.clone(),
            notifications_rx,
            wal.handle(),
        );
        // The ExEx configures its head at launch, as usual.
        notifications.set_with_head(exex_head);

        // Block 1 is delivered live and consumed, but the ExEx fails to durably process it.
        let node_head_block = random_block(
            &mut rng,
            genesis_block.number + 1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let node_head = node_head_block.num_hash();
        let block_1_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![node_head_block.clone()],
                Default::default(),
                BTreeMap::new(),
            )),
        };
        notifications_tx.send(block_1_notification.clone()).await?;
        assert_eq!(notifications.next().await.transpose()?, Some(block_1_notification));

        // Meanwhile the node commits block 1 and advances its canonical head past the
        // launch-time head.
        let provider_rw = provider_factory.provider_rw()?;
        provider_rw.insert_block(&node_head_block)?;
        provider_rw.commit()?;
        canonical_in_memory_state_writer.set_canonical_head(node_head_block.clone_sealed_header());

        // The ExEx recovers still at genesis and catches up, it needs block 1 again, but that
        // notification is long gone from the channel.
        notifications.catch_up_with_head(exex_head)?;

        let block_2_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![random_block(
                    &mut rng,
                    node_head.number + 1,
                    BlockParams { parent: Some(node_head.hash), ..Default::default() },
                )
                .try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };
        notifications_tx.send(block_2_notification.clone()).await?;

        // Backfill re-delivers block 1 up to the node's current head
        assert_eq!(
            notifications.next().await.transpose()?,
            Some(ExExNotification::ChainCommitted {
                new: Arc::new(
                    BackfillJobFactory::new(evm_config, provider)
                        .backfill(1..=1)
                        .next()
                        .ok_or_eyre("failed to backfill")??
                )
            })
        );
        // followed by the live notification for block 2.
        assert_eq!(notifications.next().await.transpose()?, Some(block_2_notification));

        Ok(())
    }

    #[tokio::test]
    async fn exex_notifications_same_head_canonical() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();
        let genesis_hash = init_genesis(&provider_factory)?;
        let genesis_block = provider_factory
            .block(genesis_hash.into())?
            .ok_or_else(|| eyre::eyre!("genesis block not found"))?;

        let provider = BlockchainProvider::new(provider_factory)?;

        let node_head = BlockNumHash { number: genesis_block.number, hash: genesis_hash };
        let exex_head = ExExHead { block: node_head };

        let notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![Block {
                    header: Header {
                        parent_hash: node_head.hash,
                        number: node_head.number + 1,
                        ..Default::default()
                    },
                    ..Default::default()
                }
                .seal_slow()
                .try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };

        let (notifications_tx, notifications_rx) = mpsc::channel(1);

        notifications_tx.send(notification.clone()).await?;

        let mut notifications = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(exex_head);

        let new_notification = notifications.next().await.transpose()?;
        assert_eq!(new_notification, Some(notification));

        Ok(())
    }

    /// A reorg replacing the ExEx head block at the same height must be delivered, even though
    /// its new tip is not above the ExEx head.
    #[tokio::test]
    async fn exex_notifications_same_head_reorg_at_head() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let (provider, node_head_block, new_block) = same_head_setup()?;
        let node_head = node_head_block.num_hash();
        let exex_head = ExExHead { block: node_head };

        let notification = ExExNotification::ChainReorged {
            old: Arc::new(Chain::new(vec![node_head_block], Default::default(), BTreeMap::new())),
            new: Arc::new(Chain::new(vec![new_block], Default::default(), BTreeMap::new())),
        };

        let (notifications_tx, notifications_rx) = mpsc::channel(1);

        notifications_tx.send(notification.clone()).await?;
        drop(notifications_tx);

        let mut notifications = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(exex_head);

        assert_eq!(notifications.next().await.transpose()?, Some(notification));

        Ok(())
    }

    /// A revert of the ExEx head buffered during backfill must move the ExEx head, so that a later
    /// commit of the new branch at the height of the old head is delivered.
    #[tokio::test]
    async fn exex_notifications_commit_after_revert_buffered_during_backfill() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let (provider, a1, b1) = same_head_setup()?;
        let a2 = random_block(
            &mut generators::rng(),
            2,
            BlockParams { parent: Some(a1.hash()), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let provider_rw = provider.database_provider_rw()?;
        provider_rw.insert_block(&a2)?;
        provider_rw.commit()?;

        let revert = ExExNotification::ChainReverted {
            old: Arc::new(Chain::new(
                vec![a1.clone(), a2.clone()],
                Default::default(),
                BTreeMap::new(),
            )),
        };
        let commit = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![b1], Default::default(), BTreeMap::new())),
        };
        let (notifications_tx, notifications_rx) = mpsc::channel(1);
        notifications_tx.send(revert.clone()).await?;

        let mut notifications = ExExNotificationsWithoutHead::new(
            a2.num_hash(),
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(ExExHead { block: a1.num_hash() });

        // The unread, reverted A2 is no longer backfilled before delivering the revert.
        assert_eq!(
            notifications.next().await.transpose()?,
            Some(ExExNotification::ChainReverted {
                old: Arc::new(Chain::new(vec![a1], Default::default(), BTreeMap::new())),
            })
        );

        notifications_tx.send(commit.clone()).await?;
        drop(notifications_tx);
        assert_eq!(notifications.next().await.transpose()?, Some(commit));
        assert_eq!(notifications.next().await.transpose()?, None);

        Ok(())
    }

    /// Inserts a block at height 1 as the node and ExEx head, and returns the head block with a
    /// sibling block at the same height.
    fn same_head_setup() -> eyre::Result<(
        BlockchainProvider<MockNodeTypesWithDB>,
        RecoveredBlock<Block>,
        RecoveredBlock<Block>,
    )> {
        let mut rng = generators::rng();
        let provider_factory = create_test_provider_factory();
        let genesis_hash = init_genesis(&provider_factory)?;
        let provider = BlockchainProvider::new(provider_factory)?;

        let mut block = || {
            let block_params =
                BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() };
            random_block(&mut rng, 1, block_params).try_recover()
        };
        let head_block = block()?;
        let sibling_block = block()?;
        let provider_rw = provider.database_provider_rw()?;
        provider_rw.insert_block(&head_block)?;
        provider_rw.commit()?;

        Ok((provider, head_block, sibling_block))
    }

    /// A queued reorg whose new chain ends at the ExEx head was already applied by the ExEx.
    #[tokio::test]
    async fn exex_notifications_same_head_skips_reorg_to_head() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let (provider, head_block, sibling_block) = same_head_setup()?;
        let head = head_block.num_hash();

        let (notifications_tx, notifications_rx) = mpsc::channel(1);
        notifications_tx
            .send(ExExNotification::ChainReorged {
                old: Arc::new(Chain::new(vec![sibling_block], Default::default(), BTreeMap::new())),
                new: Arc::new(Chain::new(vec![head_block], Default::default(), BTreeMap::new())),
            })
            .await?;
        drop(notifications_tx);

        let mut notifications = ExExNotificationsWithoutHead::new(
            head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(ExExHead { block: head });

        assert_eq!(notifications.next().await.transpose()?, None);

        Ok(())
    }

    /// A reorg whose new chain extends past the ExEx head must be delivered, because the ExEx
    /// does not have the blocks above its head.
    #[tokio::test]
    async fn exex_notifications_same_head_reorg_above_head() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let (provider, head_block, sibling_block) = same_head_setup()?;
        let head = head_block.num_hash();

        let child_block = random_block(
            &mut generators::rng(),
            2,
            BlockParams { parent: Some(head.hash), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let reorg = ExExNotification::ChainReorged {
            old: Arc::new(Chain::new(vec![sibling_block], Default::default(), BTreeMap::new())),
            new: Arc::new(Chain::new(
                vec![head_block, child_block.clone()],
                Default::default(),
                BTreeMap::new(),
            )),
        };
        let (notifications_tx, notifications_rx) = mpsc::channel(1);
        notifications_tx.send(reorg.clone()).await?;
        drop(notifications_tx);

        let mut notifications = ExExNotificationsWithoutHead::new(
            head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(ExExHead { block: head });

        assert_eq!(
            notifications.next().await.transpose()?,
            Some(ExExNotification::ChainCommitted {
                new: Arc::new(Chain::new([child_block], Default::default(), Default::default())),
            })
        );

        Ok(())
    }

    /// After a revert of the ExEx head is forwarded, a commit of the new branch at the height of
    /// the ExEx head must be delivered.
    #[tokio::test]
    async fn exex_notifications_same_head_commit_after_revert() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let (provider, head_block, sibling_block) = same_head_setup()?;
        let head = head_block.num_hash();

        let revert = ExExNotification::ChainReverted {
            old: Arc::new(Chain::new(vec![head_block], Default::default(), BTreeMap::new())),
        };
        let commit = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![sibling_block], Default::default(), BTreeMap::new())),
        };
        let (notifications_tx, notifications_rx) = mpsc::channel(2);
        notifications_tx.send(revert.clone()).await?;
        notifications_tx.send(commit.clone()).await?;
        drop(notifications_tx);

        let mut notifications = ExExNotificationsWithoutHead::new(
            head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(ExExHead { block: head });

        assert_eq!(notifications.next().await.transpose()?, Some(revert));
        assert_eq!(notifications.next().await.transpose()?, Some(commit));
        assert_eq!(notifications.next().await.transpose()?, None);

        Ok(())
    }

    #[tokio::test]
    async fn exex_notifications_same_head_non_canonical() -> eyre::Result<()> {
        let mut rng = generators::rng();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();
        let genesis_hash = init_genesis(&provider_factory)?;
        let genesis_block = provider_factory
            .block(genesis_hash.into())?
            .ok_or_else(|| eyre::eyre!("genesis block not found"))?;

        let provider = BlockchainProvider::new(provider_factory)?;

        let node_head_block = random_block(
            &mut rng,
            genesis_block.number + 1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let node_head = node_head_block.num_hash();
        let provider_rw = provider.database_provider_rw()?;
        provider_rw.insert_block(&node_head_block)?;
        provider_rw.commit()?;
        let node_head_notification = ExExNotification::ChainCommitted {
            new: Arc::new(
                BackfillJobFactory::new(EthEvmConfig::mainnet(), provider.clone())
                    .backfill(node_head.number..=node_head.number)
                    .next()
                    .ok_or_else(|| eyre::eyre!("failed to backfill"))??,
            ),
        };

        let exex_head_block = random_block(
            &mut rng,
            genesis_block.number + 1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        );
        let exex_head = ExExHead { block: exex_head_block.num_hash() };
        let exex_head_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![exex_head_block.clone().try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };
        wal.commit(&exex_head_notification)?;

        let new_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![random_block(
                    &mut rng,
                    node_head.number + 1,
                    BlockParams { parent: Some(node_head.hash), ..Default::default() },
                )
                .try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };

        let (notifications_tx, notifications_rx) = mpsc::channel(1);

        notifications_tx.send(new_notification.clone()).await?;

        let mut notifications = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(exex_head);

        // First notification is the revert of the ExEx head block to get back to the canonical
        // chain
        assert_eq!(
            notifications.next().await.transpose()?,
            Some(exex_head_notification.into_inverted())
        );
        // Second notification is the backfilled block from the canonical chain to get back to the
        // canonical tip
        assert_eq!(notifications.next().await.transpose()?, Some(node_head_notification));
        // Third notification is the actual notification that we sent before
        assert_eq!(notifications.next().await.transpose()?, Some(new_notification));

        Ok(())
    }

    #[tokio::test]
    async fn test_notifications_ahead_of_head() -> eyre::Result<()> {
        reth_tracing::init_test_tracing();
        let mut rng = generators::rng();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();
        let genesis_hash = init_genesis(&provider_factory)?;
        let genesis_block = provider_factory
            .block(genesis_hash.into())?
            .ok_or_else(|| eyre::eyre!("genesis block not found"))?;

        let provider = BlockchainProvider::new(provider_factory)?;

        let exex_head_block = random_block(
            &mut rng,
            genesis_block.number + 1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        );
        let exex_head_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![exex_head_block.clone().try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };
        wal.commit(&exex_head_notification)?;

        let node_head = BlockNumHash { number: genesis_block.number, hash: genesis_hash };
        let exex_head = ExExHead {
            block: BlockNumHash { number: exex_head_block.number, hash: exex_head_block.hash() },
        };

        let new_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![random_block(
                    &mut rng,
                    genesis_block.number + 1,
                    BlockParams { parent: Some(genesis_hash), ..Default::default() },
                )
                .try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };

        let (notifications_tx, notifications_rx) = mpsc::channel(1);

        notifications_tx.send(new_notification.clone()).await?;

        let mut notifications = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(exex_head);

        // First notification is the revert of the ExEx head block to get back to the canonical
        // chain
        assert_eq!(
            notifications.next().await.transpose()?,
            Some(exex_head_notification.into_inverted())
        );

        // Second notification is the actual notification that we sent before
        assert_eq!(notifications.next().await.transpose()?, Some(new_notification));

        Ok(())
    }

    /// Regression test for <https://github.com/paradigmxyz/reth/issues/19665>.
    ///
    /// During backfill, `poll_next` must drain the notification channel so that
    /// the upstream `ExExManager` is never blocked by a full channel. Without
    /// the drain loop the capacity-1 channel stays full for the entire backfill
    /// duration, which stalls the manager's `PollSender` and eventually blocks
    /// all upstream senders once the 1024-entry buffer fills up.
    ///
    /// The key assertion is the `try_send` after the first `poll_next`: it
    /// proves the channel was drained during the backfill poll. Without the
    /// fix this `try_send` fails because the notification is still sitting in
    /// the channel.
    #[tokio::test]
    async fn exex_notifications_backfill_drains_channel() -> eyre::Result<()> {
        let mut rng = generators::rng();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();
        let genesis_hash = init_genesis(&provider_factory)?;
        let genesis_block = provider_factory
            .block(genesis_hash.into())?
            .ok_or_else(|| eyre::eyre!("genesis block not found"))?;

        let provider = BlockchainProvider::new(provider_factory.clone())?;

        // Insert block 1 into the DB so there's something to backfill
        let node_head_block = random_block(
            &mut rng,
            genesis_block.number + 1,
            BlockParams { parent: Some(genesis_hash), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let node_head = node_head_block.num_hash();
        let provider_rw = provider_factory.provider_rw()?;
        provider_rw.insert_block(&node_head_block)?;
        provider_rw.commit()?;

        // ExEx head is at genesis — backfill will run for block 1
        let exex_head =
            ExExHead { block: BlockNumHash { number: genesis_block.number, hash: genesis_hash } };

        // Notification for a block AFTER the backfill range (block 2).
        let post_backfill_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![random_block(
                    &mut rng,
                    node_head.number + 1,
                    BlockParams { parent: Some(node_head.hash), ..Default::default() },
                )
                .try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };

        // Another notification (block 3) used to probe channel capacity.
        let probe_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![random_block(
                    &mut rng,
                    node_head.number + 2,
                    BlockParams { parent: None, ..Default::default() },
                )
                .try_recover()?],
                Default::default(),
                BTreeMap::new(),
            )),
        };

        let (notifications_tx, notifications_rx) = mpsc::channel(1);

        // Fill the capacity-1 channel.
        notifications_tx.send(post_backfill_notification.clone()).await?;

        // Confirm the channel is full — this is the precondition that causes the
        // stall in production: the ExExManager's PollSender would block here.
        assert!(
            notifications_tx.try_send(probe_notification.clone()).is_err(),
            "channel should be full before backfill poll"
        );

        let mut notifications = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        )
        .with_head(exex_head);

        // Poll once — this returns the backfill result for block 1. Crucially,
        // the drain loop in poll_next runs in this same call, consuming the
        // notification from the channel and buffering it.
        let backfill_result = notifications.next().await.transpose()?;
        assert_eq!(
            backfill_result,
            Some(ExExNotification::ChainCommitted {
                new: Arc::new(
                    BackfillJobFactory::new(
                        notifications.evm_config.clone(),
                        notifications.provider.clone()
                    )
                    .backfill(1..=1)
                    .next()
                    .ok_or_eyre("failed to backfill")??
                )
            })
        );

        // KEY ASSERTION: the channel was drained during the backfill poll above.
        // Without the drain loop this try_send fails because the original
        // notification is still occupying the capacity-1 channel.
        assert!(
            notifications_tx.try_send(probe_notification.clone()).is_ok(),
            "channel should have been drained during backfill poll"
        );

        // The first buffered notification (block 2) was drained from the channel
        // during backfill and is delivered now.
        let buffered = notifications.next().await.transpose()?;
        assert_eq!(buffered, Some(post_backfill_notification));

        // The probe notification (block 3) that we just sent is delivered next.
        let probe = notifications.next().await.transpose()?;
        assert_eq!(probe, Some(probe_notification));

        Ok(())
    }

    #[tokio::test]
    async fn rewind_cancels_unread_backfill_before_polling_missing_height() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        let genesis = init_genesis(&factory)?;
        let provider = BlockchainProvider::new(factory)?;
        let temp = tempfile::tempdir()?;
        let wal = Wal::new(temp.path())?;
        let (tx, rx) = mpsc::channel(1);
        let head = BlockNumHash::new(3, alloy_primitives::B256::repeat_byte(3));
        let fork = BlockNumHash::new(0, genesis);
        let mut stream = ExExNotificationsWithHead::new(
            head,
            provider,
            EthEvmConfig::mainnet(),
            rx,
            wal.handle(),
            ExExHead { block: fork },
        );
        stream.pending_check_canonical = false;
        stream.pending_check_backfill = false;
        // This range is deliberately unavailable. Polling it would yield HeaderNotFound.
        stream.backfill_job = Some(
            BackfillJobFactory::new(stream.evm_config.clone(), stream.provider.clone())
                .backfill(1..=3)
                .into_stream(),
        );
        let mut old = RecoveredBlock::<Block>::default();
        old.set_block_number(1);
        old.set_parent_hash(genesis);
        let revert = ExExNotification::ChainReverted {
            old: Arc::new(Chain::new(vec![old], Default::default(), Default::default())),
        };
        tx.send(revert.clone()).await?;
        drop(tx);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await?
            .transpose()?;
        assert_eq!(result, None);
        assert!(stream.backfill_job.is_none());
        assert_eq!(stream.initial_local_head, fork);
        Ok(())
    }

    /// Builds a contiguous segment with a receipt entry for every block.
    fn segment(first: u64, last: u64, parent: B256, tag: u8) -> Arc<Chain> {
        let mut parent = parent;
        let blocks = (first..=last)
            .map(|number| {
                let mut block = RecoveredBlock::<Block>::default();
                block.set_block_number(number);
                block.set_parent_hash(parent);
                block.set_hash(B256::with_last_byte(tag + number as u8));
                parent = block.hash();
                block
            })
            .collect::<Vec<_>>();
        Arc::new(Chain::new(
            blocks,
            ExecutionOutcome {
                first_block: first,
                receipts: vec![vec![]; (last - first + 1) as usize],
                ..Default::default()
            },
            Default::default(),
        ))
    }

    #[test]
    fn rollback_is_projected_onto_applied_prefix() {
        let old = segment(1, 5, B256::ZERO, 0);
        for applied in 0..=5 {
            let mut head =
                if applied == 0 { old.fork_block() } else { old.blocks()[&applied].num_hash() };
            let result = project_notification(
                &mut head,
                ExExNotification::ChainReverted { old: old.clone() },
            );
            if applied == 0 {
                assert!(result.is_none());
            } else {
                let reverted = result.unwrap().reverted_chain().unwrap();
                assert_eq!(reverted.range(), 1..=applied);
                assert_eq!(reverted.execution_outcome().receipts.len(), applied as usize);
            }
            assert_eq!(head, old.fork_block());
        }
        // No old blocks were delivered, but the replacement must still be applied.
        let new = segment(1, 2, B256::ZERO, 10);
        let mut head = old.fork_block();
        assert_eq!(
            project_notification(
                &mut head,
                ExExNotification::ChainReorged { old, new: new.clone() }
            ),
            Some(ExExNotification::ChainCommitted { new: new.clone() })
        );
        assert_eq!(head, new.tip().num_hash());
    }

    #[test]
    fn live_commits_advance_cursor_and_duplicate_prefixes_are_skipped() {
        let chain = segment(1, 5, B256::ZERO, 0);
        let mut head = chain.blocks()[&2].num_hash();
        let result = project_notification(
            &mut head,
            ExExNotification::ChainCommitted { new: chain.clone() },
        )
        .unwrap();
        let committed = result.committed_chain().unwrap();
        assert_eq!(committed.range(), 3..=5);
        assert_eq!(committed.execution_outcome().first_block, 3);
        assert_eq!(committed.execution_outcome().receipts.len(), 3);
        assert_eq!(head, chain.tip().num_hash());
        assert!(project_notification(
            &mut head,
            ExExNotification::ChainCommitted { new: chain.clone() }
        )
        .is_none());
        assert!(project_notification(&mut head, ExExNotification::ChainReverted { old: chain })
            .is_some());
        assert_eq!(head.number, 0);
    }

    #[tokio::test]
    async fn backfill_does_not_grow_to_a_later_fork() -> eyre::Result<()> {
        let (provider, a1, _) = same_head_setup()?;
        let temp = tempfile::tempdir()?;
        let wal = Wal::new(temp.path())?;
        let a2 = segment(2, 2, a1.hash(), 10);
        let old = segment(3, 3, a2.tip().hash(), 20);
        let commit = ExExNotification::ChainCommitted { new: a2 };
        let (tx, rx) = mpsc::channel(2);
        tx.send(commit.clone()).await?;
        tx.send(ExExNotification::ChainReverted { old }).await?;
        drop(tx);
        let mut stream = ExExNotificationsWithHead::new(
            a1.num_hash(),
            provider,
            EthEvmConfig::mainnet(),
            rx,
            wal.handle(),
            ExExHead { block: BlockNumHash::new(0, a1.parent_hash()) },
        );
        assert_eq!(
            stream.next().await.transpose()?.unwrap().committed_chain().unwrap().tip().hash(),
            a1.hash()
        );
        assert_eq!(stream.initial_local_head, a1.num_hash());
        assert_eq!(stream.next().await.transpose()?, Some(commit));
        assert_eq!(stream.next().await.transpose()?, None);
        Ok(())
    }

    #[tokio::test]
    async fn successive_rewinds_discard_buffered_commits_without_a_parent() -> eyre::Result<()> {
        let (provider, a1, _) = same_head_setup()?;
        let temp = tempfile::tempdir()?;
        let wal = Wal::new(temp.path())?;
        let old = segment(2, 3, a1.hash(), 10);
        let replacement = segment(3, 3, old.blocks()[&2].hash(), 20);
        let second = old.blocks()[&2].as_ref().clone();
        let second = Arc::new(Chain::new(
            [second, replacement.tip().clone()],
            Default::default(),
            Default::default(),
        ));
        let final_commit = ExExNotification::ChainCommitted { new: segment(2, 2, a1.hash(), 30) };
        let (tx, rx) = mpsc::channel(4);
        tx.send(ExExNotification::ChainReverted { old: chain_segment(&old, 3, 3) }).await?;
        tx.send(ExExNotification::ChainCommitted { new: replacement }).await?;
        tx.send(ExExNotification::ChainReverted { old: second }).await?;
        tx.send(final_commit.clone()).await?;
        drop(tx);
        let mut stream = ExExNotificationsWithHead::new(
            old.tip().num_hash(),
            provider,
            EthEvmConfig::mainnet(),
            rx,
            wal.handle(),
            ExExHead { block: BlockNumHash::new(0, a1.parent_hash()) },
        );
        assert_eq!(
            stream.next().await.transpose()?.unwrap().committed_chain().unwrap().tip().hash(),
            a1.hash()
        );
        assert_eq!(stream.next().await.transpose()?, Some(final_commit));
        assert_eq!(stream.next().await.transpose()?, None);
        Ok(())
    }

    #[tokio::test]
    async fn missing_backfill_height_waits_for_the_rewind_notification() -> eyre::Result<()> {
        let factory = create_test_provider_factory();
        let genesis = init_genesis(&factory)?;
        let provider = BlockchainProvider::new(factory)?;
        let temp = tempfile::tempdir()?;
        let wal = Wal::new(temp.path())?;
        let (tx, rx) = mpsc::channel(1);
        let old = segment(1, 3, genesis, 10);
        let mut stream = ExExNotificationsWithHead::new(
            old.tip().num_hash(),
            provider,
            EthEvmConfig::mainnet(),
            rx,
            wal.handle(),
            ExExHead { block: old.fork_block() },
        );
        // The provider already exposes the lower head, but the manager has not sent its revert.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures::future::poll_fn(|cx| {
                assert!(stream.poll_next_unpin(cx).is_pending());
                if stream.initial_local_head.number == 0 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await?;
        tx.send(ExExNotification::ChainReverted { old }).await?;
        drop(tx);
        assert_eq!(stream.next().await.transpose()?, None);
        Ok(())
    }

    #[tokio::test]
    async fn backfill_replay_buffer_applies_backpressure_at_capacity() -> eyre::Result<()> {
        let (provider, a1, _) = same_head_setup()?;
        let temp = tempfile::tempdir()?;
        let wal = Wal::new(temp.path())?;
        let a2 = segment(2, 2, a1.hash(), 10);
        let buffered = ExExNotification::ChainCommitted { new: a2.clone() };
        let probe = ExExNotification::ChainCommitted { new: segment(3, 3, a2.tip().hash(), 20) };
        let (tx, rx) = mpsc::channel(1);
        tx.send(probe.clone()).await?;
        let mut stream = ExExNotificationsWithHead::new(
            a1.num_hash(),
            provider,
            EthEvmConfig::mainnet(),
            rx,
            wal.handle(),
            ExExHead { block: BlockNumHash::new(0, a1.parent_hash()) },
        );
        stream.pending_notifications =
            std::iter::repeat_n(buffered.clone(), DEFAULT_EXEX_MANAGER_CAPACITY).collect();
        assert_eq!(
            stream.next().await.transpose()?.unwrap().committed_chain().unwrap().tip().hash(),
            a1.hash()
        );
        assert_eq!(stream.pending_notifications.len(), DEFAULT_EXEX_MANAGER_CAPACITY);
        assert_eq!(tx.capacity(), 0);
        drop(tx);
        assert_eq!(stream.next().await.transpose()?, Some(buffered));
        assert_eq!(stream.next().await.transpose()?, Some(probe));
        assert_eq!(stream.next().await.transpose()?, None);
        Ok(())
    }
}
