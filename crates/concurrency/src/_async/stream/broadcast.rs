//! Broadcast streams backed by the selected channel implementation.

use crate::_async::{
    sync::broadcast::{error::RecvError, Receiver},
    util::sync::ReusableBoxFuture,
};
use std::{
    fmt,
    pin::Pin,
    task::{ready, Context, Poll},
};
use tokio_stream::{wrappers::errors::BroadcastStreamRecvError, Stream};

/// A stream of messages from a selected broadcast receiver.
///
/// Lagging yields an error containing the number of skipped messages, then resumes
/// with the oldest retained message. `None` means the channel is closed and drained.
pub struct BroadcastStream<T> {
    inner: ReusableBoxFuture<'static, (Result<T, RecvError>, Receiver<T>)>,
}

impl<T: Clone + Send + 'static> BroadcastStream<T> {
    /// Wraps a receiver, preserving its current position in the channel.
    pub fn new(receiver: Receiver<T>) -> Self {
        Self { inner: ReusableBoxFuture::new(receive(receiver)) }
    }
}

impl<T: Clone + Send + 'static> Stream for BroadcastStream<T> {
    type Item = Result<T, BroadcastStreamRecvError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let (result, receiver) = ready!(self.inner.poll(cx));
        self.inner.set(receive(receiver));
        Poll::Ready(match result {
            Ok(value) => Some(Ok(value)),
            Err(RecvError::Lagged(count)) => Some(Err(BroadcastStreamRecvError::Lagged(count))),
            Err(RecvError::Closed) => None,
        })
    }
}

impl<T> fmt::Debug for BroadcastStream<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BroadcastStream").finish_non_exhaustive()
    }
}

impl<T: Clone + Send + 'static> From<Receiver<T>> for BroadcastStream<T> {
    fn from(receiver: Receiver<T>) -> Self {
        Self::new(receiver)
    }
}

async fn receive<T: Clone>(mut receiver: Receiver<T>) -> (Result<T, RecvError>, Receiver<T>) {
    let result = receiver.recv().await;
    (result, receiver)
}
