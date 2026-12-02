//! Runtime handles for native execution and the active deterministic execution.
//!
//! Native builds expose Tokio's runtime API. In DST, these are views of the outer
//! [`crate::Runtime`] execution, not independently owned schedulers. Construct and use
//! them inside `Runtime::run` or `Runtime::run_async`, where unfinished tasks are cancelled and
//! drained on exit. Dropping a DST runtime does not shut down the outer execution or cancel its
//! tasks.
//!
//! DST deliberately omits native worker configuration, thread hooks, runtime metrics,
//! task dumps, and I/O drivers. Shuttle's corresponding placeholders do not provide
//! those semantics. Native sockets, files, signals and third-party Tokio tasks need a
//! native runtime and cannot be driven by these deterministic handles.

#[cfg(all(feature = "fuzz", dst))]
use crate::{
    _async::task::{self, JoinHandle},
    sync::deterministic,
};
#[cfg(all(feature = "fuzz", dst))]
use std::{error::Error, fmt, future::Future, io, marker::PhantomData, rc::Rc};

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::runtime::*;

/// A view of the currently active deterministic execution.
///
/// Tasks share the outer execution's scheduler and virtual clock. There is no
/// independently owned worker pool or I/O driver, and dropping this view does not
/// cancel tasks. The outer execution cancels and drains unfinished tasks on exit.
#[cfg(all(feature = "fuzz", dst))]
pub struct Runtime {
    inner: shuttle_tokio::runtime::Runtime,
    handle: Handle,
}

#[cfg(all(feature = "fuzz", dst))]
impl Runtime {
    /// Creates a runtime view inside an active deterministic execution.
    ///
    /// Panics outside [`crate::Runtime::run`] or [`crate::Runtime::run_async`].
    pub fn new() -> io::Result<Self> {
        Builder::new_current_thread().build()
    }

    /// Returns the spawner for the same outer deterministic execution.
    pub const fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Drives a future to completion using the active deterministic scheduler.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.inner.block_on(future)
    }

    /// Spawns a task owned by the outer deterministic execution.
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        task::spawn(future)
    }

    /// Runs blocking work as a logical task, not on an operating-system thread pool.
    ///
    /// The closure must use selected blocking primitives; native blocking I/O can
    /// stall the entire execution.
    pub fn spawn_blocking<F, R>(&self, work: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        task::spawn_blocking(work)
    }
}

#[cfg(all(feature = "fuzz", dst))]
impl fmt::Debug for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runtime").field("handle", &self.handle).finish_non_exhaustive()
    }
}

/// Builds a view of the active deterministic execution without configuring it.
///
/// Configure and enter the outer [`crate::Runtime`] before building this view.
/// Native thread settings and I/O-driver configuration are intentionally unavailable.
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug)]
pub struct Builder;

#[cfg(all(feature = "fuzz", dst))]
impl Builder {
    /// Creates a builder for the active single-host-thread deterministic scheduler.
    pub const fn new_current_thread() -> Self {
        Self
    }

    /// Creates a builder whose concurrent tasks use the same deterministic scheduler.
    ///
    /// Logical tasks may interleave, but no operating-system worker threads are created.
    pub const fn new_multi_thread() -> Self {
        Self
    }

    /// Builds a runtime view, without starting another scheduler or an I/O driver.
    ///
    /// Panics outside [`crate::Runtime::run`] or [`crate::Runtime::run_async`].
    pub fn build(&mut self) -> io::Result<Runtime> {
        // Upstream's builder does not check that a Shuttle execution is active.
        deterministic::now();
        let inner = shuttle_tokio::runtime::Builder::new_current_thread().build()?;
        let handle = Handle { inner: inner.handle().clone() };
        Ok(Runtime { inner, handle })
    }
}

/// A cloneable spawner for the active outer deterministic execution.
///
/// Handles must not escape their execution. All handles refer to the same scheduler;
/// native runtime identity and metrics are not exposed.
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug, Clone)]
pub struct Handle {
    inner: shuttle_tokio::runtime::Handle,
}

#[cfg(all(feature = "fuzz", dst))]
impl Handle {
    /// Returns the active deterministic spawner.
    ///
    /// Panics outside [`crate::Runtime::run`] or [`crate::Runtime::run_async`].
    pub fn current() -> Self {
        // Upstream's current() returns a handle even outside a Shuttle execution.
        deterministic::now();
        Self { inner: shuttle_tokio::runtime::Handle::current() }
    }

    /// Spawns a task owned by the outer deterministic execution.
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        task::spawn(future)
    }

    /// Runs blocking work as a logical task on the deterministic scheduler.
    ///
    /// The closure must use selected blocking primitives, not native blocking I/O.
    pub fn spawn_blocking<F, R>(&self, work: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        task::spawn_blocking(work)
    }

    /// Drives a future to completion using the active deterministic scheduler.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.inner.block_on(future)
    }

    /// Returns the active deterministic spawner, or an error outside the outer execution.
    ///
    /// Unlike Shuttle's placeholder, this does not report a runtime on a native thread
    /// that has not entered [`crate::Runtime::run`] or [`crate::Runtime::run_async`].
    pub fn try_current() -> Result<Self, TryCurrentError> {
        if deterministic::is_running() {
            Ok(Self { inner: shuttle_tokio::runtime::Handle::current() })
        } else {
            Err(TryCurrentError)
        }
    }

    /// Validates entry into the already active outer deterministic execution.
    ///
    /// Every selected handle uses that execution, so entering does not switch schedulers
    /// or enable native I/O. Panics outside [`crate::Runtime::run`] or
    /// [`crate::Runtime::run_async`].
    pub fn enter(&self) -> EnterGuard<'_> {
        assert!(
            deterministic::is_running(),
            "no deterministic runtime is active on the current thread"
        );
        EnterGuard { _scope: PhantomData }
    }
}

/// A thread-bound token validating the active outer deterministic execution.
///
/// The borrowed handle and this token must stay inside that execution. Dropping the
/// token does not leave or shut down the outer execution, and no native runtime
/// context is installed. The marker prevents transferring this thread-local scope
/// to another host thread.
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug)]
#[must_use = "retain the guard for the scope using the runtime context"]
pub struct EnterGuard<'a> {
    _scope: PhantomData<(&'a Handle, Rc<()>)>,
}

/// No outer deterministic execution is active on the current host thread.
#[cfg(all(feature = "fuzz", dst))]
#[derive(Debug)]
pub struct TryCurrentError;

#[cfg(all(feature = "fuzz", dst))]
impl fmt::Display for TryCurrentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no deterministic runtime is active on the current thread")
    }
}

#[cfg(all(feature = "fuzz", dst))]
impl Error for TryCurrentError {}
