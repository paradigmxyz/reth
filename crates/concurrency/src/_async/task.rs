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
    FutureExt,
};
#[cfg(all(feature = "fuzz", dst))]
use std::{
    fmt,
    future::{poll_fn, Future},
    pin::Pin,
    task::{ready, Context, Poll},
};
#[cfg(all(feature = "fuzz", dst))]
use tokio::sync::{mpsc, oneshot};

#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_tokio::task::{AbortHandle, JoinError};

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::task::{spawn, spawn_blocking, AbortHandle, JoinError, JoinHandle, JoinSet};

#[cfg(all(not(all(feature = "fuzz", dst)), not(target_family = "wasm")))]
pub use tokio::task::block_in_place;

// Tokio's cooperative budget exists only inside its own task context. Shuttle's
// existing implementation yields to the selected scheduler instead.
#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_tokio::task::coop::consume_budget;

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::task::coop::consume_budget;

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
    tasks: Vec<AbortHandle>,
    sender: mpsc::UnboundedSender<Result<T, JoinError>>,
    results: mpsc::UnboundedReceiver<Result<T, JoinError>>,
    len: usize,
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> JoinSet<T> {
    /// Creates an empty task set.
    pub fn new() -> Self {
        let (sender, results) = mpsc::unbounded_channel();
        Self { tasks: Vec::new(), sender, results, len: 0 }
    }

    /// Requests cancellation of all tasks, retaining their results for collection.
    fn abort_all(&self) {
        for task in &self.tasks {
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
        // Construct before spawning so cancellation before the first poll also publishes a result.
        let mut result = SetResult { sender: Some(self.sender.clone()) };
        let task = spawn(async move {
            let output = future.await;
            if let Some(sender) = result.sender.take() &&
                let Err(output) = sender.send(Ok(output))
            {
                drop(output);
            }
        });
        let abort = task.abort_handle();
        self.tasks.retain(|task| !task.is_finished());
        self.tasks.push(abort.clone());
        self.len += 1;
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
        if self.len == 0 {
            return None
        }
        let result = self.results.recv().await;
        self.len -= 1;
        self.tasks.retain(|task| !task.is_finished());
        result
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

// Publishing from each task preserves completion order even before join_next is polled.
#[cfg(all(feature = "fuzz", dst))]
struct SetResult<T> {
    sender: Option<mpsc::UnboundedSender<Result<T, JoinError>>>,
}

#[cfg(all(feature = "fuzz", dst))]
impl<T> Drop for SetResult<T> {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() &&
            let Err(result) =
                sender.send(Err(JoinError::from(shuttle::future::JoinError::Cancelled)))
        {
            drop(result);
        }
    }
}

/// A task result whose execution is also owned by the outer deterministic runtime.
///
/// Dropping this handle detaches the result, not the task from runtime shutdown.
#[cfg(all(feature = "fuzz", dst))]
pub struct JoinHandle<T> {
    completion: Shared<BoxFuture<'static, ()>>,
    result: oneshot::Receiver<T>,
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
        Pin::new(&mut self.result).poll(cx).map(|result| {
            result.map_err(|_| JoinError::from(shuttle::future::JoinError::Cancelled))
        })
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
    deterministic::now();
    let (sender, result) = oneshot::channel();
    let task = shuttle_tokio::task::spawn(async move {
        let output = {
            let mut future = std::pin::pin!(future);
            // Abort can yield before cancellation takes effect. Guard every poll, including
            // already-started tasks and work spawned by another task's destructor.
            poll_fn(|cx| {
                if deterministic::async_shutting_down() {
                    Poll::Pending
                } else {
                    future.as_mut().poll(cx)
                }
            })
            .await
        };
        // Drop detached output as soon as this task finishes, even if no other task is spawned.
        if let Err(output) = sender.send(output) {
            drop(output);
        }
    });
    let abort = task.abort_handle();
    // Destructors may spawn during shutdown. Cancel at registration, not after the
    // current drain batch: that batch may be waiting on this new task.
    if deterministic::async_shutting_down() {
        abort.abort();
    }
    let completion = async move {
        let _ = task.await;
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
