//! Streams backed by the selected MPSC receiver types.

use crate::_async::sync::mpsc::{Receiver, UnboundedReceiver};
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio_stream::Stream;

/// A stream of values from a selected bounded channel.
///
/// `None` means the channel is closed and all buffered messages have been drained.
#[derive(Debug)]
pub struct ReceiverStream<T> {
    inner: Receiver<T>,
}

impl<T> ReceiverStream<T> {
    /// Wraps a receiver without consuming any buffered messages.
    pub const fn new(receiver: Receiver<T>) -> Self {
        Self { inner: receiver }
    }

    /// Returns the receiver with all remaining buffered messages.
    pub fn into_inner(self) -> Receiver<T> {
        self.inner
    }

    /// Prevents new reservations while preserving buffered values and outstanding permits.
    ///
    /// Continue polling until `None` to drain the channel without discarding messages.
    pub fn close(&mut self) {
        self.inner.close();
    }
}

impl<T> Stream for ReceiverStream<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_recv(cx)
    }
}

impl<T> From<Receiver<T>> for ReceiverStream<T> {
    fn from(receiver: Receiver<T>) -> Self {
        Self::new(receiver)
    }
}

impl<T> AsRef<Receiver<T>> for ReceiverStream<T> {
    fn as_ref(&self) -> &Receiver<T> {
        &self.inner
    }
}

impl<T> AsMut<Receiver<T>> for ReceiverStream<T> {
    fn as_mut(&mut self) -> &mut Receiver<T> {
        &mut self.inner
    }
}

/// A stream of values from a selected unbounded channel.
///
/// `None` means the channel is closed and all buffered messages have been drained.
#[derive(Debug)]
pub struct UnboundedReceiverStream<T> {
    inner: UnboundedReceiver<T>,
}

impl<T> UnboundedReceiverStream<T> {
    /// Wraps a receiver without consuming any buffered messages.
    pub const fn new(receiver: UnboundedReceiver<T>) -> Self {
        Self { inner: receiver }
    }

    /// Returns the receiver with all remaining buffered messages.
    pub fn into_inner(self) -> UnboundedReceiver<T> {
        self.inner
    }

    /// Rejects further sends while preserving buffered messages for subsequent polls.
    ///
    /// Continue polling until `None` to drain the channel without discarding messages.
    pub fn close(&mut self) {
        self.inner.close();
    }
}

impl<T> Stream for UnboundedReceiverStream<T> {
    type Item = T;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_recv(cx)
    }
}

impl<T> From<UnboundedReceiver<T>> for UnboundedReceiverStream<T> {
    fn from(receiver: UnboundedReceiver<T>) -> Self {
        Self::new(receiver)
    }
}

impl<T> AsRef<UnboundedReceiver<T>> for UnboundedReceiverStream<T> {
    fn as_ref(&self) -> &UnboundedReceiver<T> {
        &self.inner
    }
}

impl<T> AsMut<UnboundedReceiver<T>> for UnboundedReceiverStream<T> {
    fn as_mut(&mut self) -> &mut UnboundedReceiver<T> {
        &mut self.inner
    }
}
