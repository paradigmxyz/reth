use crate::{
    BackfillJobFactory, ExExEvent, ExExNotification, RevertReceipt, StreamBackfillJob, WalHandle,
};
use alloy_consensus::BlockHeader;
use alloy_eips::{BlockHashOrNumber, BlockNumHash};
use futures::{Stream, StreamExt};
use reth_ethereum_primitives::EthPrimitives;
use reth_evm::{BlockExecutionError, ConfigureEvm};
use reth_exex_types::ExExHead;
use reth_node_api::NodePrimitives;
use reth_provider::{
    errors::provider::ConsistentViewError, BlockNumReader, BlockReader, Chain, ProviderError,
    ProviderResult, StateProviderFactory,
};
use reth_stages_api::ExecutionStageThresholds;
use std::{
    collections::VecDeque,
    fmt::Debug,
    future::Future,
    mem,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::{
    sync::mpsc::{Receiver, UnboundedSender},
    time::Sleep,
};
use tracing::debug;

// Maximum time to wait for the notification of a reorg the provider already reflects.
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

    /// Makes the stream send [`ExExEvent::RevertReceived`] to the manager over `events`, the
    /// channel the `ExEx` sends its [`ExExEvent`]s on.
    pub(crate) fn with_revert_receipts(mut self, events: UnboundedSender<ExExEvent>) -> Self {
        if let ExExNotificationsInner::WithoutHead(notifications) = &mut self.inner {
            notifications.notifications.revert_receipts = Some(events);
        }
        self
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
            ExExNotificationsInner::WithHead(mut n) => {
                n.drop_pending_notifications();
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
            ExExNotificationsInner::WithHead(mut notifications) => {
                notifications.drop_pending_notifications();
                ExExNotificationsWithoutHead {
                    node_head: notifications.initial_local_head,
                    provider: notifications.provider,
                    evm_config: notifications.evm_config,
                    notifications: notifications.notifications,
                    wal_handle: notifications.wal_handle,
                }
            }
            ExExNotificationsInner::Invalid => unreachable!(),
        });
    }

    fn set_with_head(&mut self, exex_head: ExExHead) {
        let current = std::mem::replace(&mut self.inner, ExExNotificationsInner::Invalid);
        self.inner = ExExNotificationsInner::WithHead(match current {
            ExExNotificationsInner::WithoutHead(notifications) => {
                Box::new(notifications.with_head(exex_head))
            }
            ExExNotificationsInner::WithHead(mut notifications) => {
                notifications.drop_pending_notifications();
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
    notifications: ManagerNotifications<E::Primitives>,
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
        Self {
            node_head,
            provider,
            evm_config,
            notifications: ManagerNotifications { receiver: notifications, revert_receipts: None },
            wal_handle,
        }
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
        let notifications = &mut self.get_mut().notifications;
        let notification = ready!(notifications.poll_recv(cx));
        if let Some(notification) = &notification {
            notifications.acknowledge(notification);
        }
        Poll::Ready(notification)
    }
}

/// A stream of [`ExExNotification`]s. The stream will only emit notifications for blocks that are
/// committed or reverted after the given head. The head is the ExEx's latest view of the host
/// chain. It moves with every notification the stream emits, and the stream also skips a
/// notification that reverts blocks if the head has none of them and already reflects the chain
/// the notification leaves.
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
    /// The backfill target: the node's local head at launch, moved by reorgs of it during
    /// backfill.
    initial_local_head: BlockNumHash,
    provider: P,
    evm_config: E,
    notifications: ManagerNotifications<E::Primitives>,
    wal_handle: WalHandle<E::Primitives>,
    /// The ExEx head: the head it was launched with, moved by every notification the stream
    /// yields to the ExEx.
    exex_head: ExExHead,

    /// If true, then we need to check if the ExEx head is on the canonical chain and if not,
    /// revert its head.
    pending_check_canonical: bool,
    // The catch-up to run before consuming any notifications.
    backfill: BackfillState<E, P>,
    /// Custom thresholds for the backfill job, if set.
    backfill_thresholds: Option<ExecutionStageThresholds>,
    /// Notifications that arrived during backfill and need to be delivered after it completes:
    /// everything from the first notification that the backfill range doesn't cover.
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
        notifications: ManagerNotifications<E::Primitives>,
        wal_handle: WalHandle<E::Primitives>,
        exex_head: ExExHead,
    ) -> Self {
        Self {
            initial_local_head: node_head,
            provider,
            evm_config,
            notifications,
            wal_handle,
            exex_head,
            pending_check_canonical: true,
            backfill: BackfillState::Check,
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

    /// Drops the notifications buffered during backfill, acknowledging them to the manager.
    ///
    /// Called when the stream is reconfigured or its backfill is rebased, which supersede them.
    fn drop_pending_notifications(&mut self) {
        for notification in self.pending_notifications.drain(..) {
            self.notifications.acknowledge(&notification);
        }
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
        if self.provider.is_known(self.exex_head.block.hash)? &&
            self.exex_head.block.number <= self.initial_local_head.number
        {
            // we have the targeted block and that block is below the current head
            debug!(target: "exex::notifications", "ExEx head is on the canonical chain");
            return Ok(None)
        }

        // If the head block is not found in the database, it means we're not on the canonical
        // chain.

        // Get the committed notification for the head block from the WAL.
        let Some(notification) =
            self.wal_handle.get_committed_notification_by_block_hash(&self.exex_head.block.hash)?
        else {
            // it's possible that the exex head is further ahead
            if self.exex_head.block.number > self.initial_local_head.number {
                debug!(target: "exex::notifications", "ExEx head is ahead of the canonical chain");
                return Ok(None);
            }

            return Err(eyre::eyre!(
                "Could not find notification for block hash {:?} in the WAL",
                self.exex_head.block.hash
            ))
        };

        // Update the head block hash to the parent hash of the first committed block.
        let committed_chain = notification.committed_chain().unwrap();
        let new_exex_head =
            (committed_chain.first().parent_hash(), committed_chain.first().number() - 1).into();
        debug!(target: "exex::notifications", old_exex_head = ?self.exex_head.block, new_exex_head = ?new_exex_head, "ExEx head updated");
        self.exex_head.block = new_exex_head;

        // Return an inverted notification. See the documentation for
        // `ExExNotification::into_inverted`.
        Ok(Some(notification.into_inverted()))
    }

    /// Compares the backfill target against the ExEx head, and backfills if needed.
    ///
    /// CAUTION: This method assumes that the ExEx head is <= the node head, and that it's on the
    /// canonical chain. If a provider reorg removes it, the backfilled blocks won't extend it.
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
        match self.exex_head.block.number.cmp(&self.initial_local_head.number) {
            std::cmp::Ordering::Less => {
                // ExEx is behind the node head, start backfill
                debug!(target: "exex::notifications", "ExEx is behind the node head and on the canonical chain, starting backfill");
                let backfill = backfill_job_factory
                    .backfill(self.exex_head.block.number + 1..=self.initial_local_head.number)
                    .into_stream();
                self.backfill = BackfillState::Running(Box::new(backfill));
            }
            std::cmp::Ordering::Equal => {
                debug!(target: "exex::notifications", "ExEx is at the node head");
                self.backfill = BackfillState::Done;
            }
            std::cmp::Ordering::Greater => {
                debug!(target: "exex::notifications", "ExEx is ahead of the node head");
                self.backfill = BackfillState::Done;
            }
        };

        Ok(())
    }

    /// Returns whether the ExEx needs `notification`, and if so, moves the ExEx head to where the
    /// notification leaves it, because the stream yields it.
    ///
    /// The ExEx doesn't need a commit that ends at or below its head. It doesn't need a
    /// notification that reverts blocks if it has none of the reverted blocks and the chain the
    /// notification leaves ends at or below its head, as when an ExEx restores a checkpoint past
    /// a queued reorg. Unless the notification's own chain proves that, the canonical chain has
    /// to; otherwise the ExEx gets the notification. All provider reads happen before the head
    /// moves, so an error leaves it unchanged.
    fn advance_exex_head(
        &mut self,
        notification: &ExExNotification<E::Primitives>,
    ) -> ProviderResult<bool> {
        let head = self.exex_head.block;
        let committed = notification.committed_chain();
        let Some(reverted) = notification.reverted_chain() else {
            let Some(committed) = committed else { return Ok(false) };
            // Inclusive check because we should start with `exex.head + 1`.
            if head.number >= committed.tip().number() {
                return Ok(false)
            }
            self.exex_head.block = committed.tip().num_hash();
            return Ok(true)
        };
        let tip = committed.as_ref().map_or_else(|| reverted.fork_block(), |c| c.tip().num_hash());

        // The ExEx is on the new branch, which forks off below every reverted block.
        if let Some(committed) = &committed &&
            committed.block_number(head.hash).is_some()
        {
            if head == tip {
                return Ok(false)
            }
            self.exex_head.block = tip;
            return Ok(true)
        }

        let is_canonical = |block: BlockNumHash| -> ProviderResult<bool> {
            Ok(self.provider.block_hash(block.number)? == Some(block.hash))
        };
        // The reverted blocks form one chain, so the ExEx has none of them if it can't have the
        // first: it is above the head, or the head is canonical and the first is not.
        let first_reverted = reverted.first().num_hash();
        let has_reverted_blocks = first_reverted.number <= head.number &&
            !(is_canonical(head)? && !is_canonical(first_reverted)?);
        // A canonical tip at or below the head is on the head's chain whenever the head is
        // canonical. Otherwise the reverted blocks are above the head, which the ExEx can't have.
        if !has_reverted_blocks && tip.number <= head.number && is_canonical(tip)? {
            return Ok(false)
        }

        if committed.is_some() || has_reverted_blocks {
            self.exex_head.block = tip;
        }
        Ok(true)
    }

    // Restarts the backfill towards the chain `reversion` leaves, superseding the queued
    // notifications. Returns the revert of the reverted blocks the ExEx already received.
    fn rebase_backfill(
        &mut self,
        reversion: ExExNotification<E::Primitives>,
    ) -> Option<ExExNotification<E::Primitives>> {
        debug!(target: "exex::notifications", target = ?self.initial_local_head, "Rebasing backfill on a reorg of its target");
        self.notifications.acknowledge(&reversion);
        self.drop_pending_notifications();
        self.backfill = BackfillState::Check;
        let mut old = reversion.reverted_chain()?;
        self.initial_local_head = reversion
            .committed_chain()
            .map_or_else(|| old.fork_block(), |new| new.tip().num_hash());

        // The ExEx has reverted blocks only if its head is one of them, and only the ones up to it.
        let head = self.exex_head.block;
        old.block_number(head.hash)?;
        if head.number < old.tip().number() {
            old = Arc::new(Arc::unwrap_or_clone(old).split_at(head.number + 1).0?);
        }
        self.exex_head.block = old.fork_block();
        Some(ExExNotification::ChainReverted { old })
    }

    // Returns whether backfill `error` can come from reading the provider after a reorg whose
    // notification is still queued: a missing header while the target or the header was reorged.
    fn may_precede_rewind(&self, error: &BlockExecutionError) -> ProviderResult<bool> {
        let Some(ProviderError::HeaderNotFound(BlockHashOrNumber::Number(number))) =
            error.as_internal().and_then(|error| error.downcast_other::<ProviderError>())
        else {
            return Ok(false)
        };
        let target = self.initial_local_head;
        Ok(self.provider.block_hash(target.number)? != Some(target.hash) ||
            self.provider.block_hash(*number)?.is_some())
    }

    // Drops the backfill job and waits for the reorg notification explaining `error`, which
    // is returned if none arrives in [`REWIND_NOTIFICATION_TIMEOUT`].
    fn await_rewind(&mut self, error: BlockExecutionError) {
        debug!(target: "exex::notifications", %error, "Waiting for the reorg notification");
        self.backfill = BackfillState::AwaitingRewind {
            error,
            deadline: Box::pin(tokio::time::sleep(REWIND_NOTIFICATION_TIMEOUT)),
        };
    }

    // Polls the backfill job, or the wait for the reorg that explains its error. Ready with
    // `None` once the catch-up is done, so buffered notifications can be delivered.
    fn poll_backfill(
        &mut self,
        cx: &mut Context<'_>,
        closed: bool,
    ) -> Poll<Option<eyre::Result<ExExNotification<E::Primitives>>>> {
        loop {
            match mem::replace(&mut self.backfill, BackfillState::Done) {
                BackfillState::Running(mut job) => {
                    let polled = job.poll_next_unpin(cx);
                    self.backfill = BackfillState::Running(job);
                    match ready!(polled) {
                        Some(Ok(chain)) if self.extends_exex_head(&chain) => {
                            debug!(target: "exex::notifications", range = ?chain.range(), "Backfill job returned a chain");
                            self.exex_head.block = chain.tip().num_hash();
                            let new = Arc::new(chain);
                            return Poll::Ready(Some(Ok(ExExNotification::ChainCommitted { new })))
                        }
                        // A provider reorg during backfill can return blocks of the new branch.
                        Some(Ok(_)) => {
                            self.await_rewind(BlockExecutionError::other(ProviderError::from(
                                ConsistentViewError::Reorged { block: self.exex_head.block.hash },
                            )))
                        }
                        Some(Err(error)) if self.may_precede_rewind(&error)? => {
                            self.await_rewind(error)
                        }
                        Some(Err(error)) => return Poll::Ready(Some(Err(error.into()))),
                        None => self.backfill = BackfillState::Done,
                    }
                }
                BackfillState::AwaitingRewind { error, mut deadline } => {
                    if !closed && deadline.as_mut().poll(cx).is_pending() {
                        self.backfill = BackfillState::AwaitingRewind { error, deadline };
                        return Poll::Pending
                    }
                    // A timeout retries the catch-up, while a closed channel can't deliver the
                    // reorg anymore, so the stream ends after the error.
                    if closed {
                        self.drop_pending_notifications();
                    } else {
                        self.backfill = BackfillState::Check;
                    }
                    return Poll::Ready(Some(Err(error.into())))
                }
                state @ (BackfillState::Check | BackfillState::Done) => {
                    self.backfill = state;
                    return Poll::Ready(None)
                }
            }
        }
    }

    // Returns whether the backfilled `chain` extends the ExEx head block by block.
    fn extends_exex_head(&self, chain: &Chain<E::Primitives>) -> bool {
        chain
            .blocks_iter()
            .try_fold(self.exex_head.block, |parent, block| {
                (block.parent_hash() == parent.hash &&
                    block.number().checked_sub(1) == Some(parent.number))
                .then(|| block.num_hash())
            })
            .is_some()
    }
}

// The catch-up progress of an [`ExExNotificationsWithHead`] stream.
#[derive(Debug)]
enum BackfillState<E, P>
where
    E: ConfigureEvm,
{
    // The ExEx head must be compared against the backfill target.
    Check,
    // Backfilling the blocks up to the target.
    Running(Box<StreamBackfillJob<E, P, Chain<E::Primitives>>>),
    // Backfill failed on provider data a queued reorg can explain, and waits for it until the
    // deadline.
    AwaitingRewind { error: BlockExecutionError, deadline: Pin<Box<Sleep>> },
    // The ExEx caught up with the target.
    Done,
}

/// Receives the notifications that the [`ExExManager`](crate::ExExManager) sends to one `ExEx`.
#[derive(Debug)]
struct ManagerNotifications<N: NodePrimitives> {
    receiver: Receiver<ExExNotification<N>>,
    /// The `ExEx`'s event channel to the manager, if the manager tracks revert receipts.
    revert_receipts: Option<UnboundedSender<ExExEvent>>,
}

impl<N: NodePrimitives> ManagerNotifications<N> {
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<ExExNotification<N>>> {
        self.receiver.poll_recv(cx)
    }

    /// Sends [`ExExEvent::RevertReceived`] if `notification` reverts blocks.
    ///
    /// Must be called once for every received notification, when the stream yields it to the
    /// `ExEx`, skips it or drops it, so that the receipt precedes the `ExEx`'s next events.
    fn acknowledge(&self, notification: &ExExNotification<N>) {
        if let Some(events) = &self.revert_receipts &&
            notification.reverted_chain().is_some() &&
            events.send(ExExEvent::RevertReceived(RevertReceipt(()))).is_err()
        {
            debug!(target: "exex::notifications", "ExEx manager is gone, revert receipt not sent");
        }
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

        // 2. Check whether we need to trigger backfill sync, again after a rebase or a timeout
        if matches!(this.backfill, BackfillState::Check) {
            this.check_backfill()?;
        }

        // 3. If backfill is in progress yield new notifications
        if matches!(this.backfill, BackfillState::Running(_) | BackfillState::AwaitingRewind { .. })
        {
            debug!(target: "exex::notifications", "Polling backfill job");

            // Drain the notification channel to prevent backpressure from stalling the
            // ExExManager. During backfill, the ExEx is not consuming from the channel,
            // so the capacity-1 channel fills up, which blocks the manager's PollSender,
            // which fills the manager's 1024-entry buffer, which blocks all upstream
            // senders. Notifications for blocks covered by the backfill range are
            // discarded (they'll be re-delivered by the backfill job), while
            // notifications beyond the backfill range are buffered for delivery after the
            // backfill completes.
            let closed = loop {
                let notification = match this.notifications.poll_recv(cx) {
                    Poll::Ready(Some(notification)) => notification,
                    Poll::Ready(None) => break true,
                    Poll::Pending => break false,
                };
                // A reorg of the target makes the backfill stale, even if the target was readopted
                // since, and can explain a pending provider error.
                if notification
                    .reverted_chain()
                    .is_some_and(|old| old.block_number(this.initial_local_head.hash).is_some())
                {
                    if let Some(reverted) = this.rebase_backfill(notification) {
                        return Poll::Ready(Some(Ok(reverted)))
                    }
                    cx.waker().wake_by_ref();
                    return Poll::Pending
                }
                // Always buffer revert-containing notifications (ChainReverted,
                // ChainReorged) because the backfill job only re-delivers
                // ChainCommitted from the database. Discarding a reorg here would
                // leave the ExEx unaware of the fork switch.
                if notification.reverted_chain().is_some() {
                    this.pending_notifications.push_back(notification);
                    continue;
                }
                // Covered by backfill range, safe to discard, but only until the first buffered
                // notification: commits after a buffered revert are on the new branch, which the
                // backfill doesn't cover.
                if this.pending_notifications.is_empty() &&
                    let Some(committed) = notification.committed_chain() &&
                    committed.tip().number() <= this.initial_local_head.number
                {
                    continue;
                }
                // Beyond the backfill range — buffer for delivery after backfill
                this.pending_notifications.push_back(notification);
            };

            if let Some(item) = ready!(this.poll_backfill(cx, closed)) {
                return Poll::Ready(Some(item))
            }
        }

        // 4. Deliver the notifications buffered during backfill, then the regular event stream,
        //    skipping the ones the ExEx already has.
        loop {
            let notification = match this.pending_notifications.pop_front() {
                Some(notification) => notification,
                None => match ready!(this.notifications.poll_recv(cx)) {
                    Some(notification) => notification,
                    None => return Poll::Ready(None),
                },
            };

            let needed = match this.advance_exex_head(&notification) {
                Ok(needed) => needed,
                Err(err) => {
                    // Keep the notification, so that the next poll retries it.
                    this.pending_notifications.push_front(notification);
                    return Poll::Ready(Some(Err(err.into())))
                }
            };
            this.notifications.acknowledge(&notification);
            if needed {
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
    use futures::{StreamExt, TryStreamExt};
    use rand::Rng;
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
        BlockWriter, Chain, DBProvider, DatabaseProviderFactory, ExecutionOutcome,
    };
    use reth_testing_utils::generators::{self, random_block, BlockParams};
    use std::{borrow::Borrow, collections::BTreeMap};
    use tempfile::TempDir;
    use tokio::{sync::mpsc, time::Instant};

    type MockStream = ExExNotificationsWithHead<MockEthProvider, EthEvmConfig>;

    // Returns `len` empty blocks chained on top of `parent`.
    fn branch(
        rng: &mut impl Rng,
        mut parent: BlockNumHash,
        len: u64,
    ) -> eyre::Result<Vec<RecoveredBlock<Block>>> {
        let mut blocks = Vec::new();
        for _ in 0..len {
            let child = block(rng, parent.number + 1, parent.hash)?;
            parent = child.num_hash();
            blocks.push(child);
        }
        Ok(blocks)
    }

    // Returns the hashes of `blocks`.
    fn hashes<'a, B: Borrow<RecoveredBlock<Block>> + 'a>(
        blocks: impl IntoIterator<Item = &'a B>,
    ) -> Vec<B256> {
        blocks.into_iter().map(|block| block.borrow().hash()).collect()
    }

    // Returns a stream over a mock provider with `blocks` that backfills from `exex_head` to
    // `node_head`, with the sender of its notifications and its WAL directory.
    fn mock_stream(
        blocks: &[RecoveredBlock<Block>],
        node_head: BlockNumHash,
        exex_head: BlockNumHash,
    ) -> eyre::Result<(MockStream, mpsc::Sender<ExExNotification>, TempDir)> {
        let provider = MockEthProvider::default().with_genesis_block();
        replace_blocks(&provider, &[], blocks);
        let temp_dir = tempfile::tempdir()?;
        let (notifications_tx, notifications_rx) = mpsc::channel(1);
        let stream = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            Wal::new(temp_dir.path())?.handle(),
        )
        .with_head(ExExHead { block: exex_head });
        Ok((stream, notifications_tx, temp_dir))
    }

    // Replaces the `removed` blocks of `provider` with the `added` ones.
    fn replace_blocks(
        provider: &MockEthProvider,
        removed: &[RecoveredBlock<Block>],
        added: &[RecoveredBlock<Block>],
    ) {
        for block in removed {
            provider.blocks.lock().remove(&block.hash());
            provider.headers.lock().remove(&block.hash());
        }
        provider.extend_blocks(added.iter().map(|block| (block.hash(), block.clone_block())));
    }

    // Polls `stream` until it waits for a reorg notification.
    async fn poll_until_awaiting_rewind(stream: &mut MockStream) {
        futures::future::poll_fn(|cx| {
            assert!(stream.poll_next_unpin(cx).is_pending());
            if matches!(stream.backfill, BackfillState::AwaitingRewind { .. }) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }

    // Returns the provider error that `error` wraps, if any.
    fn provider_error(error: &eyre::Report) -> Option<&ProviderError> {
        error
            .downcast_ref::<BlockExecutionError>()?
            .as_internal()?
            .downcast_other::<ProviderError>()
    }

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

    /// Reconfiguring the stream drops the notifications buffered during backfill, so it must
    /// acknowledge their reverts, or the manager would ignore the ExEx's finished heights forever.
    #[tokio::test]
    async fn exex_notifications_acknowledge_reverts_dropped_on_reconfiguration() -> eyre::Result<()>
    {
        for reconfiguration in ["catch_up_with_head", "set_with_head", "set_without_head"] {
            let temp_dir = tempfile::tempdir()?;
            let wal = Wal::new(temp_dir.path())?;
            let (provider, a1, _) = same_head_setup()?;
            let a2 = block(&mut generators::rng(), 2, a1.hash())?;
            let a3 = block(&mut generators::rng(), 3, a2.hash())?;
            insert(&provider, &[&a2])?;

            // A revert above the backfill target is buffered, unlike a revert of the target.
            let (notifications_tx, notifications_rx) = mpsc::channel(1);
            notifications_tx.send(ExExNotification::ChainReverted { old: chain(vec![a3]) }).await?;
            let (events_tx, mut events_rx) = mpsc::unbounded_channel();
            let mut notifications = ExExNotifications::new(
                a2.num_hash(),
                provider,
                EthEvmConfig::mainnet(),
                notifications_rx,
                wal.handle(),
            )
            .with_revert_receipts(events_tx);
            let head = ExExHead { block: a1.num_hash() };
            notifications.set_with_head(head);

            // The backfill of A2 comes first, and the revert is buffered meanwhile.
            assert!(matches!(
                notifications.next().await.transpose()?,
                Some(ExExNotification::ChainCommitted { .. })
            ));
            assert!(events_rx.try_recv().is_err());

            match reconfiguration {
                "catch_up_with_head" => notifications.catch_up_with_head(head)?,
                "set_with_head" => notifications.set_with_head(head),
                _ => notifications.set_without_head(),
            }
            assert_eq!(
                events_rx.try_recv(),
                Ok(ExExEvent::RevertReceived(RevertReceipt(()))),
                "{reconfiguration}"
            );
        }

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

    /// Returns a random empty block at `number` on top of `parent`.
    fn block(rng: &mut impl Rng, number: u64, parent: B256) -> eyre::Result<RecoveredBlock<Block>> {
        let block_params =
            BlockParams { parent: Some(parent), tx_count: Some(0), ..Default::default() };
        Ok(random_block(rng, number, block_params).try_recover()?)
    }

    /// Returns a chain of `blocks` with an empty outcome for each block.
    fn chain(blocks: Vec<RecoveredBlock<Block>>) -> Arc<Chain> {
        let first = blocks.first().map_or(0, |block| block.number());
        let outcome =
            ExecutionOutcome::new(Default::default(), vec![vec![]; blocks.len()], first, vec![]);
        Arc::new(Chain::new(blocks, outcome, BTreeMap::new()))
    }

    /// Writes `blocks` to the database of `provider`, which makes them canonical.
    fn insert(
        provider: &BlockchainProvider<MockNodeTypesWithDB>,
        blocks: &[&RecoveredBlock<Block>],
    ) -> eyre::Result<()> {
        let provider_rw = provider.database_provider_rw()?;
        for block in blocks {
            provider_rw.insert_block(block)?;
        }
        provider_rw.commit()?;
        Ok(())
    }

    /// Runs a stream with `exex_head` over `notifications` until they run out, and returns what
    /// it yields and the number of revert receipts it sends.
    async fn run_with_head(
        provider: BlockchainProvider<MockNodeTypesWithDB>,
        node_head: BlockNumHash,
        exex_head: BlockNumHash,
        notifications: Vec<ExExNotification>,
    ) -> eyre::Result<(Vec<ExExNotification>, usize)> {
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::new(temp_dir.path())?;
        let (notifications_tx, notifications_rx) = mpsc::channel(notifications.len());
        for notification in notifications {
            notifications_tx.send(notification).await?;
        }
        drop(notifications_tx);

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let mut stream = ExExNotificationsWithoutHead::new(
            node_head,
            provider,
            EthEvmConfig::mainnet(),
            notifications_rx,
            wal.handle(),
        );
        stream.notifications.revert_receipts = Some(events_tx);
        let yielded = stream.with_head(ExExHead { block: exex_head }).try_collect().await?;

        let mut receipts = 0;
        while events_rx.try_recv().is_ok() {
            receipts += 1;
        }
        Ok((yielded, receipts))
    }

    /// A queued reorg whose new chain ends at the ExEx head was already applied by the ExEx, so it
    /// is skipped, but still acknowledged.
    #[tokio::test]
    async fn exex_notifications_same_head_skips_reorg_to_head() -> eyre::Result<()> {
        let (provider, head_block, sibling_block) = same_head_setup()?;
        let head = head_block.num_hash();

        let sequence = vec![ExExNotification::ChainReorged {
            old: chain(vec![sibling_block]),
            new: chain(vec![head_block]),
        }];
        let (yielded, receipts) = run_with_head(provider, head, head, sequence).await?;
        assert_eq!(yielded, vec![]);
        // The skipped reorg is still acknowledged, so the manager accepts later finished heights.
        assert_eq!(receipts, 1);

        Ok(())
    }

    /// An ExEx that restored a checkpoint past a queued reorg and revert has their resulting chains
    /// and none of their reverted blocks, so they must not be replayed, but still acknowledged.
    #[tokio::test]
    async fn exex_notifications_skip_reverts_behind_restored_head() -> eyre::Result<()> {
        let (provider, a1, b1) = same_head_setup()?;
        let mut rng = generators::rng();
        let a2 = block(&mut rng, 2, a1.hash())?;
        let c2 = block(&mut rng, 2, a1.hash())?;
        let a3 = block(&mut rng, 3, a2.hash())?;
        insert(&provider, &[&a2])?;

        // The node reorged B1 to A1, reverted C2 and committed A2, and the ExEx restored A2.
        let commit_a3 = ExExNotification::ChainCommitted { new: chain(vec![a3]) };
        let sequence = vec![
            ExExNotification::ChainReorged { old: chain(vec![b1]), new: chain(vec![a1]) },
            ExExNotification::ChainReverted { old: chain(vec![c2]) },
            ExExNotification::ChainCommitted { new: chain(vec![a2.clone()]) },
            commit_a3.clone(),
        ];
        let (yielded, receipts) =
            run_with_head(provider, a2.num_hash(), a2.num_hash(), sequence).await?;
        assert_eq!(yielded, vec![commit_a3]);
        assert_eq!(receipts, 2);

        Ok(())
    }

    /// A queued revert of blocks below the ExEx head must be delivered, because the ExEx has them,
    /// even though a later notification commits them again.
    #[tokio::test]
    async fn exex_notifications_deliver_revert_of_head_ancestors() -> eyre::Result<()> {
        let (provider, a1, _) = same_head_setup()?;
        let a2 = block(&mut generators::rng(), 2, a1.hash())?;
        insert(&provider, &[&a2])?;

        let sequence = vec![
            ExExNotification::ChainReverted { old: chain(vec![a1.clone()]) },
            ExExNotification::ChainCommitted { new: chain(vec![a1, a2.clone()]) },
        ];
        let (yielded, _) =
            run_with_head(provider, a2.num_hash(), a2.num_hash(), sequence.clone()).await?;
        assert_eq!(yielded, sequence);

        Ok(())
    }

    /// A reorg to a chain that is no longer canonical must be delivered, because the canonical
    /// chain can't prove that the ExEx head is on it.
    #[tokio::test]
    async fn exex_notifications_deliver_reorg_to_non_canonical_chain() -> eyre::Result<()> {
        let (provider, a1, b1) = same_head_setup()?;
        let mut rng = generators::rng();
        let c1 = block(&mut rng, 1, a1.parent_hash())?;
        let a2 = block(&mut rng, 2, a1.hash())?;
        insert(&provider, &[&a2])?;

        let sequence =
            vec![ExExNotification::ChainReorged { old: chain(vec![c1]), new: chain(vec![b1]) }];
        let (yielded, _) =
            run_with_head(provider, a2.num_hash(), a2.num_hash(), sequence.clone()).await?;
        assert_eq!(yielded, sequence);

        Ok(())
    }

    /// The backlog a paused ExEx catches up on can hold a reorg that happened before the node
    /// head was captured. The backfill already delivers its new branch, so neither the reorg nor
    /// the commits after it may be delivered again.
    #[tokio::test]
    async fn exex_notifications_skip_backlog_applied_by_backfill() -> eyre::Result<()> {
        let (provider, b1, a1) = same_head_setup()?;
        let genesis = BlockNumHash::new(0, b1.parent_hash());
        let b2 = block(&mut generators::rng(), 2, b1.hash())?;
        insert(&provider, &[&b2])?;

        let sequence = vec![
            ExExNotification::ChainReorged { old: chain(vec![a1]), new: chain(vec![b1]) },
            ExExNotification::ChainCommitted { new: chain(vec![b2.clone()]) },
        ];
        let (yielded, _) = run_with_head(provider, b2.num_hash(), genesis, sequence).await?;
        // Only the backfill of B1..B2.
        assert_eq!(yielded.len(), 1);
        assert_eq!(yielded[0].committed_chain().map(|c| c.tip().num_hash()), Some(b2.num_hash()));

        Ok(())
    }

    /// Every delivered notification moves the ExEx head, so a later revert of the blocks it
    /// delivered is delivered too, even though the canonical chain doesn't have them.
    #[tokio::test]
    async fn exex_notifications_deliver_reverts_of_delivered_blocks() -> eyre::Result<()> {
        let (provider, a1, b1) = same_head_setup()?;
        let c1 = block(&mut generators::rng(), 1, a1.parent_hash())?;

        let sequence = vec![
            ExExNotification::ChainReorged {
                old: chain(vec![a1.clone()]),
                new: chain(vec![b1.clone()]),
            },
            ExExNotification::ChainReverted { old: chain(vec![b1]) },
            ExExNotification::ChainCommitted { new: chain(vec![c1.clone()]) },
            ExExNotification::ChainReverted { old: chain(vec![c1]) },
        ];
        let (yielded, _) =
            run_with_head(provider, a1.num_hash(), a1.num_hash(), sequence.clone()).await?;
        assert_eq!(yielded, sequence);

        Ok(())
    }

    /// A reorg whose canonical new chain ends above the ExEx head must be delivered, even though
    /// the ExEx has none of the reverted blocks.
    #[tokio::test]
    async fn exex_notifications_deliver_reorg_past_head() -> eyre::Result<()> {
        let (provider, a1, _) = same_head_setup()?;
        let mut rng = generators::rng();
        let a2 = block(&mut rng, 2, a1.hash())?;
        let a3 = block(&mut rng, 3, a2.hash())?;
        let b2 = block(&mut rng, 2, a1.hash())?;
        insert(&provider, &[&a2, &a3])?;

        let sequence =
            vec![ExExNotification::ChainReorged { old: chain(vec![b2]), new: chain(vec![a2, a3]) }];
        let (yielded, _) =
            run_with_head(provider, a1.num_hash(), a1.num_hash(), sequence.clone()).await?;
        assert_eq!(yielded, sequence);

        Ok(())
    }

    /// A revert of the backfill target cancels the backfill and drops the notifications buffered
    /// for it. Only the delivered blocks are reverted, and the new branch is delivered after.
    #[tokio::test]
    async fn exex_notifications_revert_of_backfill_target_reverts_delivered_blocks(
    ) -> eyre::Result<()> {
        let (provider, a1, b1) = same_head_setup()?;
        let mut rng = generators::rng();
        let a2 = block(&mut rng, 2, a1.hash())?;
        let a3 = block(&mut rng, 3, a2.hash())?;
        insert(&provider, &[&a2])?;

        let commit_b1 = ExExNotification::ChainCommitted { new: chain(vec![b1]) };
        let sequence = vec![
            ExExNotification::ChainCommitted { new: chain(vec![a3.clone()]) },
            ExExNotification::ChainReverted { old: chain(vec![a1.clone(), a2.clone(), a3]) },
            commit_b1.clone(),
        ];
        let (yielded, receipts) =
            run_with_head(provider, a2.num_hash(), a1.num_hash(), sequence).await?;
        assert_eq!(
            yielded,
            vec![ExExNotification::ChainReverted { old: chain(vec![a1]) }, commit_b1]
        );
        assert_eq!(receipts, 1);

        Ok(())
    }

    // A reorg of the backfill target rebases the backfill to the tip of the new chain. The ExEx
    // has none of the reorged blocks, so nothing is reverted.
    #[tokio::test]
    async fn exex_notifications_reorg_of_backfill_target() -> eyre::Result<()> {
        let (provider, b1, a1) = same_head_setup()?;
        let genesis = BlockNumHash::new(0, b1.parent_hash());
        let a2 = block(&mut generators::rng(), 2, a1.hash())?;

        let sequence = vec![ExExNotification::ChainReorged {
            old: chain(vec![a1, a2.clone()]),
            new: chain(vec![b1.clone()]),
        }];
        let (yielded, _) = run_with_head(provider, a2.num_hash(), genesis, sequence).await?;
        // Only the backfill of B1.
        assert_eq!(yielded.len(), 1);
        assert_eq!(yielded[0].committed_chain().map(|c| c.tip().num_hash()), Some(b1.num_hash()));

        Ok(())
    }

    /// The canonical chain can't show which blocks a non-canonical ExEx head descends from, so a
    /// revert of non-canonical blocks below it must be delivered.
    #[tokio::test]
    async fn exex_notifications_deliver_revert_below_non_canonical_head() -> eyre::Result<()> {
        let (provider, a1, c1) = same_head_setup()?;
        let c2 = block(&mut generators::rng(), 2, c1.hash())?;

        // The ExEx restored C2, which is ahead of the node and on a branch it no longer has.
        let sequence = vec![ExExNotification::ChainReverted { old: chain(vec![c1]) }];
        let (yielded, _) =
            run_with_head(provider, a1.num_hash(), c2.num_hash(), sequence.clone()).await?;
        assert_eq!(yielded, sequence);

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

    // A missing header while the backfill target is no longer canonical can come from a reorg
    // whose notification is still queued, so the stream waits for it, but only for so long. A
    // missing header below a canonical target is returned at once.
    #[tokio::test(start_paused = true)]
    async fn exex_notifications_backfill_error_waits_for_reorg() -> eyre::Result<()> {
        let genesis = MockEthProvider::default().with_genesis_block().chain_spec.genesis_hash();
        let blocks = branch(&mut generators::rng(), BlockNumHash::new(0, genesis), 10)?;
        for target_canonical in [false, true] {
            // A6 is missing, and so are the blocks above it unless the target is canonical.
            let provided =
                [&blocks[..5], if target_canonical { &blocks[6..] } else { &[] }].concat();
            let (mut stream, _notifications_tx, _wal_dir) =
                mock_stream(&provided, blocks[9].num_hash(), BlockNumHash::new(0, genesis))?;

            let start = Instant::now();
            let error = stream.next().await.unwrap().unwrap_err();
            assert!(matches!(
                provider_error(&error),
                Some(ProviderError::HeaderNotFound(number)) if *number == 6.into()
            ));
            let waited =
                if target_canonical { Duration::ZERO } else { REWIND_NOTIFICATION_TIMEOUT };
            assert_eq!(start.elapsed(), waited);
        }

        // The header may also have been readopted since.
        let (stream, _notifications_tx, _wal_dir) =
            mock_stream(&blocks, blocks[9].num_hash(), BlockNumHash::new(0, genesis))?;
        assert!(stream.may_precede_rewind(&BlockExecutionError::other(
            ProviderError::HeaderNotFound(6.into())
        ))?);
        assert!(!stream
            .may_precede_rewind(&BlockExecutionError::other(ProviderError::UnsupportedProvider))?);

        Ok(())
    }

    // A provider reorg during backfill can return blocks that don't extend the ExEx head. The
    // stream discards them and waits for the reorg, to revert only what it delivered. If the
    // wait times out, it retries the backfill, and if the channel closes, it ends.
    #[tokio::test(start_paused = true)]
    async fn exex_notifications_discard_backfill_disconnected_from_head() -> eyre::Result<()> {
        let mut rng = generators::rng();
        let genesis = MockEthProvider::default().with_genesis_block().chain_spec.genesis_hash();
        let a = branch(&mut rng, BlockNumHash::new(0, genesis), 9)?;
        let b = branch(&mut rng, a[5].num_hash(), 3)?;
        for mode in ["mixed batch", "timeout", "closed"] {
            // The ExEx has A7, and backfills A8..A9 when the provider reorgs to B7..B9.
            let (mut stream, notifications_tx, _wal_dir) =
                mock_stream(&a, a[8].num_hash(), a[6].num_hash())?;
            stream.pending_check_canonical = false;
            stream.check_backfill()?;
            let provider = stream.provider.clone();
            // In a mixed batch, A8 is read before the reorg and B9 after.
            let replaced = if mode == "mixed batch" { 2 } else { 0 };
            replace_blocks(&provider, &a[6 + replaced..], &b[replaced..]);
            poll_until_awaiting_rewind(&mut stream).await;

            if mode != "mixed batch" {
                if mode == "closed" {
                    // Buffer a commit, which the closed stream drops.
                    let b10 = block(&mut rng, 10, b[2].hash())?;
                    notifications_tx
                        .send(ExExNotification::ChainCommitted { new: chain(vec![b10]) })
                        .await?;
                    stream.notifications.receiver.close();
                }
                let error = stream.next().await.unwrap().unwrap_err();
                assert!(matches!(
                    provider_error(&error),
                    Some(ProviderError::ConsistentView(error))
                        if **error == ConsistentViewError::Reorged { block: a[6].hash() }
                ));
                if mode == "closed" {
                    assert!(stream.pending_notifications.is_empty());
                    assert_eq!(stream.next().await.transpose()?, None);
                    assert_eq!(stream.next().await.transpose()?, None);
                    continue
                }
            }

            replace_blocks(&provider, &a[6..], &b);
            notifications_tx
                .send(ExExNotification::ChainReorged {
                    old: chain(a[6..].to_vec()),
                    new: chain(b.clone()),
                })
                .await?;
            drop(notifications_tx);
            let Some(ExExNotification::ChainReverted { old }) = stream.next().await.transpose()?
            else {
                panic!("expected the revert of the delivered A7")
            };
            assert_eq!(hashes(old.blocks_iter()), hashes(&a[6..7]));
            let Some(ExExNotification::ChainCommitted { new }) = stream.next().await.transpose()?
            else {
                panic!("expected the backfill of B7..B9")
            };
            assert_eq!(hashes(new.blocks_iter()), hashes(&b));
            assert_eq!(stream.next().await.transpose()?, None);
        }

        Ok(())
    }
}
