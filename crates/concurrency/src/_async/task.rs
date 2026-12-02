//! Task spawning, cancellation and joining for the selected runtime.
//!
//! In DST, task panics fail the execution. Panic payload extraction and task IDs
//! on `JoinError` are not supported by the upstream wrapper. Blocking work runs on
//! logical tasks, not an operating-system pool, and must use deterministic primitives.

#[cfg(all(feature = "fuzz", dst))]
use crate::sync::deterministic;
#[cfg(all(feature = "fuzz", dst))]
use futures_util::{
    future::{BoxFuture, Shared},
    stream::{FuturesUnordered, StreamExt},
    FutureExt,
};
#[cfg(all(feature = "fuzz", dst))]
use shuttle_tokio::sync::oneshot;
#[cfg(all(feature = "fuzz", dst))]
use std::{
    fmt,
    future::{pending, Future},
    pin::Pin,
    task::{ready, Context, Poll},
};

#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_tokio::task::{coop, yield_now, AbortHandle, JoinError};

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::task::{
    coop, spawn, spawn_blocking, yield_now, AbortHandle, JoinError, JoinHandle, JoinSet,
};

#[cfg(all(not(all(feature = "fuzz", dst)), not(target_family = "wasm")))]
pub use tokio::task::block_in_place;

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
    inner: FuturesUnordered<JoinHandle<T>>,
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> JoinSet<T> {
    /// Creates an empty task set.
    pub fn new() -> Self {
        Self { inner: FuturesUnordered::new() }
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
        for task in &self.inner {
            task.abort();
        }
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
        let task = spawn(future);
        let abort = task.abort_handle();
        self.inner.push(task);
        abort
    }

    /// Spawns blocking work as a logical task on the same deterministic scheduler.
    pub fn spawn_blocking<F>(&mut self, work: F) -> AbortHandle
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send,
    {
        self.spawn(async move { work() })
    }

    /// Waits for one result, or returns `None` when the set is empty.
    pub async fn join_next(&mut self) -> Option<Result<T, JoinError>> {
        self.inner.next().await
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

#[cfg(all(feature = "fuzz", dst))]
impl<T> Drop for JoinSet<T> {
    fn drop(&mut self) {
        self.abort_all();
    }
}

/// A task result whose execution is also owned by the outer deterministic runtime.
///
/// Dropping this handle detaches the result, not the task from runtime shutdown.
#[cfg(all(feature = "fuzz", dst))]
pub struct JoinHandle<T> {
    completion: Shared<BoxFuture<'static, ()>>,
    result: oneshot::Receiver<Result<T, JoinError>>,
    abort: AbortHandle,
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> JoinHandle<T> {
    /// Requests cancellation; await the handle to wait for future and task-local cleanup.
    pub fn abort(&self) {
        self.abort.abort();
    }

    /// Returns whether the deterministic task has finished.
    pub fn is_finished(&self) -> bool {
        self.abort.is_finished()
    }

    /// Returns an independently owned cancellation handle.
    pub fn abort_handle(&self) -> AbortHandle {
        self.abort.clone()
    }
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinHandle").finish_non_exhaustive()
    }
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> Future for JoinHandle<T> {
    type Output = Result<T, JoinError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        ready!(Pin::new(&mut self.completion).poll(cx));
        Pin::new(&mut self.result)
            .poll(cx)
            .map(|result| result.expect("task completion publishes its result"))
    }
}

/// Spawns a task owned by the active deterministic execution.
///
/// Unfinished tasks are cancelled and drained when the outer workload returns.
#[cfg(all(feature = "fuzz", dst))]
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // A destructor can spawn during shutdown. Register these tasks too, but never
    // start their user code while cancellation is draining the current batch.
    deterministic::now();
    let task = shuttle_tokio::task::spawn(async move {
        if deterministic::async_shutting_down() {
            pending::<()>().await;
        }
        future.await
    });
    let abort = task.abort_handle();
    let (sender, result) = oneshot::channel();
    let completion = async move {
        let result = task.await;
        // The caller may have detached its result. Drop it outside registry borrows:
        // result destructors can spawn tasks or cancel timers.
        if let Err(result) = sender.send(result) {
            drop(result);
        }
    }
    .boxed()
    .shared();
    deterministic::register_async_task(abort.clone(), completion.clone());
    JoinHandle { completion, result, abort }
}

/// Runs blocking work as a tracked logical task, not an operating-system pool job.
///
/// Once the closure starts it must return cooperatively, including during shutdown.
#[cfg(all(feature = "fuzz", dst))]
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    spawn(async move { work() })
}
