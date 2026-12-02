//! Poll-based sending over the selected bounded channel.

use crate::_async::sync::mpsc::{error::SendError, Permit, Sender};
use futures_util::Sink;
use std::{
    fmt, mem,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio_util::sync::ReusableBoxFuture;

/// A poll-based sender that reserves capacity before accepting each item.
///
/// Reservations use the selected channel's queue, including its wakeups and
/// cancellation. Closing the adapter preserves an already reserved final send.
#[derive(Debug)]
pub struct PollSender<T> {
    sender: Option<Sender<T>>,
    state: State<T>,
}

impl<T: Send> PollSender<T> {
    /// Wraps a selected bounded-channel sender without reserving capacity.
    pub fn new(sender: Sender<T>) -> Self {
        Self { sender: Some(sender.clone()), state: State::Idle(sender) }
    }

    /// Reserves capacity for one call to [`Self::send_item`].
    ///
    /// A pending reservation registers the current waker. Repeated polls retain
    /// its queue position. An error permanently closes this adapter.
    pub fn poll_reserve(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), PollSendError<T>>> {
        loop {
            self.state = match mem::replace(&mut self.state, State::Closed) {
                State::Idle(sender) => State::Reserving(OwnedReservation::new(sender)),
                State::Reserving(mut reservation) => match reservation.reservation.poll_reserve(cx)
                {
                    Poll::Ready(Ok(())) => {
                        self.state = State::Ready(reservation);
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Ready(Err(_)) => return Poll::Ready(Err(PollSendError(None))),
                    Poll::Pending => {
                        self.state = State::Reserving(reservation);
                        return Poll::Pending;
                    }
                },
                State::Ready(reservation) => {
                    self.state = State::Ready(reservation);
                    return Poll::Ready(Ok(()));
                }
                State::Closed => return Poll::Ready(Err(PollSendError(None))),
            };
        }
    }

    /// Sends into the slot previously reserved by [`Self::poll_reserve`].
    ///
    /// Returns the item in an error if this adapter is closed. Like Tokio's
    /// permit send, receiver closure after reservation may discard the item.
    ///
    /// # Panics
    ///
    /// Panics if no reservation completed before this call.
    #[track_caller]
    pub fn send_item(&mut self, value: T) -> Result<(), PollSendError<T>> {
        match mem::replace(&mut self.state, State::Closed) {
            State::Ready(reservation) => {
                let sender = reservation.send(value);
                if self.sender.is_some() {
                    self.state = State::Idle(sender);
                }
                Ok(())
            }
            State::Closed => Err(PollSendError(Some(value))),
            State::Idle(_) | State::Reserving(_) => {
                panic!("`send_item` called without first calling `poll_reserve`")
            }
        }
    }

    /// Returns whether this adapter is closed, independently of other senders.
    pub const fn is_closed(&self) -> bool {
        self.sender.is_none() || matches!(self.state, State::Closed)
    }

    /// Returns the underlying sender, or `None` after [`Self::close`].
    pub const fn get_ref(&self) -> Option<&Sender<T>> {
        self.sender.as_ref()
    }

    /// Closes this adapter, cancelling a pending reservation.
    ///
    /// An already acquired slot remains available for one final send. Use
    /// [`Self::abort_send`] to release that slot instead.
    pub fn close(&mut self) {
        self.sender = None;
        if !matches!(self.state, State::Ready(_)) {
            self.state = State::Closed;
        }
    }

    /// Cancels a pending or completed reservation, returning whether one existed.
    ///
    /// Capacity and queue position are released. The adapter remains closed if
    /// [`Self::close`] was already called; otherwise another send may be started.
    pub fn abort_send(&mut self) -> bool {
        match mem::replace(&mut self.state, State::Closed) {
            State::Reserving(reservation) | State::Ready(reservation) => {
                let sender = reservation.release();
                if self.sender.is_some() {
                    self.state = State::Idle(sender);
                }
                true
            }
            state => {
                self.state = state;
                false
            }
        }
    }
}

impl<T> Clone for PollSender<T> {
    fn clone(&self) -> Self {
        match self.sender.clone() {
            Some(sender) => Self { sender: Some(sender.clone()), state: State::Idle(sender) },
            None => Self { sender: None, state: State::Closed },
        }
    }
}

impl<T: Send> Sink<T> for PollSender<T> {
    type Error = PollSendError<T>;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_reserve(cx)
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        self.get_mut().send_item(item)
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().close();
        Poll::Ready(Ok(()))
    }
}

/// An error indicating that this adapter can no longer accept an item.
#[derive(Debug)]
pub struct PollSendError<T>(Option<T>);

impl<T> PollSendError<T> {
    /// Returns the rejected item for send errors, or `None` for reserve errors.
    pub fn into_inner(self) -> Option<T> {
        self.0
    }
}

impl<T> fmt::Display for PollSendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("channel closed")
    }
}

impl<T: fmt::Debug> std::error::Error for PollSendError<T> {}

#[derive(Debug)]
enum State<T> {
    Idle(Sender<T>),
    Reserving(OwnedReservation<T>),
    Ready(OwnedReservation<T>),
    Closed,
}

// The pinned Shuttle `reserve_owned` leaks a sender count if cancelled while
// pending. Borrowed `reserve` has cancellation-safe semaphore acquisition, so
// retain its owner at a stable address instead. This private Arc is never
// cloned. Field order drops the erased borrow (and any permit) before its owner.
struct OwnedReservation<T> {
    reservation: Box<dyn Reservation<T> + Send + Sync + 'static>,
    sender: Arc<Sender<T>>,
}

impl<T: Send> OwnedReservation<T> {
    fn new(sender: Sender<T>) -> Self {
        let sender = Arc::new(sender);
        let reservation: Box<dyn Reservation<T> + Send + Sync + '_> =
            Box::new(BorrowedReservation {
                future: Some(ReusableBoxFuture::new(sender.reserve())),
                permit: None,
            });
        // SAFETY: Moving an Arc leaves its shared allocation and the immutable
        // sender borrow valid. The reservation is destroyed before this sole
        // strong reference is unwrapped or dropped. No borrow or permit escapes
        // this owner. The lifetime of T is retained by OwnedReservation<T>.
        let reservation = unsafe {
            mem::transmute::<
                Box<dyn Reservation<T> + Send + Sync + '_>,
                Box<dyn Reservation<T> + Send + Sync + 'static>,
            >(reservation)
        };
        Self { reservation, sender }
    }

    fn send(self, value: T) -> Sender<T> {
        let Self { reservation, sender } = self;
        reservation.send(value);
        Arc::try_unwrap(sender)
            .unwrap_or_else(|_| unreachable!("reservation owner is never cloned"))
    }

    fn release(self) -> Sender<T> {
        let Self { reservation, sender } = self;
        drop(reservation);
        Arc::try_unwrap(sender)
            .unwrap_or_else(|_| unreachable!("reservation owner is never cloned"))
    }
}

impl<T> fmt::Debug for OwnedReservation<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedReservation").finish_non_exhaustive()
    }
}

trait Reservation<T> {
    fn poll_reserve(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), SendError<()>>>;
    fn send(self: Box<Self>, value: T);
}

struct BorrowedReservation<'a, T> {
    future: Option<ReusableBoxFuture<'a, Result<Permit<'a, T>, SendError<()>>>>,
    permit: Option<Permit<'a, T>>,
}

impl<T> Reservation<T> for BorrowedReservation<'_, T> {
    fn poll_reserve(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), SendError<()>>> {
        let Some(future) = &mut self.future else { return Poll::Ready(Ok(())) };
        match future.poll(cx) {
            Poll::Ready(result) => {
                self.future = None;
                match result {
                    Ok(permit) => {
                        self.permit = Some(permit);
                        Poll::Ready(Ok(()))
                    }
                    Err(error) => Poll::Ready(Err(error)),
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn send(mut self: Box<Self>, value: T) {
        match self.permit.take() {
            Some(permit) => permit.send(value),
            None => panic!("reservation must complete before sending"),
        }
    }
}
