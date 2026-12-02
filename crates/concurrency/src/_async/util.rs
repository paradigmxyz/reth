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
    pub use super::task_tracker::TaskTracker;

    /// Task-tracker types for the selected execution backend.
    #[cfg(all(feature = "fuzz", dst))]
    pub mod task_tracker {
        pub use super::super::task_tracker::{TaskTracker, TaskTrackerToken};
        pub use shuttle_tokio_util::task::task_tracker::{TaskTrackerWaitFuture, TrackedFuture};
    }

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

#[cfg(all(feature = "fuzz", dst))]
mod task_tracker {
    //! Tracker spawning must share the outer runtime's cancellation ownership.

    use crate::_async::{
        runtime::Handle,
        task::{self, JoinHandle},
    };
    use shuttle_tokio_util::task::task_tracker::{TaskTrackerWaitFuture, TrackedFuture};
    use std::future::Future;

    /// A cloneable task tracker whose spawns are owned by the deterministic execution.
    #[derive(Clone, Debug, Default)]
    pub struct TaskTracker {
        inner: shuttle_tokio_util::task::TaskTracker,
    }

    impl TaskTracker {
        /// Creates an empty, open tracker.
        pub fn new() -> Self {
            Self::default()
        }

        /// Waits until the tracker is closed and all tracked futures have been dropped.
        pub fn wait(&self) -> TaskTrackerWaitFuture<'_> {
            self.inner.wait()
        }

        /// Closes the tracker, returning whether it was previously open.
        pub fn close(&self) -> bool {
            self.inner.close()
        }

        /// Reopens the tracker, returning whether it was previously closed.
        pub fn reopen(&self) -> bool {
            self.inner.reopen()
        }

        /// Returns whether the tracker is closed.
        pub fn is_closed(&self) -> bool {
            self.inner.is_closed()
        }

        /// Returns the number of tracked futures and tokens.
        pub fn len(&self) -> usize {
            self.inner.len()
        }

        /// Returns whether no tracked futures or tokens remain.
        pub fn is_empty(&self) -> bool {
            self.inner.is_empty()
        }

        /// Spawns and tracks a task owned by the outer execution.
        pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            task::spawn(self.track_future(future))
        }

        /// Spawns and tracks a task using the selected runtime handle.
        pub fn spawn_on<F>(&self, future: F, handle: &Handle) -> JoinHandle<F::Output>
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            handle.spawn(self.track_future(future))
        }

        /// Spawns and tracks blocking work on the deterministic scheduler.
        pub fn spawn_blocking<F, T>(&self, work: F) -> JoinHandle<T>
        where
            F: FnOnce() -> T + Send + 'static,
            T: Send + 'static,
        {
            task::spawn(self.track_future(async move { work() }))
        }

        /// Spawns and tracks blocking work using the selected runtime handle.
        pub fn spawn_blocking_on<F, T>(&self, work: F, handle: &Handle) -> JoinHandle<T>
        where
            F: FnOnce() -> T + Send + 'static,
            T: Send + 'static,
        {
            handle.spawn(self.track_future(async move { work() }))
        }

        /// Tracks a future until its destructor finishes, without spawning it.
        pub fn track_future<F: Future>(&self, future: F) -> TrackedFuture<F> {
            self.inner.track_future(future)
        }

        /// Creates a token that keeps this tracker nonempty until it is dropped.
        pub fn token(&self) -> TaskTrackerToken {
            TaskTrackerToken { _inner: self.inner.token(), tracker: self.clone() }
        }

        /// Returns whether both handles refer to the same tracker.
        pub fn ptr_eq(left: &Self, right: &Self) -> bool {
            shuttle_tokio_util::task::TaskTracker::ptr_eq(&left.inner, &right.inner)
        }
    }

    /// A token keeping its selected tracker nonempty until it is dropped.
    #[derive(Clone, Debug)]
    #[must_use]
    pub struct TaskTrackerToken {
        _inner: shuttle_tokio_util::task::task_tracker::TaskTrackerToken,
        tracker: TaskTracker,
    }

    impl TaskTrackerToken {
        /// Returns the selected tracker associated with this token.
        pub const fn task_tracker(&self) -> &TaskTracker {
            &self.tracker
        }
    }
}
