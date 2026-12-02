//! Task spawning, cancellation and joining for the selected runtime.
//!
//! In DST, task panics fail the execution. Panic payload extraction and task IDs
//! on `JoinError` are not supported by the upstream wrapper. Blocking work runs on
//! logical tasks, not an operating-system pool, and must use deterministic primitives.

#[cfg(all(feature = "fuzz", dst))]
use std::future::Future;

#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_tokio::task::{
    coop, spawn, spawn_blocking, yield_now, AbortHandle, JoinError, JoinHandle,
};

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::task::{
    block_in_place, coop, spawn, spawn_blocking, yield_now, AbortHandle, JoinError, JoinHandle,
    JoinSet,
};

#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_tokio::task::coop::unconstrained;

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::task::coop::unconstrained;

/// Runs blocking work on the current logical task in DST.
///
/// Selected blocking primitives yield to the same scheduler. This does not virtualize
/// native I/O or make a native Tokio runtime deterministic.
#[cfg(all(feature = "fuzz", dst))]
pub fn block_in_place<F: FnOnce() -> R, R>(work: F) -> R {
    work()
}

/// A set of independently scheduled tasks, aborted when the set is dropped.
///
/// Results are returned in completion order. Cancelling `join_next` does not remove
/// a task. Task panics fail the execution rather than producing recoverable errors.
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug)]
pub struct JoinSet<T> {
    inner: shuttle_tokio::task::JoinSet<T>,
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> JoinSet<T> {
    /// Creates an empty task set.
    pub fn new() -> Self {
        Self { inner: shuttle_tokio::task::JoinSet::new() }
    }

    /// Returns the number of tasks whose results have not been collected.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns whether all task results have been collected.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Requests cancellation of all tasks, retaining their results for collection.
    pub fn abort_all(&mut self) {
        self.inner.abort_all();
    }
}

#[cfg(all(feature = "fuzz", dst))]
impl<T: 'static> JoinSet<T> {
    /// Spawns an async task in the current deterministic execution.
    pub fn spawn<F>(&mut self, future: F) -> AbortHandle
    where
        F: Future<Output = T> + Send + 'static,
        T: Send,
    {
        self.inner.spawn(future)
    }

    /// Spawns blocking work as a logical task on the same deterministic scheduler.
    pub fn spawn_blocking<F>(&mut self, work: F) -> AbortHandle
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send,
    {
        self.inner.spawn(async move { work() })
    }

    /// Waits for one result, or returns `None` when the set is empty.
    pub async fn join_next(&mut self) -> Option<Result<T, JoinError>> {
        self.inner.join_next().await
    }

    /// Cancels every task and waits until all cancellation results have been collected.
    pub async fn shutdown(&mut self) {
        self.abort_all();
        while self.join_next().await.is_some() {}
    }
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> Default for JoinSet<T> {
    fn default() -> Self {
        Self::new()
    }
}
