use alloy_eips::BlockNumHash;

/// Events emitted by an `ExEx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExExEvent {
    /// Highest block processed by the `ExEx`.
    ///
    /// The `ExEx` must guarantee that it will not require all earlier blocks in the future,
    /// meaning that Reth is allowed to prune them.
    ///
    /// On reorgs, it's possible for the height to go down.
    ///
    /// The manager drops, rather than defers, this event if the `ExEx` sent it before its
    /// notification stream yielded every notification that reverts blocks the manager has sent,
    /// because it may name a block that one of them reverted. This also applies to events sent
    /// preemptively, to every event sent while a revert waits in the stream until a backfill
    /// finishes, and to events sent before the stream checks the `ExEx` head against the canonical
    /// chain, which can revert a head on a dropped fork. The `ExEx` should report again after it
    /// polls the stream past the revert.
    ///
    /// The `ExEx` must not report a block that a notification it has already taken from the stream
    /// reverts, for example when it reads notifications ahead of processing them: the manager
    /// can't tell that report from a fresh one.
    FinishedHeight(BlockNumHash),
    /// Sent by [`ExExNotifications`](crate::ExExNotifications) when it yields or skips a
    /// notification from the manager that reverts blocks, and when it starts and finishes
    /// checking the `ExEx` head against the canonical chain.
    ///
    /// Because it shares the channel with [`ExExEvent::FinishedHeight`], it tells the manager
    /// which of those events the `ExEx` sent after receiving the revert.
    RevertReceived(RevertReceipt),
}

/// The payload of [`ExExEvent::RevertReceived`].
///
/// Only the notification stream creates it, so an `ExEx` cannot acknowledge a revert it has not
/// received.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevertReceipt(pub(crate) RevertReceiptKind);

/// What a [`RevertReceipt`] tells the manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RevertReceiptKind {
    // The stream will check the `ExEx` head, which can yield reverts the manager didn't send.
    HeadCheckStarted,
    // The stream yielded, skipped or dropped a revert, or finished checking the head.
    Received,
}
