//! Tokio-util-shaped helpers for the selected execution backend.

#[cfg(all(feature = "fuzz", dst))]
mod mpsc;
#[cfg(all(feature = "fuzz", dst))]
mod semaphore;

/// Cancellation, poll-based sending and permit acquisition, and reusable futures.
pub mod sync {
    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_tokio_util::sync::*;
    // This is only pinned future storage; it has no runtime or scheduler state.
    #[cfg(all(feature = "fuzz", dst))]
    pub use tokio_util::sync::ReusableBoxFuture;

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio_util::sync::*;

    #[cfg(all(feature = "fuzz", dst))]
    pub use super::{
        mpsc::{PollSendError, PollSender},
        semaphore::PollSemaphore,
    };
}

/// Task tracking for the selected execution backend.
///
/// The DST tracker uses Shuttle tasks; local-task spawning is not supported by
/// the pinned upstream wrapper.
pub mod task {
    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_tokio_util::task::*;

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio_util::task::*;

    #[cfg(all(feature = "fuzz", dst))]
    pub use super::abort_on_drop::AbortOnDropHandle;
}

#[cfg(all(feature = "fuzz", dst))]
mod abort_on_drop {
    //! Abort-on-drop ownership of a selected task handle.

    use crate::_async::task::{AbortHandle, JoinError, JoinHandle};
    use std::{
        fmt,
        future::Future,
        mem::ManuallyDrop,
        pin::Pin,
        ptr,
        task::{Context, Poll},
    };

    /// A selected task handle that aborts its task when dropped.
    ///
    /// Awaiting it returns the selected handle's result. Task panics fail the
    /// deterministic execution instead of becoming recoverable join errors.
    #[must_use = "Dropping the handle aborts the task immediately"]
    pub struct AbortOnDropHandle<T>(JoinHandle<T>);

    impl<T> AbortOnDropHandle<T> {
        /// Wraps a selected task handle and takes responsibility for aborting it.
        pub const fn new(handle: JoinHandle<T>) -> Self {
            Self(handle)
        }

        /// Requests cancellation of the selected task.
        pub fn abort(&self) {
            self.0.abort();
        }

        /// Returns whether the selected task has finished.
        pub fn is_finished(&self) -> bool {
            self.0.is_finished()
        }

        /// Returns a separate handle for requesting cancellation of this task.
        pub fn abort_handle(&self) -> AbortHandle {
            self.0.abort_handle()
        }

        /// Returns the original handle without aborting its task.
        pub fn detach(self) -> JoinHandle<T> {
            let this = ManuallyDrop::new(self);
            // SAFETY: The handle is initialized, and ManuallyDrop prevents the
            // original wrapper from dropping or aborting the moved-out handle.
            unsafe { ptr::read(&raw const this.0) }
        }
    }

    impl<T> Drop for AbortOnDropHandle<T> {
        fn drop(&mut self) {
            self.abort();
        }
    }

    impl<T> fmt::Debug for AbortOnDropHandle<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("AbortOnDropHandle").finish_non_exhaustive()
        }
    }

    impl<T> Future for AbortOnDropHandle<T> {
        type Output = Result<T, JoinError>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            Pin::new(&mut self.0).poll(cx)
        }
    }

    impl<T> AsRef<JoinHandle<T>> for AbortOnDropHandle<T> {
        fn as_ref(&self) -> &JoinHandle<T> {
            &self.0
        }
    }
}
