//! Mpsc channels using Shuttle queues and cancellation-safe capacity reservations.
//!
//! A bounded channel uses the pinned unbounded queue plus a selected semaphore.
//! This avoids upstream's leaking `reserve_owned` and preserves sends through
//! permits acquired before receiver closure. No native executor drives these queues.

use shuttle_tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore, TryAcquireError};
use std::{
    fmt,
    future::poll_fn,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
};

pub use tokio::sync::mpsc::error;

/// Sends values to the associated bounded [`Receiver`].
pub struct Sender<T> {
    inner: mpsc::UnboundedSender<Message<T>>,
    shared: Arc<Shared>,
}

/// Receives bounded-channel values, including sends from outstanding permits after closure.
pub struct Receiver<T> {
    inner: mpsc::UnboundedReceiver<Message<T>>,
    shared: Arc<Shared>,
}

/// One reserved slot borrowing its sender. Dropping it returns the capacity.
#[must_use]
pub struct Permit<'a, T> {
    slot: Slot,
    sender: &'a Sender<T>,
}

/// One reserved slot owning its sender. Dropping it releases both resources.
#[must_use]
pub struct OwnedPermit<T> {
    // Release the reservation before dropping the last sender.
    slot: Slot,
    sender: Sender<T>,
}

/// Sends values without backpressure to the associated [`UnboundedReceiver`].
pub struct UnboundedSender<T> {
    inner: mpsc::UnboundedSender<T>,
    closed: Arc<Notify>,
}

/// Receives values from an unbounded channel.
pub struct UnboundedReceiver<T> {
    inner: mpsc::UnboundedReceiver<T>,
    closed: Arc<Notify>,
    receiver: Option<Waker>,
}

struct Shared {
    capacity: Arc<Semaphore>,
    bound: usize,
    // Bookkeeping only: no scheduling point or user code runs under this native
    // lock. Queue operations and capacity acquisition use Shuttle primitives.
    state: Mutex<State>,
    closed: Notify,
}

#[derive(Default)]
struct State {
    closed: bool,
    reservations: usize,
    receiver: Option<Waker>,
}

struct Slot {
    shared: Arc<Shared>,
    capacity: Option<OwnedSemaphorePermit>,
}

struct Message<T> {
    value: T,
    capacity: OwnedSemaphorePermit,
}

/// Creates a FIFO channel with at most `bound` buffered or reserved values.
///
/// Panics if `bound` is zero or exceeds [`Semaphore::MAX_PERMITS`].
#[track_caller]
pub fn channel<T>(bound: usize) -> (Sender<T>, Receiver<T>) {
    assert!(bound > 0, "mpsc channel capacity must be non-zero");
    assert!(bound <= Semaphore::MAX_PERMITS, "mpsc channel capacity exceeds semaphore limit");
    let shared = Arc::new(Shared {
        capacity: Arc::new(Semaphore::new(bound)),
        bound,
        state: Mutex::new(State::default()),
        closed: Notify::new(),
    });
    let (sender, receiver) = mpsc::unbounded_channel();
    (Sender { inner: sender, shared: shared.clone() }, Receiver { inner: receiver, shared })
}

/// Creates a FIFO channel without backpressure.
pub fn unbounded_channel<T>() -> (UnboundedSender<T>, UnboundedReceiver<T>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let closed = Arc::new(Notify::new());
    (
        UnboundedSender { inner: sender, closed: closed.clone() },
        UnboundedReceiver { inner: receiver, closed, receiver: None },
    )
}

impl<T> Sender<T> {
    /// Sends a value once capacity is available, or returns it if the receiver closed.
    /// Cancelling the wait releases its queue position without sending the value.
    pub async fn send(&self, value: T) -> Result<(), error::SendError<T>> {
        match self.reserve().await {
            Ok(permit) => {
                permit.send(value);
                Ok(())
            }
            Err(_) => Err(error::SendError(value)),
        }
    }

    /// Attempts a send without waiting, returning the value on full or closed channels.
    pub fn try_send(&self, value: T) -> Result<(), error::TrySendError<T>> {
        match self.try_reserve() {
            Ok(Permit { slot, sender }) => sender
                .enqueue(slot, value)
                .map_err(|error::SendError(value)| error::TrySendError::Closed(value)),
            Err(error::TrySendError::Closed(())) => Err(error::TrySendError::Closed(value)),
            Err(error::TrySendError::Full(())) => Err(error::TrySendError::Full(value)),
        }
    }

    /// Waits for capacity on a selected blocking task, rather than parking its OS thread.
    pub fn blocking_send(&self, value: T) -> Result<(), error::SendError<T>> {
        shuttle::future::block_on(self.send(value))
    }

    /// Completes when the receiver closes or drops. Cancelling this wait has no effect.
    pub async fn closed(&self) {
        // Register before checking the monotonic flag, including when close occurs
        // at the scheduling point inside notified().
        let notified = self.shared.closed.notified();
        if !self.is_closed() {
            notified.await;
        }
    }

    /// Returns whether the receiver closed or dropped, even with outstanding permits.
    pub fn is_closed(&self) -> bool {
        self.shared.state().closed
    }

    /// Reserves one slot; cancellation releases capacity and the waiter's queue position.
    pub async fn reserve(&self) -> Result<Permit<'_, T>, error::SendError<()>> {
        let capacity =
            self.shared.capacity.clone().acquire_owned().await.map_err(|_| error::SendError(()))?;
        let slot = self.shared.reserve(capacity)?;
        Ok(Permit { slot, sender: self })
    }

    /// Attempts to reserve one slot without waiting; reports full or closed channels.
    pub fn try_reserve(&self) -> Result<Permit<'_, T>, error::TrySendError<()>> {
        let slot = self.shared.try_reserve()?;
        Ok(Permit { slot, sender: self })
    }

    /// Reserves one slot while retaining this sender, including while waiting.
    /// Cancellation drops this sender and releases any acquired capacity.
    pub async fn reserve_owned(self) -> Result<OwnedPermit<T>, error::SendError<()>> {
        let capacity =
            self.shared.capacity.clone().acquire_owned().await.map_err(|_| error::SendError(()))?;
        let slot = self.shared.reserve(capacity)?;
        Ok(OwnedPermit { slot, sender: self })
    }

    /// Attempts an owned reservation; a full or closed error returns the original sender.
    pub fn try_reserve_owned(self) -> Result<OwnedPermit<T>, error::TrySendError<Self>> {
        match self.shared.try_reserve() {
            Ok(slot) => Ok(OwnedPermit { slot, sender: self }),
            Err(error::TrySendError::Full(())) => Err(error::TrySendError::Full(self)),
            Err(error::TrySendError::Closed(())) => Err(error::TrySendError::Closed(self)),
        }
    }

    /// Returns whether both senders address the same queue.
    pub fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Returns the capacity not occupied by messages or reservations.
    pub fn capacity(&self) -> usize {
        self.shared.capacity.available_permits()
    }

    /// Returns the channel's initial buffer bound.
    pub fn max_capacity(&self) -> usize {
        self.shared.bound
    }

    fn enqueue(&self, mut slot: Slot, value: T) -> Result<(), error::SendError<T>> {
        let Some(capacity) = slot.capacity.take() else {
            unreachable!("a reservation is consumed only once")
        };
        // Keep the reservation counted until enqueue finishes: a closed receiver
        // must not report EOF while this send is suspended at a scheduling point.
        self.inner
            .send(Message { value, capacity })
            .map_err(|error::SendError(message)| error::SendError(message.into_inner()))
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone(), shared: self.shared.clone() }
    }
}

impl<T> Receiver<T> {
    /// Receives the next value, or `None` once closed and drained, including reserved sends.
    /// Cancelling this wait does not consume a value.
    pub async fn recv(&mut self) -> Option<T> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Attempts to receive, distinguishing an empty channel from a drained closed channel.
    pub fn try_recv(&mut self) -> Result<T, error::TryRecvError> {
        match self.inner.try_recv() {
            Ok(message) => Ok(message.into_inner()),
            Err(error::TryRecvError::Empty) if self.shared.drained() && self.inner.is_empty() => {
                Err(error::TryRecvError::Disconnected)
            }
            Err(error) => Err(error),
        }
    }

    /// Waits for the next value from a selected blocking task.
    pub fn blocking_recv(&mut self) -> Option<T> {
        shuttle::future::block_on(self.recv())
    }

    /// Prevents new reservations, allowing existing permits and queued values to drain.
    pub fn close(&mut self) {
        let receiver = {
            let mut state = self.shared.state();
            state.closed = true;
            state.receiver.take()
        };
        if let Some(receiver) = receiver {
            receiver.wake();
        }
        self.shared.capacity.close();
        self.shared.closed.notify_waiters();
    }

    /// Polls for a value and registers a waker while waiting for data or outstanding permits.
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>> {
        // Register before polling the queue: either its wakeup delivers a value,
        // or the final unused permit wakes this task to observe EOF after close.
        let receiver = cx.waker().clone();
        let previous = self.shared.state().receiver.replace(receiver);
        drop(previous);
        if self.shared.drained() && self.inner.is_empty() {
            return Poll::Ready(None);
        }
        match self.inner.poll_recv(cx) {
            Poll::Ready(message) => Poll::Ready(message.map(Message::into_inner)),
            Poll::Pending if self.shared.drained() && self.inner.is_empty() => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    /// Appends up to `limit` values, waiting for at least one unless closed or limit is zero.
    pub fn poll_recv_many(
        &mut self,
        cx: &mut Context<'_>,
        buffer: &mut Vec<T>,
        limit: usize,
    ) -> Poll<usize> {
        let mut count = 0;
        while count < limit {
            match self.poll_recv(cx) {
                Poll::Ready(Some(value)) => {
                    buffer.push(value);
                    count += 1;
                }
                Poll::Pending if count == 0 => return Poll::Pending,
                Poll::Ready(None) | Poll::Pending => break,
            }
        }
        Poll::Ready(count)
    }

    /// Returns the number of queued values, excluding outstanding reservations.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns whether no values are queued; outstanding reservations may still send.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Returns whether new sends are disabled, even if values or permits remain.
    pub fn is_closed(&self) -> bool {
        self.shared.state().closed || self.inner.is_closed()
    }

    /// Returns the channel's initial buffer bound, including after closure.
    pub fn max_capacity(&self) -> usize {
        self.shared.bound
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.close();
        // Close the raw queue before user message destructors run. Reserved sends
        // then discard their values instead of reviving a dropped receiver.
        self.inner.close();
    }
}

impl<T> Permit<'_, T> {
    /// Sends through the reserved slot, even after receiver close; a dropped receiver discards it.
    pub fn send(self, value: T) {
        let Self { slot, sender } = self;
        // A permit send has no error result, as in Tokio.
        if let Err(error::SendError(value)) = sender.enqueue(slot, value) {
            drop(value);
        }
    }
}

impl<T> OwnedPermit<T> {
    /// Sends through the reserved slot and returns its sender, even after receiver close.
    pub fn send(self, value: T) -> Sender<T> {
        let Self { slot, sender } = self;
        if let Err(error::SendError(value)) = sender.enqueue(slot, value) {
            drop(value);
        }
        sender
    }

    /// Releases capacity without sending and returns the original sender.
    pub fn release(self) -> Sender<T> {
        let Self { slot, sender } = self;
        drop(slot);
        sender
    }

    /// Returns whether two permits reserve slots on the same channel.
    pub fn same_channel(&self, other: &Self) -> bool {
        self.sender.same_channel(&other.sender)
    }

    /// Returns whether this permit reserves a slot on the sender's channel.
    pub fn same_channel_as_sender(&self, sender: &Sender<T>) -> bool {
        self.sender.same_channel(sender)
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn reserve(
        self: &Arc<Self>,
        capacity: OwnedSemaphorePermit,
    ) -> Result<Slot, error::SendError<()>> {
        {
            let mut state = self.state();
            if state.closed {
                return Err(error::SendError(()));
            }
            state.reservations += 1;
        }
        Ok(Slot { shared: self.clone(), capacity: Some(capacity) })
    }

    fn try_reserve(self: &Arc<Self>) -> Result<Slot, error::TrySendError<()>> {
        let capacity = self.capacity.clone().try_acquire_owned().map_err(|error| match error {
            TryAcquireError::Closed => error::TrySendError::Closed(()),
            TryAcquireError::NoPermits => error::TrySendError::Full(()),
        })?;
        self.reserve(capacity).map_err(|_| error::TrySendError::Closed(()))
    }

    fn drained(&self) -> bool {
        let state = self.state();
        state.closed && state.reservations == 0
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        drop(self.capacity.take());
        let receiver = {
            let mut state = self.shared.state();
            state.reservations -= 1;
            if state.closed && state.reservations == 0 {
                state.receiver.take()
            } else {
                None
            }
        };
        if let Some(receiver) = receiver {
            receiver.wake();
        }
    }
}

impl<T> Message<T> {
    fn into_inner(self) -> T {
        let Self { value, capacity } = self;
        drop(capacity);
        value
    }
}

impl<T> UnboundedSender<T> {
    /// Sends immediately, returning the value if the receiver has closed or dropped.
    pub fn send(&self, value: T) -> Result<(), error::SendError<T>> {
        self.inner.send(value)
    }

    /// Completes when the receiver closes or drops; cancelling has no effect.
    pub async fn closed(&self) {
        let notified = self.closed.notified();
        if !self.is_closed() {
            notified.await;
        }
    }

    /// Returns whether the receiver closed or dropped.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Returns whether both handles send to the same queue.
    pub fn same_channel(&self, other: &Self) -> bool {
        self.inner.same_channel(&other.inner)
    }
}

impl<T> Clone for UnboundedSender<T> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone(), closed: self.closed.clone() }
    }
}

impl<T> UnboundedReceiver<T> {
    /// Receives the next value, or `None` when the closed channel is drained.
    pub async fn recv(&mut self) -> Option<T> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Attempts to receive, distinguishing empty and disconnected channels.
    pub fn try_recv(&mut self) -> Result<T, error::TryRecvError> {
        self.inner.try_recv()
    }

    /// Waits for a value on a selected blocking task.
    pub fn blocking_recv(&mut self) -> Option<T> {
        shuttle::future::block_on(self.recv())
    }

    /// Disables further sends and wakes every sender waiting for closure.
    pub fn close(&mut self) {
        self.inner.close();
        if let Some(receiver) = self.receiver.take() {
            receiver.wake();
        }
        self.closed.notify_waiters();
    }

    /// Polls for the next value, registering a waker while waiting.
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>> {
        self.receiver = Some(cx.waker().clone());
        self.inner.poll_recv(cx)
    }

    /// Appends up to `limit` values, waiting for one unless closed or limit is zero.
    pub fn poll_recv_many(
        &mut self,
        cx: &mut Context<'_>,
        buffer: &mut Vec<T>,
        limit: usize,
    ) -> Poll<usize> {
        let mut count = 0;
        while count < limit {
            match self.poll_recv(cx) {
                Poll::Ready(Some(value)) => {
                    buffer.push(value);
                    count += 1;
                }
                Poll::Pending if count == 0 => return Poll::Pending,
                Poll::Ready(None) | Poll::Pending => break,
            }
        }
        Poll::Ready(count)
    }

    /// Returns whether the channel is closed, even if queued values remain.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Returns whether no values are queued.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Returns the number of queued values.
    pub fn len(&self) -> usize {
        self.inner.len()
    }
}

impl<T> Drop for UnboundedReceiver<T> {
    fn drop(&mut self) {
        self.close();
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender").field("inner", &self.inner).finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver").field("inner", &self.inner).finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for Permit<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Permit").field("sender", &self.sender).finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for OwnedPermit<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedPermit").field("sender", &self.sender).finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for UnboundedSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnboundedSender").field("inner", &self.inner).finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for UnboundedReceiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnboundedReceiver").field("inner", &self.inner).finish_non_exhaustive()
    }
}
