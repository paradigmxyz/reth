//! Poll-based acquisition from the selected semaphore.

use crate::_async::sync::{AcquireError, OwnedSemaphorePermit, Semaphore, TryAcquireError};
use futures_util::Stream;
use std::{
    fmt,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};
use tokio_util::sync::ReusableBoxFuture;

/// A selected semaphore with a retained, cancellation-safe acquisition future.
///
/// Repeated pending polls preserve queue position and update the waiting waker.
/// Dropping the adapter cancels its acquisition and releases allocated capacity.
pub struct PollSemaphore {
    semaphore: Arc<Semaphore>,
    acquisition: Option<Acquisition>,
}

impl PollSemaphore {
    /// Wraps a selected semaphore without acquiring a permit.
    pub const fn new(semaphore: Arc<Semaphore>) -> Self {
        Self { semaphore, acquisition: None }
    }

    /// Closes the semaphore and wakes pending acquirers.
    pub fn close(&self) {
        self.semaphore.close();
    }

    /// Returns another shared handle to the selected semaphore.
    pub fn clone_inner(&self) -> Arc<Semaphore> {
        Arc::clone(&self.semaphore)
    }

    /// Returns the selected semaphore, cancelling any pending acquisition.
    pub fn into_inner(self) -> Arc<Semaphore> {
        self.semaphore
    }

    /// Polls for one permit, registering the current waker while capacity is unavailable.
    ///
    /// Returns `None` if the semaphore is closed.
    pub fn poll_acquire(&mut self, cx: &mut Context<'_>) -> Poll<Option<OwnedSemaphorePermit>> {
        self.poll_acquire_many(cx, 1)
    }

    /// Polls for the requested number of permits, or `None` if closed.
    ///
    /// Changing the count cancels the previous acquisition and loses its queue
    /// position. Otherwise repeated pending polls retain the same acquisition.
    pub fn poll_acquire_many(
        &mut self,
        cx: &mut Context<'_>,
        permits: u32,
    ) -> Poll<Option<OwnedSemaphorePermit>> {
        let acquisition = match &mut self.acquisition {
            Some(acquisition) => {
                if acquisition.permits != permits {
                    acquisition.future.set(Arc::clone(&self.semaphore).acquire_many_owned(permits));
                    acquisition.permits = permits;
                }
                acquisition
            }
            None => {
                match Arc::clone(&self.semaphore).try_acquire_many_owned(permits) {
                    Ok(permit) => return Poll::Ready(Some(permit)),
                    Err(TryAcquireError::Closed) => return Poll::Ready(None),
                    Err(TryAcquireError::NoPermits) => {}
                }
                self.acquisition.insert(Acquisition {
                    permits,
                    future: ReusableBoxFuture::new(
                        Arc::clone(&self.semaphore).acquire_many_owned(permits),
                    ),
                })
            }
        };
        let result = ready!(acquisition.future.poll(cx));
        acquisition.future.set(Arc::clone(&self.semaphore).acquire_many_owned(permits));
        match result {
            Ok(permit) => Poll::Ready(Some(permit)),
            Err(_) => {
                self.acquisition = None;
                Poll::Ready(None)
            }
        }
    }

    /// Returns the number of currently unreserved permits.
    pub fn available_permits(&self) -> usize {
        self.semaphore.available_permits()
    }

    /// Adds permits and wakes pending acquirers according to semaphore queue order.
    ///
    /// # Panics
    ///
    /// Panics if the semaphore's maximum permit count is exceeded.
    pub fn add_permits(&self, permits: usize) {
        self.semaphore.add_permits(permits);
    }
}

impl Clone for PollSemaphore {
    fn clone(&self) -> Self {
        Self::new(self.clone_inner())
    }
}

impl fmt::Debug for PollSemaphore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PollSemaphore").field("semaphore", &self.semaphore).finish()
    }
}

impl Stream for PollSemaphore {
    type Item = OwnedSemaphorePermit;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().poll_acquire(cx)
    }
}

impl AsRef<Semaphore> for PollSemaphore {
    fn as_ref(&self) -> &Semaphore {
        &self.semaphore
    }
}

struct Acquisition {
    permits: u32,
    future: ReusableBoxFuture<'static, Result<OwnedSemaphorePermit, AcquireError>>,
}
