//! Ownership helpers for tasks spawned on the selected executor.

/// Utilities whose handles belong to the selected task implementation.
pub mod task {
    #[cfg(all(feature = "fuzz", dst))]
    pub use super::abort_on_drop::AbortOnDropHandle;

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio_util::task::AbortOnDropHandle;
}

#[cfg(all(feature = "fuzz", dst))]
mod abort_on_drop {
    //! Abort-on-drop ownership of a selected task handle.

    use crate::_async::task::{JoinError, JoinHandle};
    use std::{
        fmt,
        future::Future,
        pin::Pin,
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
    }

    impl<T> Drop for AbortOnDropHandle<T> {
        fn drop(&mut self) {
            self.0.abort();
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
}
