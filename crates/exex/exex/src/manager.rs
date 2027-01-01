use crate::{
    event::RevertReceiptKind, wal::Wal, ExExEvent, ExExNotification, ExExNotifications,
    FinishedExExHeight, RevertReceipt, WalHandle,
};
use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumHash;
use futures::StreamExt;
use itertools::Itertools;
use metrics::Gauge;
use reth_chain_state::ForkChoiceStream;
use reth_concurrency::sync::atomic::{AtomicUsize, Ordering};
use reth_ethereum_primitives::EthPrimitives;
use reth_evm::ConfigureEvm;
use reth_metrics::{metrics::Counter, Metrics};
use reth_node_api::NodePrimitives;
use reth_primitives_traits::SealedHeader;
use reth_provider::{BlockNumReader, Chain};
use std::{
    collections::VecDeque,
    fmt::Debug,
    future::{poll_fn, Future},
    ops::Not,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};
use tokio::sync::{
    mpsc::{self, error::SendError, UnboundedReceiver, UnboundedSender},
    watch,
};
use tokio_util::sync::{PollSendError, PollSender, ReusableBoxFuture};
use tracing::{debug, warn};

/// Default max size of the internal state notifications buffer.
///
/// 1024 notifications in the buffer is 3.5 hours of mainnet blocks,
/// or 17 minutes of 1-second blocks.
pub const DEFAULT_EXEX_MANAGER_CAPACITY: usize = 1024;

/// Default maximum number of blocks allowed in the WAL before emitting a warning.
///
/// This constant defines the default threshold for the Write-Ahead Log (WAL) size. If the number
/// of blocks in the WAL exceeds this limit, a warning is logged to indicate potential issues.
///
/// This value is appropriate for Ethereum mainnet with ~12 second block times. For L2 chains with
/// faster block times, this value should be increased proportionally to avoid excessive warnings.
pub const DEFAULT_WAL_BLOCKS_WARNING: usize = 128;

/// The source of the notification.
///
/// This distinguishment is needed to not commit any pipeline notificatations to [WAL](`Wal`),
/// because they are already finalized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExExNotificationSource {
    /// The notification was sent from the pipeline.
    Pipeline,
    /// The notification was sent from the blockchain tree.
    BlockchainTree,
}

/// Metrics for an `ExEx`.
#[derive(Metrics)]
#[metrics(scope = "exex")]
struct ExExMetrics {
    /// The total number of notifications sent to an `ExEx`.
    notifications_sent_total: Counter,
    /// The total number of events an `ExEx` has sent to the manager.
    events_sent_total: Counter,
}

/// A handle to an `ExEx` used by the [`ExExManager`] to communicate with `ExEx`'s.
///
/// A handle should be created for each `ExEx` with a unique ID. The channels returned by
/// [`ExExHandle::new`] should be given to the `ExEx`, while the handle itself should be given to
/// the manager in [`ExExManager::new`].
#[derive(Debug)]
pub struct ExExHandle<N: NodePrimitives = EthPrimitives> {
    /// The execution extension's ID.
    id: String,
    /// Metrics for an `ExEx`.
    metrics: ExExMetrics,
    /// Channel to send [`ExExNotification`]s to the `ExEx`.
    sender: PollSender<ExExNotification<N>>,
    /// Channel to receive [`ExExEvent`]s from the `ExEx`.
    receiver: UnboundedReceiver<ExExEvent>,
    /// The ID of the next notification to send to this `ExEx`.
    next_notification_id: usize,
    /// The height safe to use for pruning, if known.
    finished_height: Option<BlockNumHash>,
    /// The number of sent notifications that revert blocks, plus unfinished checks of the `ExEx`
    /// head, that the `ExEx`'s notification stream has not acknowledged with
    /// [`ExExEvent::RevertReceived`] yet.
    ///
    /// While it's not zero, [`ExExEvent::FinishedHeight`] events are held: the `ExEx` sent them
    /// before receiving a revert, so they may name a reverted block.
    unacknowledged_reverts: usize,
    /// The latest report awaiting a head check or revert receipt. A revert invalidates it.
    held_height: Option<BlockNumHash>,
}

impl<N: NodePrimitives> ExExHandle<N> {
    /// Create a new handle for the given `ExEx`.
    ///
    /// Returns the handle, as well as a [`UnboundedSender`] for [`ExExEvent`]s and a
    /// [`mpsc::Receiver`] for [`ExExNotification`]s that should be given to the `ExEx`.
    pub fn new<P, E: ConfigureEvm<Primitives = N>>(
        id: String,
        node_head: BlockNumHash,
        provider: P,
        evm_config: E,
        wal_handle: WalHandle<N>,
    ) -> (Self, UnboundedSender<ExExEvent>, ExExNotifications<P, E>) {
        let (notification_tx, notification_rx) = mpsc::channel(1);
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let notifications =
            ExExNotifications::new(node_head, provider, evm_config, notification_rx, wal_handle)
                .with_revert_receipts(event_tx.clone());

        (
            Self {
                id: id.clone(),
                metrics: ExExMetrics::new_with_labels(&[("exex", id)]),
                sender: PollSender::new(notification_tx),
                receiver: event_rx,
                next_notification_id: 0,
                finished_height: None,
                // The stream may still revert the head the `ExEx` restarts from.
                unacknowledged_reverts: 1,
                held_height: None,
            },
            event_tx,
            notifications,
        )
    }

    /// Reserves a slot in the `PollSender` channel and sends the notification if the slot was
    /// successfully reserved.
    ///
    /// When the notification is sent, it is considered delivered. Commits at or below the finished
    /// height are sent too: the `ExEx`'s stream drops what its head already covers, while skipping
    /// them here would leave a gap if the stream later reverts that height.
    fn send(
        &mut self,
        cx: &mut Context<'_>,
        (notification_id, notification): &(usize, ExExNotification<N>),
    ) -> Poll<Result<(), PollSendError<ExExNotification<N>>>> {
        // Rewind on every attempt, so the pruner doesn't treat blocks of the new branch as
        // processed while the revert waits for a slot, and so a height the ExEx reports in the
        // meantime is rewound too before the revert is sent.
        let reverted = notification.reverted_chain();
        if let Some(reverted) = &reverted &&
            let Some(finished_height) = &mut self.finished_height
        {
            rewind_to_fork_block(finished_height, reverted);
        }

        debug!(
            target: "exex::manager",
            exex_id = %self.id,
            %notification_id,
            "Reserving slot for notification"
        );
        match self.sender.poll_reserve(cx) {
            Poll::Ready(Ok(())) => (),
            other => return other,
        }

        debug!(
            target: "exex::manager",
            exex_id = %self.id,
            %notification_id,
            "Sending notification"
        );
        match self.sender.send_item(notification.clone()) {
            Ok(()) => {
                self.next_notification_id = notification_id + 1;
                self.metrics.notifications_sent_total.increment(1);
                if reverted.is_some() {
                    self.unacknowledged_reverts += 1;
                }
                Poll::Ready(Ok(()))
            }
            Err(err) => Poll::Ready(Err(err)),
        }
    }

    /// Drops the held height once the `ExEx` takes a revert, as it may name a reverted block, and
    /// applies it once nothing is left to acknowledge.
    fn release_held_height(&mut self, kind: RevertReceiptKind) {
        if kind == RevertReceiptKind::Received {
            self.held_height = None;
        } else if self.unacknowledged_reverts == 0 &&
            let Some(height) = self.held_height.take()
        {
            self.finished_height = Some(height);
        }
    }
}

/// Metrics for the `ExEx` manager.
#[derive(Metrics)]
#[metrics(scope = "exex.manager")]
pub struct ExExManagerMetrics {
    /// Max size of the internal state notifications buffer.
    max_capacity: Gauge,
    /// Current capacity of the internal state notifications buffer.
    current_capacity: Gauge,
    /// Current size of the internal state notifications buffer.
    ///
    /// Note that this might be slightly bigger than the maximum capacity in some cases.
    buffer_size: Gauge,
    /// Current number of `ExEx`'s on the node.
    num_exexs: Gauge,
    /// Number of notifications waiting for space in the internal buffer.
    queued_notifications: Gauge,
}

/// The execution extension manager.
///
/// The manager is responsible for:
///
/// - Receiving relevant events from the rest of the node, and sending these to the execution
///   extensions
/// - Backpressure
/// - Error handling
/// - Monitoring
#[derive(Debug)]
pub struct ExExManager<P, N: NodePrimitives> {
    /// Provider for querying headers.
    provider: P,

    /// Handles to communicate with the `ExEx`'s.
    exex_handles: Vec<ExExHandle<N>>,

    /// [`ExExNotification`] channel from the [`ExExManagerHandle`]s.
    handle_rx: UnboundedReceiver<(ExExNotificationSource, ExExNotification<N>)>,

    /// Notifications waiting for space in the internal buffer, in arrival order.
    queued_notifications: VecDeque<QueuedNotification<N>>,

    /// The minimum notification ID currently present in the buffer.
    min_id: usize,
    /// Monotonically increasing ID for [`ExExNotification`]s.
    next_id: usize,
    /// Internal buffer of [`ExExNotification`]s.
    ///
    /// The first element of the tuple is a monotonically increasing ID unique to the notification
    /// (the second element of the tuple).
    buffer: VecDeque<(usize, ExExNotification<N>)>,
    /// Max size of the internal state notifications buffer.
    max_capacity: usize,
    /// Current state notifications buffer capacity.
    ///
    /// Used to inform the execution stage of possible batch sizes.
    current_capacity: Arc<AtomicUsize>,

    /// Whether the manager is ready to receive new notifications.
    is_ready: watch::Sender<bool>,

    /// The finished height of all `ExEx`'s.
    finished_height: watch::Sender<FinishedExExHeight>,

    /// Write-Ahead Log for the [`ExExNotification`]s.
    wal: Wal<N>,
    /// A stream of finalized headers.
    finalized_header_stream: ForkChoiceStream<SealedHeader<N::BlockHeader>>,
    /// The threshold for the number of blocks in the WAL before emitting a warning.
    wal_blocks_warning: usize,

    /// A handle to the `ExEx` manager.
    handle: ExExManagerHandle<N>,
    /// Metrics for the `ExEx` manager.
    metrics: ExExManagerMetrics,
}

impl<P, N> ExExManager<P, N>
where
    N: NodePrimitives,
{
    /// Create a new [`ExExManager`].
    ///
    /// You must provide an [`ExExHandle`] for each `ExEx` and the maximum capacity of the
    /// notification buffer in the manager.
    ///
    /// When the capacity is exceeded (which can happen if an `ExEx` is slow) no one can send
    /// notifications over [`ExExManagerHandle`]s until there is capacity again.
    pub fn new(
        provider: P,
        handles: Vec<ExExHandle<N>>,
        max_capacity: usize,
        wal: Wal<N>,
        finalized_header_stream: ForkChoiceStream<SealedHeader<N::BlockHeader>>,
    ) -> Self {
        let num_exexs = handles.len();

        let (handle_tx, handle_rx) = mpsc::unbounded_channel();
        let (is_ready_tx, is_ready_rx) = watch::channel(true);
        let (finished_height_tx, finished_height_rx) = watch::channel(if num_exexs == 0 {
            FinishedExExHeight::NoExExs
        } else {
            FinishedExExHeight::NotReady
        });

        let current_capacity = Arc::new(AtomicUsize::new(max_capacity));

        let metrics = ExExManagerMetrics::default();
        metrics.max_capacity.set(max_capacity as f64);
        metrics.num_exexs.set(num_exexs as f64);

        Self {
            provider,

            exex_handles: handles,

            handle_rx,

            queued_notifications: VecDeque::new(),

            min_id: 0,
            next_id: 0,
            buffer: VecDeque::with_capacity(max_capacity),
            max_capacity,
            current_capacity: Arc::clone(&current_capacity),

            is_ready: is_ready_tx,
            finished_height: finished_height_tx,

            wal,
            finalized_header_stream,
            wal_blocks_warning: DEFAULT_WAL_BLOCKS_WARNING,

            handle: ExExManagerHandle {
                exex_tx: handle_tx,
                num_exexs,
                is_ready_receiver: is_ready_rx.clone(),
                is_ready: ReusableBoxFuture::new(make_wait_future(is_ready_rx)),
                current_capacity,
                finished_height: finished_height_rx,
            },
            metrics,
        }
    }

    /// Returns the handle to the manager.
    pub fn handle(&self) -> ExExManagerHandle<N> {
        self.handle.clone()
    }

    /// Sets the threshold for the number of blocks in the WAL before emitting a warning.
    ///
    /// For L2 chains with faster block times, this value should be increased proportionally
    /// to avoid excessive warnings. For example, a chain with 2-second block times might use
    /// a value 6x higher than the default.
    pub const fn with_wal_blocks_warning(mut self, threshold: usize) -> Self {
        self.wal_blocks_warning = threshold;
        self
    }

    /// Updates the current buffer capacity and notifies all `is_ready` watchers of the manager's
    /// readiness to receive notifications.
    fn update_capacity(&self) {
        let capacity = self
            .max_capacity
            .saturating_sub(self.buffer.len().saturating_add(self.queued_notifications.len()));
        self.current_capacity.store(capacity, Ordering::Relaxed);
        self.metrics.current_capacity.set(capacity as f64);
        self.metrics.buffer_size.set(self.buffer.len() as f64);

        // we can safely ignore if the channel is closed, since the manager always holds it open
        // internally
        let _ = self.is_ready.send(capacity > 0);
    }

    /// Pushes a new notification into the managers internal buffer, assigning the notification a
    /// unique ID.
    fn push_notification(&mut self, notification: ExExNotification<N>) {
        let next_id = self.next_id;
        self.buffer.push_back((next_id, notification));
        self.next_id += 1;
    }

    /// Returns `true` if a new notification can enter the buffer without overtaking queued ones.
    fn can_push_notification(&self) -> bool {
        self.queued_notifications.is_empty() && self.buffer.len() < self.max_capacity
    }

    /// Removes all processed notifications with ID `< min_id` from the buffer.
    ///
    /// Normally [`Self::push_notification`] assigns consecutive ascending IDs so processed entries
    /// form a contiguous prefix of `self.buffer`. If `next_id` ever wraps past `usize::MAX` in
    /// release mode while `len >= 2`, either `back_id < front_id` or both
    /// `[front_id..=usize::MAX]` and `[front_id..=back_id]` survived earlier `id >= min_id`
    /// checks, forcing `len >= (back_id - front_id) + 2` (so `back_id - front_id < len - 1`).
    /// Therefore `back_id.checked_sub(front_id).is_some_and(|span| span >= len - 1)` guarantees
    /// zero rollover and strict ascending order `id_0 < id_1 < ... < id_{len - 1}` without adding
    /// any struct fields.
    #[inline]
    fn retire_processed_prefix(&mut self, min_id: usize) {
        Self::retire_processed_prefix_buffer(&mut self.buffer, min_id);
        self.min_id = min_id;
    }

    /// Retires processed notifications directly on `buffer` so out-of-line helpers borrow only
    /// `VecDeque` (preserving non-aliasing with all other [`ExExManager`] fields in
    /// `Future::poll`).
    #[inline]
    fn retire_processed_prefix_buffer(
        buffer: &mut VecDeque<(usize, ExExNotification<N>)>,
        min_id: usize,
    ) {
        let Some(&(front_id, _)) = buffer.front() else {
            return;
        };
        let len = buffer.len();
        if front_id < min_id {
            if len == 1 {
                #[allow(clippy::manual_clear)]
                buffer.truncate(0);
            } else if let Some(&(back_id, _)) = buffer.back() {
                if back_id.checked_sub(front_id).is_none_or(|span| span < len - 1) {
                    Self::retire_processed_prefix_rollover(buffer, min_id);
                } else if back_id < min_id {
                    // Use `truncate(0)` directly instead of `clear()` so small full drains
                    // match `VecDeque::retain`'s drop path without an extra `head = 0` store.
                    #[allow(clippy::manual_clear)]
                    buffer.truncate(0);
                } else {
                    Self::retire_processed_prefix_partial(buffer, min_id);
                }
            }
        } else if len > 1 &&
            let Some(&(back_id, _)) = buffer.back() &&
            back_id.checked_sub(front_id).is_none_or(|span| span < len - 1)
        {
            Self::retire_processed_prefix_rollover(buffer, min_id);
        }
    }

    #[inline(never)]
    fn retire_processed_prefix_partial(
        buffer: &mut VecDeque<(usize, ExExNotification<N>)>,
        min_id: usize,
    ) {
        while let Some(&(id, _)) = buffer.front() {
            if id < min_id {
                buffer.pop_front();
            } else {
                break;
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn retire_processed_prefix_rollover(
        buffer: &mut VecDeque<(usize, ExExNotification<N>)>,
        min_id: usize,
    ) {
        buffer.retain(|&(id, _)| id >= min_id);
    }
}

impl<P, N> ExExManager<P, N>
where
    P: BlockNumReader,
    N: NodePrimitives,
{
    /// Finalizes the WAL according to the passed finalized header.
    ///
    /// This function checks if all ExExes are on the canonical chain and finalizes the WAL if
    /// necessary.
    fn finalize_wal(&self, finalized_header: SealedHeader<N::BlockHeader>) -> eyre::Result<()> {
        debug!(target: "exex::manager", header = ?finalized_header.num_hash(), "Received finalized header");

        // Check if all ExExes are on the canonical chain
        let exex_finished_heights = self
            .exex_handles
            .iter()
            // Get ID and finished height for each ExEx
            .map(|exex_handle| (&exex_handle.id, exex_handle.finished_height))
            // Deduplicate all hashes
            .unique_by(|(_, num_hash)| num_hash.map(|num_hash| num_hash.hash))
            // Check if hashes are canonical
            .map(|(exex_id, num_hash)| {
                num_hash.map_or(Ok((exex_id, num_hash, false)), |num_hash| {
                    self.provider
                        .is_canonical(num_hash)
                        // Save the ExEx ID, finished height, and whether the hash is canonical
                        .map(|is_canonical| (exex_id, Some(num_hash), is_canonical))
                })
            })
            // We collect here to be able to log the unfinalized ExExes below
            .collect::<Result<Vec<_>, _>>()?;
        if exex_finished_heights.iter().all(|(_, _, is_canonical)| *is_canonical) {
            // If there is a finalized header and all ExExs are on the canonical chain, finalize
            // the WAL with either the lowest finished height among all ExExes, or finalized header
            // – whichever is lower.
            let lowest_finished_height = exex_finished_heights
                .iter()
                .copied()
                .filter_map(|(_, num_hash, _)| num_hash)
                .chain([(finalized_header.num_hash())])
                .min_by_key(|num_hash| num_hash.number)
                .unwrap();

            // Queued canonical notifications are read back from the WAL, so their files are kept
            // even below an ExEx's finished height. File IDs grow in commit order, so the first
            // queued one is the lowest.
            let retain_from = self.queued_notifications.iter().find_map(|queued| match queued {
                QueuedNotification::Wal(file_id) => Some(*file_id),
                QueuedNotification::Handle(_) => None,
            });
            self.wal.finalize_retaining(lowest_finished_height, retain_from)?;
            if self.wal.num_blocks() > self.wal_blocks_warning {
                warn!(
                    target: "exex::manager",
                    blocks = ?self.wal.num_blocks(),
                    threshold = self.wal_blocks_warning,
                    queued_notifications = self.queued_notifications.len(),
                    "WAL contains too many blocks and is not getting cleared. That will lead to increased disk space usage. Check that you emit the FinishedHeight event from your ExExes."
                );
            }
        } else {
            let unfinalized_exexes = exex_finished_heights
                .into_iter()
                .filter_map(|(exex_id, num_hash, is_canonical)| {
                    is_canonical.not().then_some((exex_id, num_hash))
                })
                .format_with(", ", |(exex_id, num_hash), f| {
                    f(&format_args!("{exex_id} = {num_hash:?}"))
                })
                // We need this because `debug!` uses the argument twice when formatting the final
                // log message, but the result of `format_with` can only be used once
                .to_string();
            debug!(
                target: "exex::manager",
                %unfinalized_exexes,
                "Not all ExExes are on the canonical chain, can't finalize the WAL"
            );
        }

        Ok(())
    }
}

impl<P, N> Future for ExExManager<P, N>
where
    P: BlockNumReader + Unpin + 'static,
    N: NodePrimitives,
{
    type Output = eyre::Result<()>;

    /// Main loop of the [`ExExManager`]. The order of operations is as follows:
    /// 1. Handle incoming ExEx events. We do it before finalizing the WAL, because it depends on
    ///    the latest state of [`ExExEvent::FinishedHeight`] events.
    /// 2. Receive [`ExExManagerHandle`] notifications and push them to the internal buffer, or
    ///    queue them if it's full. Blockchain tree notifications are always committed to the WAL,
    ///    and queued only by file ID.
    /// 3. Finalize the WAL with the finalized header, if necessary.
    /// 4. Move queued notifications to the internal buffer in arrival order.
    /// 5. Send notifications from the internal buffer to those ExExes that are ready to receive new
    ///    notifications.
    /// 6. Remove notifications from the internal buffer that have been sent to **all** ExExes and
    ///    update the internal buffer capacity.
    /// 7. Update the channel with the lowest [`FinishedExExHeight`] among all ExExes.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        // Handle incoming ExEx events
        for exex in &mut this.exex_handles {
            while let Poll::Ready(Some(event)) = exex.receiver.poll_recv(cx) {
                debug!(target: "exex::manager", exex_id = %exex.id, ?event, "Received event from ExEx");
                // Revert receipts come from the notification stream, not from the ExEx.
                if !matches!(event, ExExEvent::RevertReceived(_)) {
                    exex.metrics.events_sent_total.increment(1);
                }
                match event {
                    // The provider may already be back on a fork that a queued revert undoes.
                    // Only the stream knows when it has taken that revert.
                    ExExEvent::FinishedHeight(height) if exex.unacknowledged_reverts == 0 => {
                        exex.finished_height = Some(height);
                    }
                    ExExEvent::FinishedHeight(height) => {
                        debug!(
                            target: "exex::manager",
                            exex_id = %exex.id,
                            ?height,
                            unacknowledged_reverts = exex.unacknowledged_reverts,
                            "Holding finished height sent before the ExEx received a revert"
                        );
                        exex.held_height = Some(height);
                    }
                    ExExEvent::RevertReceived(RevertReceipt(
                        RevertReceiptKind::HeadCheckStarted,
                    )) => {
                        exex.unacknowledged_reverts += 1;
                        // A reconfigured stream can revert an already applied height.
                        let applied = exex.finished_height.take();
                        exex.held_height = exex.held_height.or(applied);
                    }
                    ExExEvent::RevertReceived(RevertReceipt(kind)) => {
                        // Each receipt completes one revert or head check for this ExEx.
                        debug_assert!(exex.unacknowledged_reverts > 0, "unexpected revert receipt");
                        exex.unacknowledged_reverts = exex.unacknowledged_reverts.saturating_sub(1);
                        exex.release_held_height(kind);
                    }
                }
            }
        }

        // Drain handle notifications, even when the buffer is full.
        while let Poll::Ready(Some((source, notification))) = this.handle_rx.poll_recv(cx) {
            let committed_tip = notification.committed_chain().map(|chain| chain.tip().number());
            let reverted_tip = notification.reverted_chain().map(|chain| chain.tip().number());
            debug!(target: "exex::manager", ?committed_tip, ?reverted_tip, "Received new notification");

            // Commit to WAL only notifications from blockchain tree. Pipeline notifications
            // always contain only finalized blocks.
            let file_id = match source {
                ExExNotificationSource::BlockchainTree => {
                    debug!(target: "exex::manager", ?committed_tip, ?reverted_tip, "Committing notification to WAL");
                    Some(this.wal.commit(&notification)?)
                }
                ExExNotificationSource::Pipeline => {
                    debug!(target: "exex::manager", ?committed_tip, ?reverted_tip, "Notification was sent from pipeline, skipping WAL commit");
                    None
                }
            };

            if this.can_push_notification() {
                this.push_notification(notification);
            } else if let Some(file_id) = file_id {
                // Keep only the file ID, so a slow ExEx grows the WAL instead of memory.
                this.queued_notifications.push_back(QueuedNotification::Wal(file_id));
            } else {
                this.queued_notifications.push_back(QueuedNotification::Handle(notification));
            }
        }

        // Drain the finalized header stream and finalize the WAL with the last header
        let mut last_finalized_header = None;
        while let Poll::Ready(finalized_header) = this.finalized_header_stream.poll_next_unpin(cx) {
            last_finalized_header = finalized_header;
        }
        if let Some(header) = last_finalized_header {
            this.finalize_wal(header)?;
        }

        // Move queued notifications to the buffer
        while this.buffer.len() < this.max_capacity &&
            let Some(queued) = this.queued_notifications.pop_front()
        {
            let notification = match queued {
                QueuedNotification::Wal(file_id) => this.wal.read_notification(file_id)?,
                QueuedNotification::Handle(notification) => notification,
            };
            this.push_notification(notification);
        }
        this.metrics.queued_notifications.set(this.queued_notifications.len() as f64);
        let buffer_full = this.buffer.len() >= this.max_capacity;

        // Advance all poll senders
        let mut min_id = usize::MAX;
        for idx in (0..this.exex_handles.len()).rev() {
            let mut exex = this.exex_handles.swap_remove(idx);

            // Send until the channel is full, so that the pending send registers the waker for the
            // rest of the buffer.
            //
            // It is a logic error for the index to ever underflow since the manager manages the
            // notification IDs
            while let Some(notification) = this.buffer.get(
                exex.next_notification_id
                    .checked_sub(this.min_id)
                    .expect("exex expected notification ID outside the manager's range"),
            ) {
                match exex.send(cx, notification) {
                    Poll::Ready(Ok(())) => {}
                    // The channel was closed, which is irrecoverable for the manager
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err.into())),
                    Poll::Pending => break,
                }
            }
            min_id = min_id.min(exex.next_notification_id);
            this.exex_handles.push(exex);
        }

        // Remove processed buffered notifications
        debug!(target: "exex::manager", %min_id, "Updating lowest notification id in buffer");
        this.retire_processed_prefix(min_id);

        // Update capacity
        this.update_capacity();

        // If the buffer was full and we made space, we need to wake up to accept new notifications
        if buffer_full && this.buffer.len() < this.max_capacity {
            debug!(target: "exex::manager", "Buffer has space again, waking up senders");
            cx.waker().wake_by_ref();
        }

        // A head check can invalidate a previously published height. Pause pruning until
        // every ExEx has a usable height again.
        let finished_height = this.exex_handles.iter().try_fold(u64::MAX, |curr, exex| {
            exex.finished_height.map(|height| height.number.min(curr))
        });
        let height =
            finished_height.map_or(FinishedExExHeight::NotReady, FinishedExExHeight::Height);
        this.finished_height
            .send_if_modified(|current| std::mem::replace(current, height) != height);

        Poll::Pending
    }
}

/// A handle to communicate with the [`ExExManager`].
#[derive(Debug)]
pub struct ExExManagerHandle<N: NodePrimitives = EthPrimitives> {
    /// Channel to send notifications to the `ExEx` manager.
    exex_tx: UnboundedSender<(ExExNotificationSource, ExExNotification<N>)>,
    /// The number of `ExEx`'s running on the node.
    num_exexs: usize,
    /// A watch channel denoting whether the manager is ready for new notifications or not.
    ///
    /// This is stored internally alongside a `ReusableBoxFuture` representation of the same value.
    /// This field is only used to create a new `ReusableBoxFuture` when the handle is cloned,
    /// but is otherwise unused.
    is_ready_receiver: watch::Receiver<bool>,
    /// A reusable future that resolves when the manager is ready for new
    /// notifications.
    is_ready: ReusableBoxFuture<'static, watch::Receiver<bool>>,
    /// The current capacity of the manager's internal notification buffer.
    current_capacity: Arc<AtomicUsize>,
    /// The finished height of all `ExEx`'s.
    finished_height: watch::Receiver<FinishedExExHeight>,
}

impl<N: NodePrimitives> ExExManagerHandle<N> {
    /// Creates an empty manager handle.
    ///
    /// Use this if there is no manager present.
    ///
    /// The handle will always be ready, and have a capacity of 0.
    pub fn empty() -> Self {
        let (exex_tx, _) = mpsc::unbounded_channel();
        let (_, is_ready_rx) = watch::channel(true);
        let (_, finished_height_rx) = watch::channel(FinishedExExHeight::NoExExs);

        Self {
            exex_tx,
            num_exexs: 0,
            is_ready_receiver: is_ready_rx.clone(),
            is_ready: ReusableBoxFuture::new(make_wait_future(is_ready_rx)),
            current_capacity: Arc::new(AtomicUsize::new(0)),
            finished_height: finished_height_rx,
        }
    }

    /// Synchronously send a notification over the channel to all execution extensions.
    ///
    /// Senders should call [`Self::has_capacity`] first.
    pub fn send(
        &self,
        source: ExExNotificationSource,
        notification: ExExNotification<N>,
    ) -> Result<(), SendError<(ExExNotificationSource, ExExNotification<N>)>> {
        self.exex_tx.send((source, notification))
    }

    /// Asynchronously send a notification over the channel to all execution extensions.
    ///
    /// The returned future resolves when the notification has been delivered. If there is no
    /// capacity in the channel, the future will wait.
    pub async fn send_async(
        &mut self,
        source: ExExNotificationSource,
        notification: ExExNotification<N>,
    ) -> Result<(), SendError<(ExExNotificationSource, ExExNotification<N>)>> {
        self.ready().await;
        self.exex_tx.send((source, notification))
    }

    /// Get the current capacity of the `ExEx` manager's internal notification buffer.
    pub fn capacity(&self) -> usize {
        self.current_capacity.load(Ordering::Relaxed)
    }

    /// Whether there is capacity in the `ExEx` manager's internal notification buffer.
    ///
    /// If this returns `false`, the owner of the handle should **NOT** send new notifications over
    /// the channel until the manager is ready again, as this can lead to unbounded memory growth.
    pub fn has_capacity(&self) -> bool {
        self.capacity() > 0
    }

    /// Returns `true` if there are `ExEx`'s installed in the node.
    pub const fn has_exexs(&self) -> bool {
        self.num_exexs > 0
    }

    /// The finished height of all `ExEx`'s.
    pub fn finished_height(&self) -> watch::Receiver<FinishedExExHeight> {
        self.finished_height.clone()
    }

    /// Wait until the manager is ready for new notifications.
    pub async fn ready(&mut self) {
        poll_fn(|cx| self.poll_ready(cx)).await
    }

    /// Wait until the manager is ready for new notifications.
    pub fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let rx = ready!(self.is_ready.poll(cx));
        self.is_ready.set(make_wait_future(rx));
        Poll::Ready(())
    }
}

/// Moves `block` to the fork block of `reverted` if `reverted` contains it.
///
/// A reverted block no longer proves that the ExEx processed the blocks at its height, so it is
/// replaced by the fork block, which is on both branches. Otherwise, the pruner would treat blocks
/// of the new branch at or below the old block as processed. The notification stream tracks the
/// ExEx head with a broader rule, because it also has to decide which reverts the ExEx needs.
fn rewind_to_fork_block<N: NodePrimitives>(block: &mut BlockNumHash, reverted: &Chain<N>) {
    if reverted.block_number(block.hash) == Some(block.number) {
        *block = reverted.fork_block();
    }
}

/// Creates a future that resolves once the given watch channel receiver is true.
async fn make_wait_future(mut rx: watch::Receiver<bool>) -> watch::Receiver<bool> {
    // NOTE(onbjerg): We can ignore the error here, because if the channel is closed, the node
    // is shutting down.
    let _ = rx.wait_for(|ready| *ready).await;
    rx
}

impl<N: NodePrimitives> Clone for ExExManagerHandle<N> {
    fn clone(&self) -> Self {
        Self {
            exex_tx: self.exex_tx.clone(),
            num_exexs: self.num_exexs,
            is_ready_receiver: self.is_ready_receiver.clone(),
            is_ready: ReusableBoxFuture::new(make_wait_future(self.is_ready_receiver.clone())),
            current_capacity: self.current_capacity.clone(),
            finished_height: self.finished_height.clone(),
        }
    }
}

/// A notification waiting for space in the [`ExExManager`]'s internal buffer.
#[derive(Debug)]
enum QueuedNotification<N: NodePrimitives> {
    /// A blockchain tree notification stored in the WAL file with this ID.
    Wal(u32),
    /// A notification received from an [`ExExManagerHandle`].
    Handle(ExExNotification<N>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        wal::{WalError, WalResult},
        ExExHead, ExExNotificationsStream,
    };
    use alloy_primitives::B256;
    use futures::{FutureExt, StreamExt, TryStreamExt};
    use rand::Rng;
    use reth_chain_state::{
        CanonStateNotification, CanonicalInMemoryStateWriter, ExecutedBlock, NewCanonicalChain,
    };
    use reth_chainspec::MAINNET;
    use reth_concurrency::_async::{spawn, time::timeout};
    use reth_db_common::init::init_genesis;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_primitives_traits::RecoveredBlock;
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{
            create_test_provider_factory, create_test_provider_factory_with_in_memory_state_writer,
            MockEthProvider,
        },
        BlockReader, BlockWriter, Chain, DBProvider, DatabaseProviderFactory, TransactionVariant,
    };
    use reth_testing_utils::generators::{
        self, random_block, random_block_range, BlockParams, BlockRangeParams,
    };
    use std::time::Duration;

    fn empty_finalized_header_stream() -> ForkChoiceStream<SealedHeader> {
        let (tx, rx) = watch::channel(None);
        // Do not drop the sender, otherwise the receiver will always return an error
        std::mem::forget(tx);
        ForkChoiceStream::new(rx)
    }

    #[reth_concurrency::test]
    async fn test_delivers_events() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (mut exex_handle, event_tx, mut _notification_rx) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            (),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Send an event and check that it's delivered correctly
        let event = ExExEvent::FinishedHeight(BlockNumHash::new(42, B256::random()));
        event_tx.send(event).unwrap();
        let received_event = exex_handle.receiver.recv().await.unwrap();
        assert_eq!(received_event, event);
    }

    #[reth_concurrency::test]
    async fn test_has_exexs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (exex_handle_1, _, _) = ExExHandle::new(
            "test_exex_1".to_string(),
            Default::default(),
            (),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        assert!(!ExExManager::new((), vec![], 0, wal.clone(), empty_finalized_header_stream())
            .handle
            .has_exexs());

        assert!(ExExManager::new((), vec![exex_handle_1], 0, wal, empty_finalized_header_stream())
            .handle
            .has_exexs());
    }

    #[reth_concurrency::test]
    async fn test_has_capacity() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (exex_handle_1, _, _) = ExExHandle::new(
            "test_exex_1".to_string(),
            Default::default(),
            (),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        assert!(!ExExManager::new((), vec![], 0, wal.clone(), empty_finalized_header_stream())
            .handle
            .has_capacity());

        assert!(ExExManager::new(
            (),
            vec![exex_handle_1],
            10,
            wal,
            empty_finalized_header_stream()
        )
        .handle
        .has_capacity());
    }

    #[test]
    fn test_push_notification() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (exex_handle, _, _) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            (),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Create a mock ExExManager and add the exex_handle to it
        let mut exex_manager =
            ExExManager::new((), vec![exex_handle], 10, wal, empty_finalized_header_stream());

        // Define the notification for testing
        let mut block1: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block1.set_hash(B256::repeat_byte(0x01));
        block1.set_block_number(10);

        let notification1 = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![block1.clone()], Default::default(), Default::default())),
        };

        // Push the first notification
        exex_manager.push_notification(notification1.clone());

        // Verify the buffer contains the notification with the correct ID
        assert_eq!(exex_manager.buffer.len(), 1);
        assert_eq!(exex_manager.buffer.front().unwrap().0, 0);
        assert_eq!(exex_manager.buffer.front().unwrap().1, notification1);
        assert_eq!(exex_manager.next_id, 1);

        // Push another notification
        let mut block2: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block2.set_hash(B256::repeat_byte(0x02));
        block2.set_block_number(20);

        let notification2 = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![block2.clone()], Default::default(), Default::default())),
        };

        exex_manager.push_notification(notification2.clone());

        // Verify the buffer contains both notifications with correct IDs
        assert_eq!(exex_manager.buffer.len(), 2);
        assert_eq!(exex_manager.buffer.front().unwrap().0, 0);
        assert_eq!(exex_manager.buffer.front().unwrap().1, notification1);
        assert_eq!(exex_manager.buffer.get(1).unwrap().0, 1);
        assert_eq!(exex_manager.buffer.get(1).unwrap().1, notification2);
        assert_eq!(exex_manager.next_id, 2);
    }

    #[reth_concurrency::test]
    fn test_update_capacity() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (exex_handle, _, _) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            (),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Create a mock ExExManager and add the exex_handle to it
        let max_capacity = 5;
        let mut exex_manager = ExExManager::new(
            (),
            vec![exex_handle],
            max_capacity,
            wal,
            empty_finalized_header_stream(),
        );

        // Push some notifications to fill part of the buffer
        let mut block1: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block1.set_hash(B256::repeat_byte(0x01));
        block1.set_block_number(10);

        let notification1 = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![block1.clone()], Default::default(), Default::default())),
        };

        exex_manager.push_notification(notification1.clone());
        exex_manager.push_notification(notification1);

        // Update capacity
        exex_manager.update_capacity();

        // Verify current capacity and metrics
        assert_eq!(exex_manager.current_capacity.load(Ordering::Relaxed), max_capacity - 2);

        // Clear the buffer and update capacity
        exex_manager.buffer.clear();
        exex_manager.update_capacity();

        // Verify current capacity
        assert_eq!(exex_manager.current_capacity.load(Ordering::Relaxed), max_capacity);
    }

    #[reth_concurrency::test]
    async fn test_updates_block_height() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();

        let (exex_handle, event_tx, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            MockEthProvider::default(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Check initial block height
        assert!(exex_handle.finished_height.is_none());

        // Update the block height via an event, held until the stream finds no head to check.
        let block = BlockNumHash::new(42, B256::random());
        event_tx.send(ExExEvent::FinishedHeight(block)).unwrap();
        assert!(notifications.next().now_or_never().is_none());

        // Create a mock ExExManager and add the exex_handle to it
        let exex_manager = ExExManager::new(
            provider_factory,
            vec![exex_handle],
            10,
            Wal::new(temp_dir.path()).unwrap(),
            empty_finalized_header_stream(),
        );

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        // Pin the ExExManager to call the poll method
        let mut pinned_manager = std::pin::pin!(exex_manager);
        let _ = pinned_manager.as_mut().poll(&mut cx);

        // Check that the block height was updated
        let updated_exex_handle = &pinned_manager.exex_handles[0];
        assert_eq!(updated_exex_handle.finished_height, Some(block));

        // Get the receiver for the finished height
        let mut receiver = pinned_manager.handle.finished_height();

        // Wait for a new value to be sent
        receiver.changed().await.unwrap();

        // Get the latest value
        let finished_height = *receiver.borrow();

        // The finished height should be updated to the lower block height
        assert_eq!(finished_height, FinishedExExHeight::Height(42));
    }

    #[reth_concurrency::test]
    async fn test_updates_block_height_lower() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();

        // Create two `ExExHandle` instances
        let (exex_handle1, event_tx1, mut notifications1) = ExExHandle::new(
            "test_exex1".to_string(),
            Default::default(),
            MockEthProvider::default(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let (exex_handle2, event_tx2, mut notifications2) = ExExHandle::new(
            "test_exex2".to_string(),
            Default::default(),
            MockEthProvider::default(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        let block1 = BlockNumHash::new(42, B256::random());
        let block2 = BlockNumHash::new(10, B256::random());

        // Send events to update the block heights of the two handles, with the second being lower
        // The heights are held until the streams find no head to check.
        event_tx1.send(ExExEvent::FinishedHeight(block1)).unwrap();
        event_tx2.send(ExExEvent::FinishedHeight(block2)).unwrap();
        assert!(notifications1.next().now_or_never().is_none());
        assert!(notifications2.next().now_or_never().is_none());

        let exex_manager = ExExManager::new(
            provider_factory,
            vec![exex_handle1, exex_handle2],
            10,
            Wal::new(temp_dir.path()).unwrap(),
            empty_finalized_header_stream(),
        );

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        let mut pinned_manager = std::pin::pin!(exex_manager);

        let _ = pinned_manager.as_mut().poll(&mut cx);

        // Get the receiver for the finished height
        let mut receiver = pinned_manager.handle.finished_height();

        // Wait for a new value to be sent
        receiver.changed().await.unwrap();

        // Get the latest value
        let finished_height = *receiver.borrow();

        // The finished height should be updated to the lower block height
        assert_eq!(finished_height, FinishedExExHeight::Height(10));
    }

    #[reth_concurrency::test]
    async fn test_updates_block_height_greater() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();

        // Create two `ExExHandle` instances
        let (exex_handle1, event_tx1, mut notifications1) = ExExHandle::new(
            "test_exex1".to_string(),
            Default::default(),
            MockEthProvider::default(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let (exex_handle2, event_tx2, mut notifications2) = ExExHandle::new(
            "test_exex2".to_string(),
            Default::default(),
            MockEthProvider::default(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Assert that the initial block height is `None` for the first `ExExHandle`.
        assert!(exex_handle1.finished_height.is_none());

        let block1 = BlockNumHash::new(42, B256::random());
        let block2 = BlockNumHash::new(100, B256::random());

        // Send events to update the block heights of the two handles, with the second being higher.
        // The heights are held until the streams find no head to check.
        event_tx1.send(ExExEvent::FinishedHeight(block1)).unwrap();
        event_tx2.send(ExExEvent::FinishedHeight(block2)).unwrap();
        assert!(notifications1.next().now_or_never().is_none());
        assert!(notifications2.next().now_or_never().is_none());

        let exex_manager = ExExManager::new(
            provider_factory,
            vec![exex_handle1, exex_handle2],
            10,
            Wal::new(temp_dir.path()).unwrap(),
            empty_finalized_header_stream(),
        );

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        let mut pinned_manager = std::pin::pin!(exex_manager);

        let _ = pinned_manager.as_mut().poll(&mut cx);

        // Get the receiver for the finished height
        let mut receiver = pinned_manager.handle.finished_height();

        // Wait for a new value to be sent
        receiver.changed().await.unwrap();

        // Get the latest value
        let finished_height = *receiver.borrow();

        // The finished height should be updated to the lower block height
        assert_eq!(finished_height, FinishedExExHeight::Height(42));

        // // The lower block height should be retained
        // let updated_exex_handle = &pinned_manager.exex_handles[0];
        // assert_eq!(updated_exex_handle.finished_height, Some(42));
    }

    #[reth_concurrency::test]
    async fn test_exex_manager_capacity() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let provider_factory = create_test_provider_factory();

        let (exex_handle_1, _, _) = ExExHandle::new(
            "test_exex_1".to_string(),
            Default::default(),
            (),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Create an ExExManager with a small max capacity
        let max_capacity = 2;
        let exex_manager = ExExManager::new(
            provider_factory,
            vec![exex_handle_1],
            max_capacity,
            Wal::new(temp_dir.path()).unwrap(),
            empty_finalized_header_stream(),
        );

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        // Setup a notification
        let notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![RecoveredBlock::default()],
                Default::default(),
                Default::default(),
            )),
        };

        // Send notifications to go over the max capacity
        exex_manager
            .handle
            .exex_tx
            .send((ExExNotificationSource::BlockchainTree, notification.clone()))
            .unwrap();
        exex_manager
            .handle
            .exex_tx
            .send((ExExNotificationSource::BlockchainTree, notification.clone()))
            .unwrap();
        exex_manager
            .handle
            .exex_tx
            .send((ExExNotificationSource::BlockchainTree, notification))
            .unwrap();

        // Pin the ExExManager to call the poll method
        let mut pinned_manager = std::pin::pin!(exex_manager);

        // Before polling, the next notification ID should be 0 and the buffer should be empty
        assert_eq!(pinned_manager.next_id, 0);
        assert_eq!(pinned_manager.buffer.len(), 0);

        let _ = pinned_manager.as_mut().poll(&mut cx);

        // After polling, the next notification ID and buffer size should be updated
        assert_eq!(pinned_manager.next_id, 2);
        assert_eq!(pinned_manager.buffer.len(), 2);
    }

    #[reth_concurrency::test]
    async fn exex_handle_new() {
        let provider_factory = create_test_provider_factory();
        init_genesis(&provider_factory).unwrap();
        let provider = BlockchainProvider::new(provider_factory).unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (mut exex_handle, _, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider,
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Check initial state
        assert_eq!(exex_handle.id, "test_exex");
        assert_eq!(exex_handle.next_notification_id, 0);

        // Setup two blocks for the chain commit notification
        let mut block1: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block1.set_hash(B256::repeat_byte(0x01));
        block1.set_block_number(10);

        let mut block2: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block2.set_hash(B256::repeat_byte(0x02));
        block2.set_block_number(11);

        // Setup a notification
        let notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![RecoveredBlock::default()],
                Default::default(),
                Default::default(),
            )),
        };

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        // Send a notification and ensure it's received correctly
        match exex_handle.send(&mut cx, &(22, notification.clone())) {
            Poll::Ready(Ok(())) => {
                let received_notification = notifications.next().await.unwrap().unwrap();
                assert_eq!(received_notification, notification);
            }
            Poll::Pending => panic!("Notification send is pending"),
            Poll::Ready(Err(e)) => panic!("Failed to send notification: {e:?}"),
        }

        // Ensure the notification ID was incremented
        assert_eq!(exex_handle.next_notification_id, 23);
    }

    #[reth_concurrency::test]
    async fn test_sends_commit_below_finished_height() {
        let provider_factory = create_test_provider_factory();
        init_genesis(&provider_factory).unwrap();
        let provider = BlockchainProvider::new(provider_factory).unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (mut exex_handle, _, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider,
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        // Set finished_height to a value higher than the block tip
        exex_handle.finished_height = Some(BlockNumHash::new(15, B256::random()));

        let mut block1: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
        block1.set_hash(B256::repeat_byte(0x01));
        block1.set_block_number(10);

        let notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![block1.clone()], Default::default(), Default::default())),
        };

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        // The commit is delivered even though the finished height covers it.
        match exex_handle.send(&mut cx, &(22, notification.clone())) {
            Poll::Ready(Ok(())) => {
                let received = notifications.next().now_or_never().flatten().unwrap().unwrap();
                assert_eq!(received, notification);
            }
            Poll::Pending | Poll::Ready(Err(_)) => {
                panic!("Notification should not be pending or fail");
            }
        }

        // Ensure the notification ID was still incremented
        assert_eq!(exex_handle.next_notification_id, 23);
    }

    #[reth_concurrency::test]
    async fn test_sends_commit_on_other_branch_below_finished_height() {
        let provider_factory = create_test_provider_factory();
        init_genesis(&provider_factory).unwrap();
        let provider = BlockchainProvider::new(provider_factory).unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (mut exex_handle, _, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider,
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        let block = |number, hash, parent_hash| {
            let mut block = RecoveredBlock::<reth_ethereum_primitives::Block>::default();
            block.set_block_number(number);
            block.set_hash(hash);
            block.set_parent_hash(parent_hash);
            block
        };
        let a2 = BlockNumHash::new(2, B256::repeat_byte(0xa2));
        let a5 = BlockNumHash::new(5, B256::repeat_byte(0xa5));
        let a3_to_a5 = vec![
            block(3, B256::repeat_byte(0xa3), a2.hash),
            block(4, B256::repeat_byte(0xa4), B256::repeat_byte(0xa3)),
            block(5, a5.hash, B256::repeat_byte(0xa4)),
        ];
        let b3 = block(3, B256::repeat_byte(0xb3), a2.hash);
        let b4 = block(4, B256::repeat_byte(0xb4), b3.hash());

        // The ExEx finished A5, then A3..A5 are reorged to B3.
        exex_handle.finished_height = Some(a5);
        let reorg = ExExNotification::ChainReorged {
            old: Arc::new(Chain::new(a3_to_a5, Default::default(), Default::default())),
            new: Arc::new(Chain::new(vec![b3], Default::default(), Default::default())),
        };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(exex_handle.send(&mut cx, &(0, reorg.clone())).is_ready());
        assert_eq!(notifications.next().await.unwrap().unwrap(), reorg);
        assert_eq!(exex_handle.finished_height, Some(a2));

        // B4 is not on the branch of A5, so it must be delivered.
        let commit = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![b4], Default::default(), Default::default())),
        };
        assert!(exex_handle.send(&mut cx, &(1, commit.clone())).is_ready());
        let received = notifications.next().now_or_never().expect("B4 must be delivered");
        assert_eq!(received.unwrap().unwrap(), commit);
    }

    /// A `FinishedHeight` the ExEx sent before receiving a reorg names a reverted block, so the
    /// manager must rewind or ignore it rather than skip the next commit of the new branch.
    #[reth_concurrency::test]
    async fn test_ignores_finished_height_sent_before_revert_received() -> eyre::Result<()> {
        // The ExEx reports A4 either while the reorg waits for a slot or after it's sent.
        for report_while_reorg_waits in [true, false] {
            let provider_factory = create_test_provider_factory();
            init_genesis(&provider_factory)?;
            let provider = BlockchainProvider::new(provider_factory)?;

            let temp_dir = tempfile::tempdir()?;
            let wal = Wal::new(temp_dir.path())?;

            let (exex_handle, events_tx, mut notifications) = ExExHandle::new(
                "test_exex".to_string(),
                Default::default(),
                provider.clone(),
                EthEvmConfig::mainnet(),
                wal.handle(),
            );
            let mut exex_manager = std::pin::pin!(ExExManager::new(
                provider,
                vec![exex_handle],
                10,
                wal,
                empty_finalized_header_stream()
            ));
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());

            let block = |number, hash, parent_hash| {
                let mut block = RecoveredBlock::<reth_ethereum_primitives::Block>::default();
                block.set_block_number(number);
                block.set_hash(hash);
                block.set_parent_hash(parent_hash);
                block
            };
            let chain =
                |blocks| Arc::new(Chain::new(blocks, Default::default(), Default::default()));
            let a2 = B256::repeat_byte(0xa2);
            let a3 = block(3, B256::repeat_byte(0xa3), a2);
            let a4 = block(4, B256::repeat_byte(0xa4), a3.hash());
            let b3 = block(3, B256::repeat_byte(0xb3), a2);
            let b4 = block(4, B256::repeat_byte(0xb4), b3.hash());
            let b3_num_hash = b3.num_hash();
            let fork_block = BlockNumHash::new(2, a2);

            // The ExEx processes A3 and reports it.
            let commit_a3 = ExExNotification::ChainCommitted { new: chain(vec![a3.clone()]) };
            exex_manager.handle().send(ExExNotificationSource::Pipeline, commit_a3.clone())?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(notifications.try_poll_next_unpin(&mut cx)?, Poll::Ready(Some(commit_a3)));
            events_tx.send(ExExEvent::FinishedHeight(a3.num_hash()))?;

            // A4 fills the channel, so the reorg of A3..A4 to B3 waits for a slot. The finished
            // height is rewound already, so the pruner keeps B3.
            let commit_a4 = ExExNotification::ChainCommitted { new: chain(vec![a4.clone()]) };
            let reorg = ExExNotification::ChainReorged {
                old: chain(vec![a3, a4.clone()]),
                new: chain(vec![b3]),
            };
            exex_manager.handle().send(ExExNotificationSource::Pipeline, commit_a4.clone())?;
            exex_manager.handle().send(ExExNotificationSource::Pipeline, reorg.clone())?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(exex_manager.exex_handles[0].finished_height, Some(fork_block));

            // The ExEx takes A4, which frees the slot for the reorg, and reports A4 before taking
            // the reorg.
            assert_eq!(notifications.try_poll_next_unpin(&mut cx)?, Poll::Ready(Some(commit_a4)));
            if report_while_reorg_waits {
                events_tx.send(ExExEvent::FinishedHeight(a4.num_hash()))?;
            }
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            if !report_while_reorg_waits {
                events_tx.send(ExExEvent::FinishedHeight(a4.num_hash()))?;
            }
            let commit_b4 = ExExNotification::ChainCommitted { new: chain(vec![b4]) };
            exex_manager.handle().send(ExExNotificationSource::Pipeline, commit_b4.clone())?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(exex_manager.exex_handles[0].finished_height, Some(fork_block));

            // B4 is at the height of the stale A4, so keeping A4 would skip it.
            assert_eq!(notifications.try_poll_next_unpin(&mut cx)?, Poll::Ready(Some(reorg)));
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(notifications.try_poll_next_unpin(&mut cx)?, Poll::Ready(Some(commit_b4)));

            // Once the ExEx has taken the reorg, its finished heights count again.
            events_tx.send(ExExEvent::FinishedHeight(b3_num_hash))?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(exex_manager.exex_handles[0].finished_height, Some(b3_num_hash));
        }

        Ok(())
    }

    /// The manager and an ExEx that reports every commit run as separate tasks, so a stale
    /// `FinishedHeight` for a reverted block can race the reorg without skipping the next commit.
    #[reth_concurrency::test]
    async fn concurrent_exex_receives_commit_after_reorg() -> eyre::Result<()> {
        let provider_factory = create_test_provider_factory();
        init_genesis(&provider_factory)?;
        let provider = BlockchainProvider::new(provider_factory)?;
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::new(temp_dir.path())?;
        let (exex_handle, events_tx, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let exex_manager =
            ExExManager::new(provider, vec![exex_handle], 10, wal, empty_finalized_header_stream());
        let manager_handle = exex_manager.handle();

        let block = |number, hash, parent_hash| {
            let mut block = RecoveredBlock::<reth_ethereum_primitives::Block>::default();
            block.set_block_number(number);
            block.set_hash(hash);
            block.set_parent_hash(parent_hash);
            block
        };
        let chain = |blocks| Arc::new(Chain::new(blocks, Default::default(), Default::default()));
        let a2 = B256::repeat_byte(0xa2);
        let a3 = block(3, B256::repeat_byte(0xa3), a2);
        let a4 = block(4, B256::repeat_byte(0xa4), a3.hash());
        let b3 = block(3, B256::repeat_byte(0xb3), a2);
        let b4 = block(4, B256::repeat_byte(0xb4), b3.hash());
        let sent = vec![
            ExExNotification::ChainCommitted { new: chain(vec![a3.clone()]) },
            ExExNotification::ChainCommitted { new: chain(vec![a4.clone()]) },
            ExExNotification::ChainReorged { old: chain(vec![a3, a4]), new: chain(vec![b3]) },
            ExExNotification::ChainCommitted { new: chain(vec![b4]) },
        ];

        spawn(exex_manager);
        let expected = sent.len();
        let exex = spawn(async move {
            let mut received = Vec::new();
            while received.len() < expected &&
                let Some(notification) = notifications.try_next().await?
            {
                if let Some(committed) = notification.committed_chain() {
                    // A real ExEx awaits its own work before reporting, so the manager may send
                    // the reorg first.
                    tokio::task::yield_now().await;
                    events_tx.send(ExExEvent::FinishedHeight(committed.tip().num_hash()))?;
                }
                received.push(notification);
            }
            eyre::Ok(received)
        });
        for notification in sent.clone() {
            manager_handle.send(ExExNotificationSource::Pipeline, notification)?;
        }

        let received = timeout(Duration::from_secs(10), exex).await?;
        assert_eq!(received??, sent);
        Ok(())
    }

    /// After a restart from a checkpoint on a dropped fork, a `FinishedHeight` the ExEx reports
    /// before taking the revert rebuilt from the WAL must not skip the canonical commit, whether
    /// the manager handles it before the ExEx sets its head or applied it before.
    #[reth_concurrency::test]
    async fn restart_stale_finished_height_does_not_skip_canonical_commit() -> eyre::Result<()> {
        for already_polled in [false, true] {
            let mut rng = generators::rng();
            let provider_factory = create_test_provider_factory();
            let genesis_hash = init_genesis(&provider_factory)?;
            let genesis = BlockNumHash::new(0, genesis_hash);
            let provider = BlockchainProvider::new(provider_factory)?;
            let temp_dir = tempfile::tempdir()?;
            let wal = Wal::new(temp_dir.path())?;

            // The ExEx processed A1..A2 before the node dropped that fork.
            let fork = random_block_range(
                &mut rng,
                1..=2,
                BlockRangeParams {
                    parent: Some(genesis_hash),
                    tx_count: 0..1,
                    ..Default::default()
                },
            );
            let fork = Arc::new(Chain::<EthPrimitives>::new(
                fork.into_iter()
                    .map(|block| block.try_recover().map_err(Into::into))
                    .collect::<eyre::Result<Vec<_>>>()?,
                Default::default(),
                Default::default(),
            ));
            let checkpoint = fork.tip().num_hash();
            let fork_commit = ExExNotification::ChainCommitted { new: fork };
            wal.commit(&fork_commit)?;

            let (exex_handle, events_tx, mut notifications) = ExExHandle::new(
                "test_exex".to_string(),
                genesis,
                provider.clone(),
                EthEvmConfig::mainnet(),
                wal.handle(),
            );
            let mut exex_manager = Box::pin(ExExManager::new(
                provider,
                vec![exex_handle],
                10,
                wal,
                empty_finalized_header_stream(),
            ));
            let manager_handle = exex_manager.handle();

            // The canonical chain B1..B2 reaches the tip of the dropped checkpoint.
            let canonical = random_block_range(
                &mut rng,
                1..=2,
                BlockRangeParams {
                    parent: Some(genesis_hash),
                    tx_count: 0..1,
                    ..Default::default()
                },
            );
            let canonical_commit = ExExNotification::ChainCommitted {
                new: Arc::new(Chain::new(
                    canonical
                        .into_iter()
                        .map(|block| block.try_recover().map_err(Into::into))
                        .collect::<eyre::Result<Vec<_>>>()?,
                    Default::default(),
                    Default::default(),
                )),
            };

            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let finished = manager_handle.finished_height();
            if already_polled {
                assert!(notifications.next().now_or_never().is_none());
            }
            events_tx.send(ExExEvent::FinishedHeight(checkpoint))?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            if already_polled {
                assert_eq!(*finished.borrow(), FinishedExExHeight::Height(checkpoint.number));
                notifications.set_with_head(ExExHead { block: checkpoint });
            }

            // On startup the manager can receive both the checkpoint and the new chain before
            // the ExEx configures its head.
            manager_handle.send(ExExNotificationSource::Pipeline, canonical_commit.clone())?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            if !already_polled {
                notifications.set_with_head(ExExHead { block: checkpoint });
            }
            assert_eq!(
                notifications.try_poll_next_unpin(&mut cx)?,
                Poll::Ready(Some(fork_commit.into_inverted()))
            );
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(*finished.borrow(), FinishedExExHeight::NotReady);
            assert_eq!(
                notifications.try_poll_next_unpin(&mut cx)?,
                Poll::Ready(Some(canonical_commit.clone()))
            );
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(exex_manager.exex_handles[0].finished_height, None);

            // Once the stream has checked the head, fresh progress is applied.
            let canonical_tip = canonical_commit.committed_chain().unwrap().tip().num_hash();
            events_tx.send(ExExEvent::FinishedHeight(canonical_tip))?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
            assert_eq!(*finished.borrow(), FinishedExExHeight::Height(canonical_tip.number));
        }
        Ok(())
    }

    // A headless ExEx can report its checkpoint before first polling its stream. The report is
    // held until that poll, and commits it covers are still delivered meanwhile.
    #[reth_concurrency::test]
    async fn headless_report_applies_after_first_poll() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let (mut manager, events, mut notifications) =
            single_exex_manager(Wal::new(temp_dir.path())?);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let updates = canonical_notifications(2);
        let checkpoint = updates[0].tip().num_hash();
        events.send(ExExEvent::FinishedHeight(checkpoint))?;
        for update in &updates {
            manager.handle().send(ExExNotificationSource::Pipeline, update.clone().into())?;
        }
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());

        assert_eq!(
            notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(updates[0].clone().into()))
        );
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(manager.exex_handles[0].finished_height, Some(checkpoint));
        Ok(())
    }

    // An ExEx that drops its stream before polling it must surface the closed channel, even
    // while its report is held.
    #[reth_concurrency::test]
    async fn closed_stream_with_held_report_errors() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let (mut manager, events, notifications) = single_exex_manager(Wal::new(temp_dir.path())?);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let update = canonical_notifications(1).remove(0);
        events.send(ExExEvent::FinishedHeight(update.tip().num_hash()))?;
        manager.handle().send(ExExNotificationSource::Pipeline, update.into())?;
        drop(notifications);
        assert!(matches!(Pin::new(&mut manager).poll(&mut cx), Poll::Ready(Err(_))));
        Ok(())
    }

    // Setting the same canonical head again before polling keeps the report sent in between.
    #[reth_concurrency::test]
    async fn same_unchecked_head_keeps_report() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let (mut manager, events, mut notifications) =
            single_exex_manager(Wal::new(temp_dir.path())?);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let genesis = BlockNumHash::new(0, B256::ZERO);
        manager.provider.add_header(genesis.hash, Default::default());
        let finished = manager.handle().finished_height();

        notifications.set_with_head(ExExHead { block: genesis });
        events.send(ExExEvent::FinishedHeight(genesis))?;
        notifications.set_with_head(ExExHead { block: genesis });
        assert!(notifications.try_poll_next_unpin(&mut cx)?.is_pending());
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(*finished.borrow(), FinishedExExHeight::Height(genesis.number));
        Ok(())
    }

    // A head set after the stream was polled is checked again. Its applied height is withdrawn
    // from pruning meanwhile, and restored once the head is found canonical.
    #[reth_concurrency::test]
    async fn recheck_restores_applied_height() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let (mut manager, events, mut notifications) =
            single_exex_manager(Wal::new(temp_dir.path())?);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let genesis = BlockNumHash::new(0, B256::ZERO);
        manager.provider.add_header(genesis.hash, Default::default());
        let finished = manager.handle().finished_height();

        assert!(notifications.try_poll_next_unpin(&mut cx)?.is_pending());
        events.send(ExExEvent::FinishedHeight(genesis))?;
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(*finished.borrow(), FinishedExExHeight::Height(genesis.number));

        notifications.set_with_head(ExExHead { block: genesis });
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(*finished.borrow(), FinishedExExHeight::NotReady);

        assert!(notifications.try_poll_next_unpin(&mut cx)?.is_pending());
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(*finished.borrow(), FinishedExExHeight::Height(genesis.number));
        Ok(())
    }

    // The stream reverts a canonical head above the node head it launched with, so a report of
    // that head must not skip the commits the ExEx then needs again.
    #[reth_concurrency::test]
    async fn checkpoint_above_launch_head_gets_commits_again() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let (mut manager, events, mut notifications) =
            single_exex_manager(Wal::new(temp_dir.path())?);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let updates = canonical_notifications(2);
        manager.provider.add_header(updates[0].tip().parent_hash(), Default::default());
        manager
            .provider
            .extend_headers(updates.iter().map(|n| (n.tip().hash(), n.tip().clone_header())));
        let checkpoint = updates[1].tip().num_hash();
        events.send(ExExEvent::FinishedHeight(checkpoint))?;
        for update in &updates {
            manager.handle().send(ExExNotificationSource::BlockchainTree, update.clone().into())?;
        }
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());

        notifications.set_with_head(ExExHead { block: checkpoint });
        let mut received = Vec::new();
        while let Poll::Ready(Some(notification)) = notifications.try_poll_next_unpin(&mut cx)? {
            received.push(notification);
            assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        }
        let commits = updates.into_iter().map(ExExNotification::from);
        let reverts = commits.clone().rev().map(ExExNotification::into_inverted);
        assert_eq!(received, reverts.chain(commits).collect::<Vec<_>>());
        Ok(())
    }

    /// The provider is already back on A when the ExEx reports A2, but the queued reorg
    /// to B still undoes that work. The ExEx must receive A2 again after switching back.
    #[reth_concurrency::test]
    async fn reorg_back_to_reported_tip_delivers_commit_again() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let (mut manager, events, mut notifications) =
            single_exex_manager(Wal::new(temp_dir.path())?);
        let handle = manager.handle();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let updates = canonical_notifications(2);
        let a1 = updates[0].tip();
        let a2 = updates[1].tip();
        let b1 = random_block(
            &mut generators::rng(),
            1,
            BlockParams { parent: Some(a1.parent_hash()), tx_count: Some(0), ..Default::default() },
        )
        .try_recover()?;
        let chain = |blocks| Arc::new(Chain::new(blocks, Default::default(), Default::default()));
        let a = chain(vec![a1.clone(), a2.clone()]);
        let b = chain(vec![b1]);
        let initial = ExExNotification::ChainCommitted { new: a.clone() };
        let to_b = ExExNotification::ChainReorged { old: a, new: b.clone() };
        let to_a = ExExNotification::ChainReorged { old: b, new: updates[0].committed() };
        let commit = ExExNotification::from(updates[1].clone());
        manager
            .provider
            .extend_headers(updates.iter().map(|n| (n.tip().hash(), n.tip().clone_header())));
        for notification in [&initial, &to_b, &to_a, &commit] {
            handle.send(ExExNotificationSource::BlockchainTree, notification.clone())?;
        }
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(notifications.try_poll_next_unpin(&mut cx)?, Poll::Ready(Some(initial)));
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        events.send(ExExEvent::FinishedHeight(a2.num_hash()))?;
        for expected in [to_b, to_a, commit] {
            assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
            assert_eq!(notifications.try_poll_next_unpin(&mut cx)?, Poll::Ready(Some(expected)));
        }
        Ok(())
    }

    // A head check that ends while a sent revert is still unacknowledged must not apply the held
    // report, because the revert undoes it.
    #[reth_concurrency::test]
    async fn head_check_keeps_report_held_before_sent_revert() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let (mut manager, events, mut notifications) =
            single_exex_manager(Wal::new(temp_dir.path())?);
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let update = canonical_notifications(1).remove(0);
        let revert = ExExNotification::ChainReverted { old: update.committed() };

        events.send(ExExEvent::FinishedHeight(update.tip().num_hash()))?;
        manager.handle().send(ExExNotificationSource::Pipeline, revert.clone())?;
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());

        // The first poll ends the head check, then takes the revert.
        assert_eq!(notifications.try_poll_next_unpin(&mut cx)?, Poll::Ready(Some(revert)));
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(manager.exex_handles[0].finished_height, None);
        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_sends_chain_reorged_notification() {
        let provider_factory = create_test_provider_factory();
        init_genesis(&provider_factory).unwrap();
        let provider = BlockchainProvider::new(provider_factory).unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (mut exex_handle, _, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider,
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        let notification = ExExNotification::ChainReorged {
            old: Arc::new(Chain::default()),
            new: Arc::new(Chain::default()),
        };

        // Even if the finished height is higher than the tip of the new chain, the reorg
        // notification should be received
        exex_handle.finished_height = Some(BlockNumHash::new(u64::MAX, B256::random()));

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        // Send the notification
        match exex_handle.send(&mut cx, &(22, notification.clone())) {
            Poll::Ready(Ok(())) => {
                let received_notification = notifications.next().await.unwrap().unwrap();
                assert_eq!(received_notification, notification);
            }
            Poll::Pending | Poll::Ready(Err(_)) => {
                panic!("Notification should not be pending or fail")
            }
        }

        // Ensure the notification ID was incremented
        assert_eq!(exex_handle.next_notification_id, 23);
    }

    #[reth_concurrency::test]
    async fn test_sends_chain_reverted_notification() {
        let provider_factory = create_test_provider_factory();
        init_genesis(&provider_factory).unwrap();
        let provider = BlockchainProvider::new(provider_factory).unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (mut exex_handle, _, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider,
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        let notification = ExExNotification::ChainReverted { old: Arc::new(Chain::default()) };

        // Even if the finished height is higher than the tip of the new chain, the reorg
        // notification should be received
        exex_handle.finished_height = Some(BlockNumHash::new(u64::MAX, B256::random()));

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        // Send the notification
        match exex_handle.send(&mut cx, &(22, notification.clone())) {
            Poll::Ready(Ok(())) => {
                let received_notification = notifications.next().await.unwrap().unwrap();
                assert_eq!(received_notification, notification);
            }
            Poll::Pending | Poll::Ready(Err(_)) => {
                panic!("Notification should not be pending or fail")
            }
        }

        // Ensure the notification ID was incremented
        assert_eq!(exex_handle.next_notification_id, 23);
    }

    #[reth_concurrency::test]
    async fn test_exex_wal() -> eyre::Result<()> {
        reth_tracing::init_test_tracing();

        let mut rng = generators::rng();

        let provider_factory = create_test_provider_factory();
        let genesis_hash = init_genesis(&provider_factory).unwrap();
        let genesis_block = provider_factory
            .sealed_block_with_senders(genesis_hash.into(), TransactionVariant::NoHash)
            .unwrap()
            .ok_or_else(|| eyre::eyre!("genesis block not found"))?;

        let block = random_block(
            &mut rng,
            genesis_block.number + 1,
            BlockParams { parent: Some(genesis_hash), ..Default::default() },
        )
        .try_recover()
        .unwrap();
        let provider_rw = provider_factory.database_provider_rw().unwrap();
        provider_rw.insert_block(&block).unwrap();
        provider_rw.commit().unwrap();

        let provider = BlockchainProvider::new(provider_factory).unwrap();

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();

        let (exex_handle, events_tx, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        let genesis_notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(
                vec![genesis_block.clone()],
                Default::default(),
                Default::default(),
            )),
        };
        let notification = ExExNotification::ChainCommitted {
            new: Arc::new(Chain::new(vec![block.clone()], Default::default(), Default::default())),
        };

        let (finalized_headers_tx, rx) = watch::channel(None);
        finalized_headers_tx.send(Some(genesis_block.clone_sealed_header()))?;
        let finalized_header_stream = ForkChoiceStream::new(rx);

        let mut exex_manager = std::pin::pin!(ExExManager::new(
            provider,
            vec![exex_handle],
            2,
            wal,
            finalized_header_stream
        ));

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        exex_manager
            .handle()
            .send(ExExNotificationSource::Pipeline, genesis_notification.clone())?;
        exex_manager.handle().send(ExExNotificationSource::BlockchainTree, notification.clone())?;

        assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
        assert_eq!(
            notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(genesis_notification))
        );
        assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
        assert_eq!(
            notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(notification.clone()))
        );
        // WAL shouldn't contain the genesis notification, because it's finalized
        assert_eq!(
            exex_manager.wal.iter_notifications()?.collect::<WalResult<Vec<_>>>()?,
            std::slice::from_ref(&notification)
        );

        finalized_headers_tx.send(Some(block.clone_sealed_header()))?;
        assert!(exex_manager.as_mut().poll(&mut cx).is_pending());
        // WAL isn't finalized because the ExEx didn't emit the `FinishedHeight` event
        assert_eq!(
            exex_manager.wal.iter_notifications()?.collect::<WalResult<Vec<_>>>()?,
            std::slice::from_ref(&notification)
        );

        // Send a `FinishedHeight` event with a non-canonical block
        events_tx
            .send(ExExEvent::FinishedHeight((rng.random::<u64>(), rng.random::<B256>()).into()))
            .unwrap();

        finalized_headers_tx.send(Some(block.clone_sealed_header()))?;
        assert!(exex_manager.as_mut().poll(&mut cx).is_pending());
        // WAL isn't finalized because the ExEx emitted a `FinishedHeight` event with a
        // non-canonical block
        assert_eq!(
            exex_manager.wal.iter_notifications()?.collect::<WalResult<Vec<_>>>()?,
            std::slice::from_ref(&notification)
        );

        // Send a `FinishedHeight` event with a canonical block
        events_tx.send(ExExEvent::FinishedHeight(block.num_hash())).unwrap();

        finalized_headers_tx.send(Some(block.clone_sealed_header()))?;
        assert!(exex_manager.as_mut().poll(&mut cx).is_pending());
        // WAL is finalized
        assert_eq!(exex_manager.wal.iter_notifications()?.next().transpose()?, None);

        Ok(())
    }

    // A reorged-out block stays on disk until persistence removes it. An ExEx that finished such
    // a block is not on the canonical chain, so the WAL must keep the commits it may revert.
    #[reth_concurrency::test]
    async fn test_exex_wal_not_finalized_on_reorged_out_height() -> eyre::Result<()> {
        // A new chain longer than the old one hides the old block at the same height, and a
        // shorter one leaves the old block above the canonical head.
        for (new_len, finalized_index) in [(3, 1), (1, 0)] {
            let mut rng = generators::rng();
            let (provider_factory, in_memory_state_writer) =
                create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
            let genesis_hash = init_genesis(&provider_factory)?;
            let block_range = |rng: &mut _, range| {
                random_block_range(
                    rng,
                    range,
                    BlockRangeParams {
                        parent: Some(genesis_hash),
                        tx_count: 0..1,
                        ..Default::default()
                    },
                )
                .into_iter()
                .map(|block| block.try_recover())
                .collect::<Result<Vec<_>, _>>()
            };
            let old_blocks = block_range(&mut rng, 1..=2)?;
            let new_blocks = block_range(&mut rng, 1..=new_len)?;

            // The old blocks are persisted, and the new chain is canonical in memory.
            let provider_rw = provider_factory.database_provider_rw()?;
            for block in &old_blocks {
                provider_rw.insert_block(block)?;
            }
            provider_rw.commit()?;
            let mut canonical_in_memory_state_writer = CanonicalInMemoryStateWriter::new(
                provider_factory.chain_info_headers()?,
                in_memory_state_writer,
            );
            let provider = BlockchainProvider::with_canonical_in_memory_state(
                provider_factory,
                canonical_in_memory_state_writer.canonical_in_memory_state().clone(),
            );
            canonical_in_memory_state_writer.update_chain(NewCanonicalChain::Commit {
                new: new_blocks
                    .iter()
                    .map(|block| ExecutedBlock {
                        recovered_block: Arc::new(block.clone()),
                        ..Default::default()
                    })
                    .collect(),
            });

            let temp_dir = tempfile::tempdir()?;
            let wal = Wal::new(temp_dir.path())?;
            let (exex_handle, events_tx, mut notifications) = ExExHandle::new(
                "test_exex".to_string(),
                BlockNumHash::new(0, genesis_hash),
                provider.clone(),
                EthEvmConfig::mainnet(),
                wal.handle(),
            );
            let (finalized_headers_tx, rx) = watch::channel(None);
            let mut exex_manager = std::pin::pin!(ExExManager::new(
                provider,
                vec![exex_handle],
                2,
                wal,
                ForkChoiceStream::new(rx)
            ));
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());

            // The ExEx processes one commit per old block and finishes the old tip.
            let old_notifications = old_blocks
                .iter()
                .map(|block| ExExNotification::ChainCommitted {
                    new: Arc::new(Chain::new(
                        vec![block.clone()],
                        Default::default(),
                        Default::default(),
                    )),
                })
                .collect::<Vec<_>>();
            for notification in &old_notifications {
                exex_manager
                    .handle()
                    .send(ExExNotificationSource::BlockchainTree, notification.clone())?;
                assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());
                assert_eq!(
                    notifications.try_poll_next_unpin(&mut cx)?,
                    Poll::Ready(Some(notification.clone()))
                );
            }
            events_tx.send(ExExEvent::FinishedHeight(old_blocks[1].num_hash()))?;
            finalized_headers_tx.send(Some(new_blocks[finalized_index].clone_sealed_header()))?;
            assert!(exex_manager.as_mut().poll(&mut cx)?.is_pending());

            assert_eq!(
                *exex_manager.handle().finished_height().borrow(),
                FinishedExExHeight::Height(2)
            );
            assert_eq!(
                exex_manager.wal.iter_notifications()?.collect::<WalResult<Vec<_>>>()?,
                old_notifications
            );
        }

        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_deadlock_manager_wakes_after_buffer_clears() {
        // This test simulates the scenario where the buffer fills up, ingestion pauses,
        // and then space clears. We verify the manager wakes up to process pending items.

        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let provider_factory = create_test_provider_factory();
        init_genesis(&provider_factory).unwrap();
        let provider = BlockchainProvider::new(provider_factory.clone()).unwrap();

        // 1. Setup Manager with Capacity = 1
        let (exex_handle, _, mut notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider,
            EthEvmConfig::mainnet(),
            wal.handle(),
        );

        let max_capacity = 2;
        let exex_manager = ExExManager::new(
            provider_factory,
            vec![exex_handle],
            max_capacity,
            wal,
            empty_finalized_header_stream(),
        );

        let manager_handle = exex_manager.handle();

        // Spawn manager in background so it runs continuously
        reth_concurrency::_async::spawn(async move {
            exex_manager.await.ok();
        });

        // Helper to create notifications
        let mut rng = generators::rng();
        let mut make_notif = |id: u64| {
            let block = random_block(&mut rng, id, BlockParams::default()).try_recover().unwrap();
            ExExNotification::ChainCommitted {
                new: Arc::new(Chain::new(vec![block], Default::default(), Default::default())),
            }
        };

        manager_handle.send(ExExNotificationSource::Pipeline, make_notif(1)).unwrap();

        // Send the "Stuck" Item (Notification #100).
        // At this point, the buffer is full (buffer_full=true), so this item waits in the
        // manager's queue.
        manager_handle.send(ExExNotificationSource::Pipeline, make_notif(100)).unwrap();

        // 3. Relieve Pressure
        // We consume items from the ExEx.
        // As we pull items out, the ExEx frees space -> Manager sends buffered item -> Manager
        // frees space. Once Manager frees space, the FIX (wake_by_ref) should trigger,
        // causing it to read Notif #100.

        // Consume the jam
        let _ = notifications.next().await.unwrap();

        // 4. Assert No Deadlock
        // We expect Notification #100 next.
        // If the wake_by_ref fix is missing, this will Time Out because the manager is sleeping
        // despite having empty buffer.
        let result = reth_concurrency::_async::time::timeout(
            std::time::Duration::from_secs(1),
            notifications.next(),
        )
        .await;

        assert!(
            result.is_ok(),
            "Deadlock detected! Manager failed to wake up and process Pending Item #100."
        );
    }

    fn canonical_notifications(count: u64) -> Vec<CanonStateNotification> {
        random_block_range(
            &mut generators::rng(),
            1..=count,
            BlockRangeParams { tx_count: 0..1, ..Default::default() },
        )
        .into_iter()
        .map(|block| CanonStateNotification::Commit {
            new: Arc::new(Chain::new(
                vec![block.try_recover().unwrap()],
                Default::default(),
                Default::default(),
            )),
        })
        .collect()
    }

    // A real notification stream lets tests drive the manager through the ExEx event channel.
    fn single_exex_manager(
        wal: Wal,
    ) -> (
        ExExManager<MockEthProvider, EthPrimitives>,
        UnboundedSender<ExExEvent>,
        ExExNotifications<MockEthProvider, EthEvmConfig>,
    ) {
        let provider = MockEthProvider::default();
        let (exex, events, notifications) = ExExHandle::new(
            "test_exex".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let manager =
            ExExManager::new(provider, vec![exex], 10, wal, empty_finalized_header_stream());
        (manager, events, notifications)
    }

    fn canonical_manager(wal: Wal) -> ExExManager<MockEthProvider, EthPrimitives> {
        ExExManager::new(
            MockEthProvider::default(),
            vec![],
            1,
            wal,
            empty_finalized_header_stream(),
        )
    }

    #[reth_concurrency::test]
    async fn test_canonical_notifications_survive_backpressure() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::new(temp_dir.path())?;
        let provider = MockEthProvider::<EthPrimitives>::default();
        let (first, first_events, mut first_notifications) = ExExHandle::new(
            "first".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let (second, second_events, mut second_notifications) = ExExHandle::new(
            "second".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let mut manager = ExExManager::new(
            provider,
            vec![first, second],
            2,
            wal,
            empty_finalized_header_stream(),
        );
        let canonical = manager.handle();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let mut updates = canonical_notifications(16);

        let old = updates.last().unwrap().committed();
        let mut rng = generators::rng();
        let replacement = random_block(
            &mut rng,
            old.first().number(),
            BlockParams { parent: Some(old.first().parent_hash()), ..Default::default() },
        )
        .try_recover()?;
        let new = Arc::new(Chain::new(vec![replacement], Default::default(), Default::default()));
        updates.push(CanonStateNotification::Reorg { old: old.clone(), new: new.clone() });
        updates.push(CanonStateNotification::Reorg { old: new, new: old });
        let live_parent = updates.last().unwrap().tip().num_hash();

        // Neither consumer is polled between manager polls, so the manager must keep receiving
        // tree notifications with its two-entry buffer full.
        for chunk in updates.chunks(4) {
            for update in chunk {
                canonical.send(ExExNotificationSource::BlockchainTree, update.clone().into())?;
            }
            assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
            assert!(manager.buffer.len() <= manager.max_capacity);
            tokio::task::yield_now().await;
        }
        assert!(!manager.queued_notifications.is_empty());
        let expected = updates.into_iter().map(ExExNotification::from).collect::<Vec<_>>();
        assert_eq!(manager.wal.iter_notifications()?.collect::<WalResult<Vec<_>>>()?, expected);

        // The faster consumer can advance, but the slower one still holds the shared buffer.
        assert_eq!(
            first_notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(expected[0].clone()))
        );
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert!(!manager.queued_notifications.is_empty());

        // No further canonical update is needed to drain the entire queue.
        let mut finished_height = manager.handle().finished_height();
        reth_concurrency::_async::spawn(manager);
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            for (index, notification) in expected.iter().enumerate() {
                if index > 0 {
                    assert_eq!(first_notifications.try_next().await?, Some(notification.clone()));
                }
                assert_eq!(second_notifications.try_next().await?, Some(notification.clone()));
            }
            eyre::Ok(())
        })
        .await??;

        let block = random_block(
            &mut rng,
            live_parent.number + 1,
            BlockParams { parent: Some(live_parent.hash), ..Default::default() },
        )
        .try_recover()?;
        let live = CanonStateNotification::<EthPrimitives>::Commit {
            new: Arc::new(Chain::new(vec![block], Default::default(), Default::default())),
        };
        let live_head = live.tip().num_hash();
        canonical.send(ExExNotificationSource::BlockchainTree, live.clone().into())?;
        let live = ExExNotification::from(live);
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            assert_eq!(first_notifications.try_next().await?, Some(live.clone()));
            assert_eq!(second_notifications.try_next().await?, Some(live));
            eyre::Ok(())
        })
        .await??;
        assert_eq!(first_notifications.try_poll_next_unpin(&mut cx)?, Poll::Pending);
        assert_eq!(second_notifications.try_poll_next_unpin(&mut cx)?, Poll::Pending);

        // Persisting and delivering notifications never acknowledges work for the consumers.
        assert_eq!(*finished_height.borrow(), FinishedExExHeight::NotReady);
        first_events.send(ExExEvent::FinishedHeight(live_head))?;
        second_events.send(ExExEvent::FinishedHeight(live_head))?;
        reth_concurrency::_async::time::timeout(
            Duration::from_secs(10),
            finished_height
                .wait_for(|height| *height == FinishedExExHeight::Height(live_head.number)),
        )
        .await??;
        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_canonical_notifications_follow_queued_handle_notifications() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::new(temp_dir.path())?;
        let provider = MockEthProvider::<EthPrimitives>::default();
        let (exex, _, mut notifications) = ExExHandle::new(
            "exex".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let mut manager =
            ExExManager::new(provider, vec![exex], 1, wal, empty_finalized_header_stream());
        let canonical = manager.handle();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let updates = canonical_notifications(3);
        let expected = updates.iter().cloned().map(ExExNotification::from).collect::<Vec<_>>();

        // The second pipeline notification is queued because the buffer is full, and the tree
        // notification arrives after it.
        for notification in &expected[..2] {
            manager.handle.send(ExExNotificationSource::Pipeline, notification.clone())?;
        }
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        canonical.send(ExExNotificationSource::BlockchainTree, updates[2].clone().into())?;
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());

        reth_concurrency::_async::spawn(manager);
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            for notification in expected {
                assert_eq!(notifications.try_next().await?, Some(notification));
            }
            eyre::Ok(())
        })
        .await??;
        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_canonical_wal_finalization_keeps_queued_notifications() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::<EthPrimitives>::new(temp_dir.path())?;
        let (finalized, finalized_receiver) = watch::channel(None);
        let mut manager = ExExManager::new(
            MockEthProvider::<EthPrimitives>::default(),
            vec![],
            1,
            wal,
            ForkChoiceStream::new(finalized_receiver),
        );
        let canonical = manager.handle();
        let updates = canonical_notifications(3);
        let header = updates.last().unwrap().tip().clone_sealed_header();
        let expected = updates.iter().cloned().map(ExExNotification::from).collect::<Vec<_>>();
        for update in updates {
            canonical.send(ExExNotificationSource::BlockchainTree, update.into())?;
        }
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert!(matches!(
            manager.queued_notifications.make_contiguous(),
            [QueuedNotification::Wal(1), QueuedNotification::Wal(2)]
        ));

        // Only the notification that already left the queue is finalized.
        finalized.send(Some(header))?;
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(
            manager.wal.iter_notifications()?.collect::<WalResult<Vec<_>>>()?,
            expected[1..]
        );
        assert!(matches!(
            manager.queued_notifications.make_contiguous(),
            [QueuedNotification::Wal(2)]
        ));
        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_canonical_wal_commit_error() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let directory = temp_dir.path().join("wal");
        let mut manager = canonical_manager(Wal::new(&directory)?);
        let canonical = manager.handle();
        canonical.send(
            ExExNotificationSource::BlockchainTree,
            canonical_notifications(1).remove(0).into(),
        )?;
        reth_fs_util::remove_dir_all(&directory)?;

        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let Poll::Ready(Err(error)) = Pin::new(&mut manager).poll(&mut cx) else {
            panic!("expected WAL commit failure")
        };
        assert!(matches!(error.downcast_ref::<WalError>(), Some(WalError::FsPathError(_))));
        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_canonical_wal_missing_entry() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let mut manager = canonical_manager(Wal::new(temp_dir.path())?);
        let canonical = manager.handle();
        for update in canonical_notifications(2) {
            canonical.send(ExExNotificationSource::BlockchainTree, update.into())?;
        }
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        reth_fs_util::remove_file(temp_dir.path().join("1.wal"))?;

        let Poll::Ready(Err(error)) = Pin::new(&mut manager).poll(&mut cx) else {
            panic!("expected missing WAL entry")
        };
        assert!(matches!(error.downcast_ref::<WalError>(), Some(WalError::FileNotFound(1))));
        Ok(())
    }

    #[reth_concurrency::test]
    async fn test_capacity_accounts_for_queued_notifications() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::new(temp_dir.path())?;
        let provider = MockEthProvider::<EthPrimitives>::default();
        let (exex, _, mut notifications) = ExExHandle::new(
            "exex".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let mut manager =
            ExExManager::new(provider, vec![exex], 2, wal, empty_finalized_header_stream());
        let mut handle = manager.handle();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let updates = canonical_notifications(4);
        let expected = updates.iter().cloned().map(ExExNotification::from).collect::<Vec<_>>();

        for update in updates {
            handle.send(ExExNotificationSource::BlockchainTree, update.into())?;
        }

        // Two notifications enter the buffer and two are queued. Delivering the first shrinks the
        // buffer below max_capacity, but capacity must remain zero while notifications are queued.
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(manager.buffer.len(), 1);
        assert_eq!(manager.queued_notifications.len(), 2);
        assert_eq!(handle.capacity(), 0);
        assert!(!handle.has_capacity());
        assert!(handle.poll_ready(&mut cx).is_pending());

        // Draining one notification refills the buffer from the queue and delivers the second,
        // leaving one buffered and one queued (still at max_capacity).
        assert_eq!(
            notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(expected[0].clone()))
        );
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(manager.buffer.len(), 1);
        assert_eq!(manager.queued_notifications.len(), 1);
        assert_eq!(handle.capacity(), 0);
        assert!(!handle.has_capacity());
        assert!(handle.poll_ready(&mut cx).is_pending());

        // Draining another empties the queue and leaves one slot free in the buffer.
        assert_eq!(
            notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(expected[1].clone()))
        );
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(manager.buffer.len(), 1);
        assert!(manager.queued_notifications.is_empty());
        assert_eq!(handle.capacity(), 1);
        assert!(handle.has_capacity());
        assert!(handle.poll_ready(&mut cx).is_ready());

        assert_eq!(
            notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(expected[2].clone()))
        );
        assert!(Pin::new(&mut manager).poll(&mut cx)?.is_pending());
        assert_eq!(handle.capacity(), 2);
        assert_eq!(
            notifications.try_poll_next_unpin(&mut cx)?,
            Poll::Ready(Some(expected[3].clone()))
        );
        Ok(())
    }

    /// The manager delivers every buffered notification while the buffer has room and the `ExEx`
    /// sends no event, so only the reads of the `ExEx` wake it.
    #[reth_concurrency::test]
    async fn test_delivers_buffered_notifications_to_silent_exex() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let wal = Wal::new(temp_dir.path())?;
        let provider = MockEthProvider::<EthPrimitives>::default();
        let (exex, _events, mut notifications) = ExExHandle::new(
            "exex".to_string(),
            Default::default(),
            provider.clone(),
            EthEvmConfig::mainnet(),
            wal.handle(),
        );
        let manager =
            ExExManager::new(provider, vec![exex], 16, wal, empty_finalized_header_stream());
        let canonical = manager.handle();
        let updates = canonical_notifications(3);
        for update in &updates {
            canonical.send(ExExNotificationSource::BlockchainTree, update.clone().into())?;
        }

        reth_concurrency::_async::spawn(manager);
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            for update in updates {
                assert_eq!(notifications.try_next().await?, Some(ExExNotification::from(update)));
            }
            eyre::Ok(())
        })
        .await??;
        Ok(())
    }

    #[test]
    fn test_prefix_buffer_retirement_physically_wrapped_edge_cases() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let evm_config = EthEvmConfig::mainnet();

        let make_notif = |num: u64| {
            let mut block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
            block.set_hash(B256::from(alloy_primitives::U256::from(num)));
            block.set_block_number(num);
            ExExNotification::ChainCommitted {
                new: Arc::new(Chain::new(vec![block], Default::default(), Default::default())),
            }
        };

        // Test physically wrapped VecDeque (`!s1.is_empty() && !s2.is_empty()` for all n >= 2)
        // across k=0, k=1, k=N/2, k=N, min_id=0, min_id=usize::MAX, and gapped monotonic IDs.
        for &(max_cap, n, k, stride, min_id_override) in &[
            (32usize, 0usize, 0usize, 1usize, None),
            (32, 1, 0, 1, None),
            (32, 1, 1, 1, None),
            (32, 2, 0, 1, None),
            (32, 2, 1, 1, None),
            (32, 2, 2, 1, None),
            (32, 8, 0, 1, None),
            (32, 8, 1, 1, None),
            (32, 8, 4, 1, None),
            (32, 8, 8, 1, None),
            (32, 8, 0, 1, Some(0)),
            (32, 24, 0, 1, None),
            (32, 24, 1, 1, None),
            (32, 24, 12, 1, None),
            (32, 24, 24, 1, None),
            (32, 32, 0, 1, None),
            (32, 32, 1, 1, None),
            (32, 32, 16, 1, None),
            (32, 32, 32, 1, None),
            (32, 32, 16, 3, None),
            (32, 32, 16, 3, Some(100 + 16 * 3 - 1)),
            (64, 64, 64, 1, Some(usize::MAX)),
        ] {
            let (h_ref, _, _n_ref) = ExExHandle::new(
                "test_exex".to_string(),
                Default::default(),
                (),
                evm_config.clone(),
                wal.handle(),
            );
            let (h_new, _, _n_new) = ExExHandle::new(
                "test_exex".to_string(),
                Default::default(),
                (),
                evm_config.clone(),
                wal.handle(),
            );
            let mut mgr_ref = ExExManager::new(
                (),
                vec![h_ref],
                max_cap,
                wal.clone(),
                empty_finalized_header_stream(),
            );
            let mut mgr_new = ExExManager::new(
                (),
                vec![h_new],
                max_cap,
                wal.clone(),
                empty_finalized_header_stream(),
            );
            let start_id = 100usize;
            for mgr in [&mut mgr_ref, &mut mgr_new] {
                let cap = mgr.buffer.capacity();
                assert!(cap >= n, "VecDeque capacity {cap} < n {n}");
                if n >= 2 {
                    // Advance `head` to `cap - n/2` so pushing `n` items splits across both halves
                    // of the ring buffer (`!s1.is_empty() && !s2.is_empty()`).
                    let wrap = cap - (n / 2).max(1);
                    let dummy = make_notif(0);
                    for i in 0..wrap {
                        mgr.buffer.push_back((i, dummy.clone()));
                        mgr.buffer.pop_front();
                    }
                }
                for i in 0..n {
                    mgr.buffer.push_back((start_id + i * stride, make_notif((i + 1) as u64)));
                }
                if n >= 2 {
                    let (s1, s2) = mgr.buffer.as_slices();
                    assert!(
                        !s1.is_empty() && !s2.is_empty(),
                        "expected physically wrapped VecDeque for max_cap={max_cap}, n={n}, cap={cap}"
                    );
                }
                mgr.min_id = start_id;
                mgr.next_id = start_id + n * stride;
            }
            let min_id = min_id_override.unwrap_or(start_id + k * stride);
            mgr_ref.buffer.retain(|&(id, _)| id >= min_id);
            mgr_ref.min_id = min_id;
            mgr_new.retire_processed_prefix(min_id);
            assert_eq!(mgr_ref.min_id, mgr_new.min_id);
            assert_eq!(mgr_ref.buffer, mgr_new.buffer);
        }
    }

    #[test]
    fn test_prefix_buffer_retirement_rollover_parity() {
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::<EthPrimitives>::new(temp_dir.path()).unwrap();

        let make_notif = |num: u64| {
            let mut block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
            block.set_hash(B256::from(alloy_primitives::U256::from(num)));
            block.set_block_number(num);
            ExExNotification::ChainCommitted {
                new: Arc::new(Chain::new(vec![block], Default::default(), Default::default())),
            }
        };

        let check_case = |ids: &[usize], min_id: usize, force_wrap: bool| {
            let cap = ids.len().max(4).next_power_of_two();
            let mut mgr_ref =
                ExExManager::new((), Vec::new(), cap, wal.clone(), empty_finalized_header_stream());
            let mut mgr_new =
                ExExManager::new((), Vec::new(), cap, wal.clone(), empty_finalized_header_stream());
            for mgr in [&mut mgr_ref, &mut mgr_new] {
                if force_wrap && ids.len() >= 2 {
                    let buf_cap = mgr.buffer.capacity();
                    let wrap = buf_cap - (ids.len() / 2).max(1);
                    let dummy = make_notif(0);
                    for i in 0..wrap {
                        mgr.buffer.push_back((i, dummy.clone()));
                        mgr.buffer.pop_front();
                    }
                }
                for (idx, &id) in ids.iter().enumerate() {
                    mgr.buffer.push_back((id, make_notif((idx + 1) as u64)));
                }
                if force_wrap && ids.len() >= 2 {
                    let (s1, s2) = mgr.buffer.as_slices();
                    assert!(!s1.is_empty() && !s2.is_empty());
                }
            }
            mgr_ref.buffer.retain(|&(id, _)| id >= min_id);
            mgr_ref.min_id = min_id;
            mgr_new.retire_processed_prefix(min_id);
            assert_eq!(mgr_ref.min_id, mgr_new.min_id, "ids={ids:?} min_id={min_id}");
            assert_eq!(mgr_ref.buffer, mgr_new.buffer, "ids={ids:?} min_id={min_id}");
        };

        // Explicit rollover counterexamples (unwrapped and physically wrapped)
        for &wrap in &[false, true] {
            for &min_id in &[0usize, 1, 2, usize::MAX - 2, usize::MAX - 1, usize::MAX] {
                check_case(&[usize::MAX], min_id, wrap);
                check_case(&[0], min_id, wrap);
                check_case(&[usize::MAX, 0], min_id, wrap);
                check_case(&[usize::MAX - 1, usize::MAX, 0, 1], min_id, wrap);
                check_case(&[usize::MAX, usize::MAX - 1, usize::MAX], min_id, wrap);
                check_case(&[usize::MAX - 2, usize::MAX - 1, usize::MAX, 0, 1, 2], min_id, wrap);
            }
        }

        // Deterministic state-machine rollover fuzz around `usize::MAX - 4` across capacities.
        // Uses wrapping `next_id` increments and arbitrary `min_id` thresholds, asserting exact
        // step-by-step parity with `VecDeque::retain(|&(id, _)| id >= min_id)`.
        let thresholds = [
            0usize,
            1,
            2,
            3,
            4,
            usize::MAX - 5,
            usize::MAX - 4,
            usize::MAX - 3,
            usize::MAX - 2,
            usize::MAX - 1,
            usize::MAX,
        ];
        for &cap in &[4usize, 8, 16, 32] {
            let mut mgr_ref =
                ExExManager::new((), Vec::new(), cap, wal.clone(), empty_finalized_header_stream());
            let mut mgr_new =
                ExExManager::new((), Vec::new(), cap, wal.clone(), empty_finalized_header_stream());
            let mut next_id = usize::MAX - 4;
            let mut seq = 1u64;
            let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (cap as u64);
            for _ in 0..2_000 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                if (rng & 3) != 0 && mgr_ref.buffer.len() < cap {
                    let notif = make_notif(seq);
                    seq += 1;
                    mgr_ref.buffer.push_back((next_id, notif.clone()));
                    mgr_new.buffer.push_back((next_id, notif));
                    next_id = next_id.wrapping_add(1);
                } else {
                    let min_id = thresholds[(rng as usize) % thresholds.len()];
                    mgr_ref.buffer.retain(|&(id, _)| id >= min_id);
                    mgr_ref.min_id = min_id;
                    mgr_new.retire_processed_prefix(min_id);
                    assert_eq!(mgr_ref.min_id, mgr_new.min_id);
                    assert_eq!(mgr_ref.buffer, mgr_new.buffer);
                }
            }
        }
    }

    #[test]
    fn test_prefix_buffer_retirement_public_poll_physical_wrap() {
        use futures::Stream;
        let temp_dir = tempfile::tempdir().unwrap();
        let wal = Wal::new(temp_dir.path()).unwrap();
        let provider = MockEthProvider::default();
        let evm_config = EthEvmConfig::mainnet();
        let (handle, _events, mut notifications) = ExExHandle::new(
            "wrap_exex".to_string(),
            Default::default(),
            provider.clone(),
            evm_config,
            wal.handle(),
        );
        let max_cap = 16usize;
        let mut manager =
            ExExManager::new(provider, vec![handle], max_cap, wal, empty_finalized_header_stream());
        let mgr_handle = manager.handle();
        let waker = futures::task::noop_waker_ref();
        let mut cx = Context::from_waker(waker);

        let make_notif = |num: u64| {
            let mut block: RecoveredBlock<reth_ethereum_primitives::Block> = Default::default();
            block.set_hash(B256::from(alloy_primitives::U256::from(num)));
            block.set_block_number(num);
            ExExNotification::ChainCommitted {
                new: Arc::new(Chain::new(vec![block], Default::default(), Default::default())),
            }
        };

        // Fill buffer and retire more than half via public poll + stream receive so `head`
        // advances past the midpoint of the ring buffer, then push a second batch to prove
        // physical wrap (`!s1.is_empty() && !s2.is_empty()`).
        let mut expected = Vec::new();
        for i in 1..=12u64 {
            let n = make_notif(i);
            expected.push(n.clone());
            mgr_handle.send(ExExNotificationSource::Pipeline, n).unwrap();
        }
        assert!(Pin::new(&mut manager).poll(&mut cx).is_pending());

        let mut received = Vec::new();
        for _ in 0..10 {
            if let Poll::Ready(Some(Ok(n))) = Pin::new(&mut notifications).poll_next(&mut cx) {
                received.push(n);
            }
            assert!(Pin::new(&mut manager).poll(&mut cx).is_pending());
        }

        let buf_cap = manager.buffer.capacity();
        for i in 13..=(12 + buf_cap as u64 - 2) {
            let n = make_notif(i);
            expected.push(n.clone());
            mgr_handle.send(ExExNotificationSource::Pipeline, n).unwrap();
        }
        assert!(Pin::new(&mut manager).poll(&mut cx).is_pending());

        let (s1, s2) = manager.buffer.as_slices();
        assert!(
            !s1.is_empty() && !s2.is_empty(),
            "public poll lifecycle should physically wrap VecDeque (len={}, cap={buf_cap})",
            manager.buffer.len()
        );

        while received.len() < expected.len() {
            if let Poll::Ready(Some(Ok(n))) = Pin::new(&mut notifications).poll_next(&mut cx) {
                received.push(n);
            }
            assert!(Pin::new(&mut manager).poll(&mut cx).is_pending());
        }
        assert_eq!(received, expected);
        assert_eq!(mgr_handle.capacity(), max_cap);
    }
}
