//! Bounded broadcast channels driven by the selected Shuttle scheduler.
//!
//! Values are retained until every subscriber has read them, or until capacity forces
//! eviction. Each receiver observes its own lag and resumes at the oldest retained value.

use crate::sync::{parking_lot::Mutex, Arc};
use shuttle_tokio::sync::Notify;
use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
};

pub use tokio::sync::broadcast::error;

/// A sending handle that keeps the broadcast channel open.
pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// A sending handle that does not keep the broadcast channel open.
///
/// Upgrade returns `None` once the last strong sender has been dropped.
pub struct WeakSender<T> {
    shared: Arc<Shared<T>>,
}

/// A subscription with its own position in the channel.
///
/// New subscriptions start after all messages already sent. Dropping the subscription
/// releases messages that no remaining subscriber needs.
pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    id: usize,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    received: Notify,
    closed: Notify,
}

struct State<T> {
    capacity: usize,
    tail: u64,
    next_receiver: usize,
    receivers: BTreeMap<usize, u64>,
    // Per-value locks let T be Send without requiring Sync. Cloning user values never
    // holds the channel lock, so a Clone implementation can send to this channel.
    values: VecDeque<Arc<Mutex<T>>>,
    senders: usize,
    weak_senders: usize,
}

/// Creates a bounded channel with one sender and one receiver.
///
/// Capacity is rounded up to a power of two, as in Tokio. Panics if capacity is zero
/// or exceeds `usize::MAX / 2`. Sending fails while there are no receivers.
#[track_caller]
pub fn channel<T: Clone>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let sender = Sender::new(capacity);
    let receiver = sender.subscribe();
    (sender, receiver)
}

impl<T> Sender<T> {
    /// Creates a sender without any receivers, using the same capacity rules as [`channel`].
    #[track_caller]
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "broadcast channel capacity cannot be zero");
        assert!(
            capacity <= usize::MAX >> 1,
            "broadcast channel capacity exceeded `usize::MAX / 2`"
        );
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    capacity: capacity.next_power_of_two(),
                    tail: 0,
                    next_receiver: 0,
                    receivers: BTreeMap::new(),
                    values: VecDeque::new(),
                    senders: 1,
                    weak_senders: 0,
                }),
                received: Notify::new(),
                closed: Notify::new(),
            }),
        }
    }

    /// Sends to the currently subscribed receivers, returning their count.
    ///
    /// Returns the original value in an error if no receivers exist. Success does
    /// not guarantee delivery: a subscriber may drop or lag before reading it.
    pub fn send(&self, value: T) -> Result<usize, error::SendError<T>> {
        let (receivers, evicted) = {
            let mut state = self.shared.state.lock();
            let receivers = state.receivers.len();
            if receivers == 0 {
                return Err(error::SendError(value));
            }
            let evicted =
                if state.values.len() == state.capacity { state.values.pop_front() } else { None };
            state.values.push_back(Arc::new(Mutex::new(value)));
            state.tail = state.tail.wrapping_add(1);
            (receivers, evicted)
        };
        // Wake before running user destructors, including destructors that unwind.
        self.shared.received.notify_waiters();
        drop(evicted);
        Ok(receivers)
    }

    /// Subscribes to messages sent after this call, without replaying retained messages.
    pub fn subscribe(&self) -> Receiver<T> {
        self.shared.subscribe()
    }

    /// Creates a weak sender without keeping the channel open.
    pub fn downgrade(&self) -> WeakSender<T> {
        self.shared.state.lock().weak_senders += 1;
        WeakSender { shared: self.shared.clone() }
    }

    /// Returns the number of messages still retained for at least one receiver.
    pub fn len(&self) -> usize {
        self.shared.state.lock().values.len()
    }

    /// Returns whether no messages remain retained for receivers.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the number of live subscriptions, including lagging receivers.
    pub fn receiver_count(&self) -> usize {
        self.shared.state.lock().receivers.len()
    }

    /// Returns whether both handles belong to the same channel.
    pub fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Waits until there are no receivers. A subsequent subscription may reopen the channel.
    ///
    /// Cancelling the wait does not change channel state.
    pub async fn closed(&self) {
        loop {
            let notified = self.shared.closed.notified();
            if self.receiver_count() == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Returns the number of strong sender handles, excluding receivers and weak senders.
    pub fn strong_count(&self) -> usize {
        self.shared.state.lock().senders
    }

    /// Returns the number of weak sender handles.
    pub fn weak_count(&self) -> usize {
        self.shared.state.lock().weak_senders
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.state.lock().senders += 1;
        Self { shared: self.shared.clone() }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let closed = {
            let mut state = self.shared.state.lock();
            state.senders -= 1;
            state.senders == 0
        };
        if closed {
            self.shared.received.notify_waiters();
        }
    }
}

impl<T> WeakSender<T> {
    /// Returns a strong sender, or `None` if the last strong sender has already dropped.
    pub fn upgrade(&self) -> Option<Sender<T>> {
        let mut state = self.shared.state.lock();
        if state.senders == 0 {
            return None;
        }
        state.senders += 1;
        Some(Sender { shared: self.shared.clone() })
    }

    /// Returns the number of strong sender handles.
    pub fn strong_count(&self) -> usize {
        self.shared.state.lock().senders
    }

    /// Returns the number of weak sender handles.
    pub fn weak_count(&self) -> usize {
        self.shared.state.lock().weak_senders
    }
}

impl<T> Clone for WeakSender<T> {
    fn clone(&self) -> Self {
        self.shared.state.lock().weak_senders += 1;
        Self { shared: self.shared.clone() }
    }
}

impl<T> Drop for WeakSender<T> {
    fn drop(&mut self) {
        self.shared.state.lock().weak_senders -= 1;
    }
}

impl<T> Receiver<T> {
    /// Returns unread messages, including those already overwritten before this receiver read them.
    pub fn len(&self) -> usize {
        let state = self.shared.state.lock();
        // Tokio exposes the wrapping position difference as usize as well.
        state.tail.wrapping_sub(state.receivers[&self.id]) as usize
    }

    /// Returns whether this receiver has caught up to the latest send.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns whether both subscriptions belong to the same channel.
    pub fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// Returns the number of strong sender handles.
    pub fn sender_strong_count(&self) -> usize {
        self.shared.state.lock().senders
    }

    /// Returns the number of weak sender handles.
    pub fn sender_weak_count(&self) -> usize {
        self.shared.state.lock().weak_senders
    }

    /// Returns whether no more messages can be sent. Buffered messages can still be received.
    pub fn is_closed(&self) -> bool {
        self.sender_strong_count() == 0
    }
}

impl<T: Clone> Receiver<T> {
    /// Creates an independent subscription starting after all messages already sent.
    pub fn resubscribe(&self) -> Self {
        self.shared.subscribe()
    }

    /// Receives the next message, reporting overwritten messages as `Lagged` first.
    ///
    /// After `Lagged`, the next call reads the oldest retained message. After the last
    /// sender drops, buffered messages are drained before `Closed` is returned. Cancelling
    /// a pending receive does not advance the subscription or consume a message.
    pub async fn recv(&mut self) -> Result<T, error::RecvError> {
        // Own the shared reference separately so the notification does not borrow self
        // across the mutable try_recv call.
        let shared = self.shared.clone();
        loop {
            let notified = shared.received.notified();
            match self.try_recv() {
                Ok(value) => return Ok(value),
                Err(error::TryRecvError::Closed) => return Err(error::RecvError::Closed),
                Err(error::TryRecvError::Lagged(count)) => {
                    return Err(error::RecvError::Lagged(count));
                }
                Err(error::TryRecvError::Empty) => notified.await,
            }
        }
    }

    /// Receives without waiting, distinguishing empty, closed and overwritten messages.
    pub fn try_recv(&mut self) -> Result<T, error::TryRecvError> {
        let (value, released) = {
            let mut state = self.shared.state.lock();
            let next = state.receivers[&self.id];
            let unread = state.tail.wrapping_sub(next);
            if unread > state.values.len() as u64 {
                let skipped = unread - state.values.len() as u64;
                state.receivers.insert(self.id, next.wrapping_add(skipped));
                return Err(error::TryRecvError::Lagged(skipped));
            }
            if unread == 0 {
                return Err(if state.senders == 0 {
                    error::TryRecvError::Closed
                } else {
                    error::TryRecvError::Empty
                });
            }
            // unread is bounded by values.len(), so the conversion cannot truncate.
            let index = state.values.len() - unread as usize;
            let value = state.values[index].clone();
            state.receivers.insert(self.id, next.wrapping_add(1));
            let released = state.take_consumed();
            (value, released)
        };
        // A panicking Clone still consumes this message, matching Tokio's receive guard.
        let result = value.lock().clone();
        drop(released);
        Ok(result)
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let (closed, released) = {
            let mut state = self.shared.state.lock();
            state.receivers.remove(&self.id);
            let closed = state.receivers.is_empty();
            (closed, state.take_consumed())
        };
        if closed {
            self.shared.closed.notify_waiters();
        }
        drop(released);
    }
}

impl<T> Shared<T> {
    fn subscribe(self: &Arc<Self>) -> Receiver<T> {
        let mut state = self.state.lock();
        let id = state.next_receiver;
        assert!(id < usize::MAX, "broadcast receiver identifier overflow");
        state.next_receiver += 1;
        let tail = state.tail;
        state.receivers.insert(id, tail);
        Receiver { shared: self.clone(), id }
    }
}

impl<T> State<T> {
    fn take_consumed(&mut self) -> Vec<Arc<Mutex<T>>> {
        let unread =
            self.receivers.values().map(|next| self.tail.wrapping_sub(*next)).max().unwrap_or(0);
        // The cast is bounded by the retained buffer's usize length.
        let retained = unread.min(self.values.len() as u64) as usize;
        let consumed = self.values.len() - retained;
        self.values.drain(..consumed).collect()
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender").finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for WeakSender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakSender").finish_non_exhaustive()
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver").field("id", &self.id).finish_non_exhaustive()
    }
}
