use crate::{BackfillJobFactory, ExExNotification, StreamBackfillJob, WalHandle};
use alloy_consensus::BlockHeader;
use alloy_eips::{BlockHashOrNumber, BlockNumHash};
use futures::{Future, Stream, StreamExt};
use reth_ethereum_primitives::EthPrimitives;
use reth_evm::{BlockExecutionError, ConfigureEvm};
use reth_exex_types::ExExHead;
use reth_node_api::NodePrimitives;
use reth_provider::{BlockNumReader, BlockReader, Chain, ProviderError, StateProviderFactory};
use reth_stages_api::ExecutionStageThresholds;
use std::{
    collections::VecDeque,
    fmt::Debug,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::sync::mpsc::Receiver;
use tracing::debug;

/// Maximum time to wait for the reversion following an already-published provider rewind.
const REWIND_NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// The catch-up target, initialized at launch and rebased when a reversion arrives.
    initial_local_head: BlockNumHash,
    provider: P,
    evm_config: E,
    notifications: Receiver<ExExNotification<E::Primitives>>,
    wal_handle: WalHandle<E::Primitives>,
    /// The last head delivered to the ExEx, initialized from its launch checkpoint.
    initial_exex_head: ExExHead,

    /// If true, then we need to check if the ExEx head is on the canonical chain and if not,
    /// revert its head.
    pending_check_canonical: bool,
    /// If true, then we need to check if the ExEx head is behind the node head and if so, backfill
    /// the missing blocks.
    pending_check_backfill: bool,
    /// The backfill job to run before consuming any notifications.
    backfill_job: Option<StreamBackfillJob<E, P, Chain<E::Primitives>>>,
    /// A missing-header error observed after the provider rewound, awaiting its notification.
    pending_backfill_error: Option<(BlockExecutionError, Pin<Box<tokio::time::Sleep>>)>,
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
            pending_backfill_error: None,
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

        // Update the head block hash to the parent hash of the first committed block.
        let committed_chain = notification.committed_chain().unwrap();
        let new_exex_head =
            (committed_chain.first().parent_hash(), committed_chain.first().number() - 1).into();
        debug!(target: "exex::notifications", old_exex_head = ?self.initial_exex_head.block, new_exex_head = ?new_exex_head, "ExEx head updated");
        self.initial_exex_head.block = new_exex_head;

        // Return an inverted notification. See the documentation for
        // `ExExNotification::into_inverted`.
        Ok(Some(notification.into_inverted()))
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

    /// Tracks the head actually delivered, including progress made by backfill.
    fn update_exex_head(&mut self, notification: &ExExNotification<E::Primitives>) {
        if let Some(committed) = notification.committed_chain() {
            self.initial_exex_head.block = committed.tip().num_hash();
        } else if let Some(reverted) = notification.reverted_chain() {
            rewind_to_fork_block(&mut self.initial_exex_head.block, &reverted);
        }
    }

    /// A changed target or an available block proves the missing-header read may be stale.
    fn backfill_error_can_precede_rewind(
        &self,
        error: &BlockExecutionError,
    ) -> Result<bool, ProviderError> {
        let Some(ProviderError::HeaderNotFound(block @ BlockHashOrNumber::Number(_))) =
            error.as_internal().and_then(|error| error.downcast_other::<ProviderError>())
        else {
            return Ok(false)
        };
        Ok(self.provider.block_hash(self.initial_local_head.number)? !=
            Some(self.initial_local_head.hash) ||
            self.provider.block(*block)?.is_some())
    }

    /// Cancels stale backfill and rebuilds its target from the reversion before polling it again.
    /// Only already-delivered blocks need a revert; undelivered buffered events are replaced by
    /// canonical backfill up to the new target.
    fn rebase_backfill(
        &mut self,
        notification: &ExExNotification<E::Primitives>,
    ) -> Option<ExExNotification<E::Primitives>> {
        let old = notification.reverted_chain()?;
        self.backfill_job = None;
        self.pending_backfill_error = None;
        self.pending_notifications.clear();
        self.initial_local_head = notification
            .committed_chain()
            .map_or_else(|| old.fork_block(), |new| new.tip().num_hash());
        self.pending_check_backfill = true;

        let delivered = self.initial_exex_head.block;
        if old.block_number(delivered.hash) != Some(delivered.number) {
            return None
        }
        let old = if old.tip().number() == delivered.number {
            old
        } else {
            let mut prefix = Chain::new(
                old.blocks().range(..=delivered.number).map(|(_, block)| Arc::clone(block)),
                old.execution_outcome_at_block(delivered.number)?,
                old.trie_data()
                    .range(..=delivered.number)
                    .map(|(number, data)| (*number, data.clone()))
                    .collect(),
            );
            for (number, bal) in old.bals().range(..=delivered.number) {
                prefix.insert_bal(*number, Arc::clone(bal));
            }
            Arc::new(prefix)
        };
        self.initial_exex_head.block = old.fork_block();
        Some(ExExNotification::ChainReverted { old })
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

        // 3. If backfill is in progress yield new notifications
        if this.backfill_job.is_some() || this.pending_backfill_error.is_some() {
            debug!(target: "exex::notifications", "Polling backfill job");

            // Drain the notification channel to prevent backpressure from stalling the
            // ExExManager. During backfill, the ExEx is not consuming from the channel,
            // so the capacity-1 channel fills up, which blocks the manager's PollSender,
            // which fills the manager's 1024-entry buffer, which blocks all upstream
            // senders. Notifications for blocks covered by the backfill range are
            // discarded (they'll be re-delivered by the backfill job), while
            // notifications beyond the backfill range are buffered for delivery after the
            // backfill completes.
            let mut notifications_closed = false;
            loop {
                let notification = match this.notifications.poll_recv(cx) {
                    Poll::Ready(Some(notification)) => notification,
                    Poll::Ready(None) => {
                        notifications_closed = true;
                        break
                    }
                    Poll::Pending => break,
                };
                if notification.reverted_chain().is_some() {
                    if let Some(reverted) = this.rebase_backfill(&notification) {
                        return Poll::Ready(Some(Ok(reverted)))
                    }
                    cx.waker().wake_by_ref();
                    return Poll::Pending
                }
                if let Some(committed) = notification.committed_chain() &&
                    committed.tip().number() <= this.initial_local_head.number
                {
                    // Covered by backfill range, safe to discard
                    continue;
                }
                // Beyond the backfill range — buffer for delivery after backfill
                this.pending_notifications.push_back(notification);
            }

            if let Some((error, mut deadline)) = this.pending_backfill_error.take() {
                if notifications_closed || deadline.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Some(Err(error.into())))
                }
                this.pending_backfill_error = Some((error, deadline));
                return Poll::Pending
            }
            if let Some(backfill_job) = &mut this.backfill_job {
                match ready!(backfill_job.poll_next_unpin(cx)) {
                    Some(Ok(chain)) => {
                        debug!(target: "exex::notifications", range = ?chain.range(), "Backfill job returned a chain");
                        this.initial_exex_head.block = chain.tip().num_hash();
                        return Poll::Ready(Some(Ok(ExExNotification::ChainCommitted {
                            new: Arc::new(chain),
                        })))
                    }
                    Some(Err(error)) => {
                        // Canonical state is published before the event is delivered. A missing
                        // header after the target was reorged out can precede its reversion.
                        if !notifications_closed &&
                            this.backfill_error_can_precede_rewind(&error)?
                        {
                            debug!(target: "exex::notifications", %error, "Waiting for published rewind notification");
                            this.backfill_job = None;
                            this.pending_backfill_error = Some((
                                error,
                                Box::pin(tokio::time::sleep(REWIND_NOTIFICATION_TIMEOUT)),
                            ));
                            cx.waker().wake_by_ref();
                            return Poll::Pending
                        }
                        return Poll::Ready(Some(Err(error.into())))
                    }
                    None => {}
                }
            }

            // Backfill job is done, remove it
            this.backfill_job = None;
        }

        // 4. Deliver any notifications that were buffered during backfill
        if let Some(notification) = this.pending_notifications.pop_front() {
            this.update_exex_head(&notification);
            return Poll::Ready(Some(Ok(notification)))
        }

        // 5. Otherwise advance the regular event stream
        loop {
            let Some(notification) = ready!(this.notifications.poll_recv(cx)) else {
                return Poll::Ready(None)
            };

            // 6. Skip notifications the ExEx already has.
            if let Some(committed) = notification.committed_chain() {
                let exex_head = this.initial_exex_head.block;
                let processed = if notification.reverted_chain().is_some() {
                    // A reorg may unwind blocks the ExEx processed, so skip it only if its new
                    // chain ends at the ExEx head.
                    committed.tip().num_hash() == exex_head
                } else {
                    // Inclusive check because we should start with `exex.head + 1`.
                    exex_head.number >= committed.tip().number()
                };
                if processed {
                    continue
                }
            }
            this.update_exex_head(&notification);

            return Poll::Ready(Some(Ok(notification)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Wal;
    use alloy_consensus::Header;
    use alloy_eips::BlockNumHash;
    use alloy_primitives::Bytes;
    use eyre::OptionExt;
    use futures::StreamExt;
    use reth_chain_state::CanonicalInMemoryStateWriter;
    use reth_chainspec::MAINNET;
    use reth_db_common::init::init_genesis;
    use reth_ethereum_primitives::Block;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_primitives_traits::{Block as _, RecoveredBlock};
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_in_memory_state_writer,
            MockEthProvider, MockNodeTypesWithDB,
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

        // Cancel A2's backfill before reading it. Only the already-delivered A1 is reverted.
        let Some(ExExNotification::ChainReverted { old }) =
            notifications.next().await.transpose()?
        else {
            panic!("expected the revert of A1")
        };
        assert_eq!(old.first().num_hash(), a1.num_hash());
        assert_eq!(old.tip().num_hash(), a1.num_hash());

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
                vec![head_block, child_block],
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

        assert_eq!(notifications.next().await.transpose()?, Some(reorg));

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
    async fn rewind_rebases_backfill_and_keeps_replacement_commits_below_the_old_target(
    ) -> eyre::Result<()> {
        for (partial_backfill, delayed_notification) in
            [(false, false), (true, false), (false, true)]
        {
            let temp_dir = tempfile::tempdir()?;
            let wal = Wal::new(temp_dir.path())?;
            let factory = create_test_provider_factory();
            let genesis = init_genesis(&factory)?;
            let provider = BlockchainProvider::new(factory.clone())?;
            let mut parent = genesis;
            let mut rng = generators::rng();
            let blocks = (1..=11)
                .map(|number| {
                    let block = random_block(
                        &mut rng,
                        number,
                        BlockParams {
                            parent: Some(parent),
                            tx_count: Some(0),
                            ..Default::default()
                        },
                    )
                    .try_recover()
                    .unwrap();
                    parent = block.hash();
                    block
                })
                .collect::<Vec<_>>();
            let rw = factory.provider_rw()?;
            for block in &blocks[..5] {
                rw.insert_block(block)?;
            }
            rw.commit()?;
            let (tx, rx) = mpsc::channel(8);
            let mut notifications = ExExNotificationsWithoutHead::new(
                blocks[9].num_hash(),
                provider,
                EthEvmConfig::mainnet(),
                rx,
                wal.handle(),
            )
            .with_head(ExExHead { block: BlockNumHash::new(0, genesis) })
            .with_backfill_thresholds(ExecutionStageThresholds {
                max_blocks: Some(2),
                ..Default::default()
            });
            if delayed_notification {
                for tip in [2, 4] {
                    let Some(ExExNotification::ChainCommitted { new }) =
                        notifications.next().await.transpose()?
                    else {
                        panic!("expected retained backfill prefix")
                    };
                    assert_eq!(new.tip().number(), tip);
                }
                // The provider already ends at 5, but no rewind event has arrived yet.
                futures::future::poll_fn(|cx| {
                    assert!(notifications.poll_next_unpin(cx).is_pending());
                    if notifications.pending_backfill_error.is_some() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            }
            let retained = if partial_backfill {
                // Queue a stale commit above the old target before the first backfill batch.
                tx.send(ExExNotification::ChainCommitted {
                    new: Arc::new(Chain::new(
                        [blocks[10].clone()],
                        Default::default(),
                        BTreeMap::new(),
                    )),
                })
                .await?;
                let Some(ExExNotification::ChainCommitted { new }) =
                    notifications.next().await.transpose()?
                else {
                    panic!("expected initial backfill")
                };
                assert_eq!(new.tip().number(), 2);
                &blocks[0]
            } else {
                &blocks[4]
            };
            let removed = blocks
                .iter()
                .filter(|block| {
                    block.number() > retained.number() && (partial_backfill || block.number() <= 10)
                })
                .cloned()
                .collect::<Vec<_>>();
            tx.send(ExExNotification::ChainReverted {
                old: Arc::new(Chain::new(removed, Default::default(), BTreeMap::new())),
            })
            .await?;
            if partial_backfill {
                let Some(ExExNotification::ChainReverted { old }) =
                    notifications.next().await.transpose()?
                else {
                    panic!("expected delivered prefix revert")
                };
                assert_eq!(old.len(), 1);
                assert_eq!(old.tip().num_hash(), blocks[1].num_hash());
            } else if delayed_notification {
                // The failed 5..=6 batch was never delivered; backfill resumes from delivered 4.
                let Some(ExExNotification::ChainCommitted { new }) =
                    notifications.next().await.transpose()?
                else {
                    panic!("expected retained final backfill block")
                };
                assert_eq!(new.first().number(), 5);
                assert_eq!(new.tip().number(), 5);
            } else {
                // Only blocks 1..=5 exist in the provider: polling the original job through 10
                // fails.
                for tip in [2, 4, 5] {
                    let Some(ExExNotification::ChainCommitted { new }) =
                        notifications.next().await.transpose()?
                    else {
                        panic!("expected rebased backfill")
                    };
                    assert_eq!(new.tip().number(), tip);
                }
            }
            let replacement = random_block(
                &mut rng,
                retained.number() + 1,
                BlockParams {
                    parent: Some(retained.hash()),
                    tx_count: Some(0),
                    ..Default::default()
                },
            )
            .try_recover()?;
            let committed = ExExNotification::ChainCommitted {
                new: Arc::new(Chain::new([replacement], Default::default(), BTreeMap::new())),
            };
            tx.send(committed.clone()).await?;
            drop(tx);
            assert_eq!(notifications.next().await.transpose()?, Some(committed));
            assert_eq!(notifications.next().await.transpose()?, None);
        }
        Ok(())
    }

    #[tokio::test]
    async fn reorg_during_backfill_rebases_to_the_committed_tip() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::new(temp_dir.path())?;
        let factory = create_test_provider_factory();
        let genesis = init_genesis(&factory)?;
        let provider = BlockchainProvider::new(factory)?;
        let mut rng = generators::rng();
        let mut sibling = || {
            random_block(
                &mut rng,
                1,
                BlockParams { parent: Some(genesis), tx_count: Some(0), ..Default::default() },
            )
            .try_recover()
        };
        let a1 = sibling()?;
        let b1 = sibling()?;
        let a2 = random_block(
            &mut generators::rng(),
            2,
            BlockParams { parent: Some(a1.hash()), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let node_head = a2.num_hash();
        let rw = provider.database_provider_rw()?;
        rw.insert_block(&b1)?;
        rw.commit()?;
        let (tx, rx) = mpsc::channel(1);
        tx.send(ExExNotification::ChainReorged {
            old: Arc::new(Chain::new([a1, a2], Default::default(), BTreeMap::new())),
            new: Arc::new(Chain::new([b1.clone()], Default::default(), BTreeMap::new())),
        })
        .await?;
        drop(tx);
        let mut notifications = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            rx,
            wal.handle(),
        )
        .with_head(ExExHead { block: BlockNumHash::new(0, genesis) });
        let Some(ExExNotification::ChainCommitted { new }) =
            notifications.next().await.transpose()?
        else {
            panic!("expected replacement backfill")
        };
        assert_eq!(new.tip().num_hash(), b1.num_hash());
        assert_eq!(notifications.next().await.transpose()?, None);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn rewind_error_wait_is_bounded_and_preserves_missing_history_errors() -> eyre::Result<()>
    {
        for mode in ["timeout", "closed", "replacement head", "missing history", "recovered block"]
        {
            let temp_dir = tempfile::tempdir()?;
            let wal = Wal::new(temp_dir.path())?;
            let provider = MockEthProvider::default().with_genesis_block();
            let genesis = provider.chain_spec.genesis_hash();
            let target = random_block(
                &mut generators::rng(),
                3,
                BlockParams { parent: Some(genesis), tx_count: Some(0), ..Default::default() },
            )
            .try_recover()?;
            if matches!(mode, "missing history" | "recovered block") {
                // The canonical tip is still above the missing header: this is not a rewind.
                provider.add_block(target.hash(), target.sealed_block().clone().into_block());
            }
            if mode == "replacement head" {
                let mut replacement = target.sealed_block().clone().into_block();
                replacement.header.extra_data = Bytes::from_static(b"replacement");
                let replacement = replacement.seal_slow();
                provider.add_block(replacement.hash(), replacement.into_block());
            }
            let (sender, receiver) = mpsc::channel(1);
            let mut notifications = ExExNotificationsWithoutHead::new(
                target.num_hash(),
                provider,
                EthEvmConfig::mainnet(),
                receiver,
                wal.handle(),
            )
            .with_head(ExExHead { block: BlockNumHash::new(0, genesis) });
            if mode == "recovered block" {
                let recovered = random_block(
                    &mut generators::rng(),
                    1,
                    BlockParams { parent: Some(genesis), tx_count: Some(0), ..Default::default() },
                )
                .try_recover()?;
                notifications
                    .provider
                    .add_block(recovered.hash(), recovered.sealed_block().clone().into_block());
                // A rewind followed by readoption may already have restored the target hash.
                assert!(notifications.backfill_error_can_precede_rewind(
                    &BlockExecutionError::other(ProviderError::HeaderNotFound(1.into()),)
                )?);
                assert!(!notifications.backfill_error_can_precede_rewind(
                    &BlockExecutionError::other(ProviderError::UnsupportedProvider,)
                )?);
                continue
            }
            if mode != "missing history" {
                futures::future::poll_fn(|cx| {
                    assert!(notifications.poll_next_unpin(cx).is_pending());
                    if notifications.pending_backfill_error.is_some() {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            }
            if matches!(mode, "closed" | "replacement head") {
                drop(sender);
            } else if mode == "timeout" {
                tokio::time::advance(REWIND_NOTIFICATION_TIMEOUT).await;
            }
            let error = notifications.next().await.unwrap().unwrap_err();
            assert!(matches!(
                error.downcast_ref::<BlockExecutionError>()
                    .and_then(BlockExecutionError::as_internal)
                    .and_then(|error| error.downcast_other::<ProviderError>()),
                Some(ProviderError::HeaderNotFound(block)) if *block == 1.into()
            ));
            assert!(notifications.pending_backfill_error.is_none());
        }
        Ok(())
    }
}
