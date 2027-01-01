//! Centralized management of async and parallel execution.
//!
//! This module provides [`Runtime`], a cheaply cloneable handle that manages:
//! - Tokio runtime (either owned or attached)
//! - Task spawning with shutdown awareness and panic monitoring
//! - Dedicated rayon thread pools for different workloads (with `rayon` feature)
//! - [`BlockingTaskGuard`] for rate-limiting expensive operations (with `rayon` feature)

use crate::{
    metrics::{IncCounterOnDrop, TaskExecutorMetrics},
    shutdown::{signal, GracefulShutdown, GracefulShutdownGuard, Shutdown, Signal},
    wait_for_shutdown_progress,
    worker_map::WorkerMap,
    PanickedTaskError, TaskEvent, TaskManager,
};
use futures_util::{
    future::{select, BoxFuture},
    Future, FutureExt, TryFutureExt,
};
use reth_concurrency::{
    _async::{
        runtime::{Handle, Runtime as TokioRuntime},
        task::JoinHandle,
    },
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        parking_lot, thread,
        time::{Duration, Instant},
        Mutex,
    },
};
use std::{num::NonZeroUsize, pin::pin, sync::Arc};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, error, Instrument, Span};

#[cfg(feature = "rayon")]
use crate::pool::{build_pool_with_panic_handler, BlockingTaskGuard, BlockingTaskPool, WorkerPool};
#[cfg(feature = "rayon")]
use reth_concurrency::sync::{
    rayon::{ThreadPool, ThreadPoolBuildError, ThreadPoolBuilder},
    thread::available_parallelism,
};

/// Default thread keep-alive duration for the tokio runtime.
pub const DEFAULT_THREAD_KEEP_ALIVE: Duration = Duration::from_secs(15);

/// Default reserved CPU cores for OS and other processes.
pub const DEFAULT_RESERVED_CPU_CORES: usize = 2;

/// Default number of threads for the storage I/O pool.
pub const DEFAULT_STORAGE_POOL_THREADS: usize = 16;

/// Default number of threads for the state trie overlay worker pool.
#[cfg(feature = "rayon")]
pub const DEFAULT_STATE_TRIE_OVERLAY_WORKER_THREADS: usize = 4;

/// Default maximum number of concurrent blocking tasks (for RPC tracing guard).
pub const DEFAULT_MAX_BLOCKING_TASKS: usize = 512;

/// Configuration for the tokio runtime.
#[derive(Debug, Clone)]
pub enum TokioConfig {
    /// Build and own a new tokio runtime.
    Owned {
        /// Number of worker threads. If `None`, uses tokio's default (number of CPU cores).
        worker_threads: Option<usize>,
        /// How long to keep worker threads alive when idle.
        thread_keep_alive: Duration,
        /// Thread name prefix.
        thread_name: &'static str,
    },
    /// Attach to an existing tokio runtime handle.
    ExistingHandle(Handle),
}

impl Default for TokioConfig {
    fn default() -> Self {
        Self::Owned {
            worker_threads: None,
            thread_keep_alive: DEFAULT_THREAD_KEEP_ALIVE,
            thread_name: "tokio-rt",
        }
    }
}

impl TokioConfig {
    /// Create a config that attaches to an existing runtime handle.
    pub const fn existing_handle(handle: Handle) -> Self {
        Self::ExistingHandle(handle)
    }

    /// Create a config for an owned runtime with the specified number of worker threads.
    pub const fn with_worker_threads(worker_threads: usize) -> Self {
        Self::Owned {
            worker_threads: Some(worker_threads),
            thread_keep_alive: DEFAULT_THREAD_KEEP_ALIVE,
            thread_name: "tokio-rt",
        }
    }
}

/// Configuration for the Rayon and blocking proof worker pools.
#[derive(Debug, Clone)]
#[cfg(feature = "rayon")]
pub struct RayonConfig {
    /// Number of threads for the general CPU pool.
    /// If `None`, derived from available parallelism minus reserved cores.
    pub cpu_threads: Option<usize>,
    /// Number of CPU cores to reserve for OS and other processes.
    pub reserved_cpu_cores: usize,
    /// Number of threads for the RPC blocking pool (trace calls, `eth_getProof`, etc.).
    /// If `None`, uses the same as `cpu_threads`.
    pub rpc_threads: Option<usize>,
    /// Number of threads for the storage I/O pool (static file, `RocksDB` writes in
    /// `save_blocks`). If `None`, uses [`DEFAULT_STORAGE_POOL_THREADS`].
    pub storage_threads: Option<usize>,
    /// Maximum number of concurrent blocking tasks for the RPC guard semaphore.
    pub max_blocking_tasks: usize,
    /// Number of threads for the proof storage worker pool (trie storage proof workers).
    /// If `None` or zero, uses four times the resolved CPU pool thread count.
    pub proof_storage_worker_threads: Option<usize>,
    /// Number of threads for the proof account worker pool (trie account proof workers).
    /// If `None` or zero, uses four times the resolved CPU pool thread count.
    pub proof_account_worker_threads: Option<usize>,
    /// Number of threads for the prewarming pool (execution prewarming workers).
    /// If `None`, derived from available parallelism.
    pub prewarming_threads: Option<usize>,
    /// Number of threads for the BAL streaming pool (BAL hashed state streaming).
    /// If `None`, derived from available parallelism.
    pub bal_streaming_threads: Option<usize>,
    /// Number of threads for the state trie overlay worker pool.
    /// If `None`, uses [`DEFAULT_STATE_TRIE_OVERLAY_WORKER_THREADS`].
    pub state_trie_overlay_worker_threads: Option<usize>,
}

#[cfg(feature = "rayon")]
impl Default for RayonConfig {
    fn default() -> Self {
        Self {
            cpu_threads: None,
            reserved_cpu_cores: DEFAULT_RESERVED_CPU_CORES,
            rpc_threads: None,
            storage_threads: None,
            max_blocking_tasks: DEFAULT_MAX_BLOCKING_TASKS,
            proof_storage_worker_threads: None,
            proof_account_worker_threads: None,
            prewarming_threads: None,
            bal_streaming_threads: None,
            state_trie_overlay_worker_threads: None,
        }
    }
}

#[cfg(feature = "rayon")]
impl RayonConfig {
    /// Set the number of reserved CPU cores.
    pub const fn with_reserved_cpu_cores(mut self, reserved_cpu_cores: usize) -> Self {
        self.reserved_cpu_cores = reserved_cpu_cores;
        self
    }

    /// Set the maximum number of concurrent blocking tasks.
    pub const fn with_max_blocking_tasks(mut self, max_blocking_tasks: usize) -> Self {
        self.max_blocking_tasks = max_blocking_tasks;
        self
    }

    /// Set the number of threads for the RPC blocking pool.
    pub const fn with_rpc_threads(mut self, rpc_threads: usize) -> Self {
        self.rpc_threads = Some(rpc_threads);
        self
    }

    /// Set the number of threads for the storage I/O pool.
    pub const fn with_storage_threads(mut self, storage_threads: usize) -> Self {
        self.storage_threads = Some(storage_threads);
        self
    }

    /// Set the number of threads for the proof storage worker pool.
    pub const fn with_proof_storage_worker_threads(
        mut self,
        proof_storage_worker_threads: usize,
    ) -> Self {
        self.proof_storage_worker_threads = Some(proof_storage_worker_threads);
        self
    }

    /// Set the number of threads for the proof account worker pool.
    pub const fn with_proof_account_worker_threads(
        mut self,
        proof_account_worker_threads: usize,
    ) -> Self {
        self.proof_account_worker_threads = Some(proof_account_worker_threads);
        self
    }

    /// Set the number of threads for the prewarming pool.
    pub const fn with_prewarming_threads(mut self, prewarming_threads: usize) -> Self {
        self.prewarming_threads = Some(prewarming_threads);
        self
    }

    /// Set the number of threads for the BAL streaming pool.
    pub const fn with_bal_streaming_threads(mut self, bal_streaming_threads: usize) -> Self {
        self.bal_streaming_threads = Some(bal_streaming_threads);
        self
    }

    /// Set the number of threads for the state trie overlay worker pool.
    pub const fn with_state_trie_overlay_worker_threads(
        mut self,
        state_trie_overlay_worker_threads: usize,
    ) -> Self {
        self.state_trie_overlay_worker_threads = Some(state_trie_overlay_worker_threads);
        self
    }

    /// Compute the default number of threads based on available parallelism.
    fn default_thread_count(&self) -> usize {
        // TODO: reserved_cpu_cores is currently ignored because subtracting from thread pool
        // sizes doesn't actually reserve CPU cores for other processes.
        let _ = self.reserved_cpu_cores;
        self.cpu_threads.unwrap_or_else(|| available_parallelism().map_or(1, NonZeroUsize::get))
    }

    /// Returns the explicitly configured proof storage worker thread count, treating zero as
    /// unset.
    fn proof_storage_worker_threads_override(&self) -> Option<usize> {
        self.proof_storage_worker_threads.filter(|&threads| threads > 0)
    }

    /// Returns the explicitly configured proof account worker thread count, treating zero as
    /// unset.
    fn proof_account_worker_threads_override(&self) -> Option<usize> {
        self.proof_account_worker_threads.filter(|&threads| threads > 0)
    }
}

/// Configuration for building a [`Runtime`].
#[derive(Debug, Clone, Default)]
pub struct RuntimeConfig {
    /// Tokio runtime configuration.
    pub tokio: TokioConfig,
    /// Rayon thread pool configuration.
    #[cfg(feature = "rayon")]
    pub rayon: RayonConfig,
}

impl RuntimeConfig {
    /// Set the tokio configuration.
    #[cfg_attr(
        all(feature = "fuzz", dst),
        expect(
            clippy::missing_const_for_fn,
            reason = "replacing a native Tokio handle requires running its destructor"
        )
    )]
    pub fn with_tokio(mut self, tokio: TokioConfig) -> Self {
        self.tokio = tokio;
        self
    }

    /// Set the rayon configuration.
    #[cfg(feature = "rayon")]
    pub const fn with_rayon(mut self, rayon: RayonConfig) -> Self {
        self.rayon = rayon;
        self
    }

    /// Override the available CPU count used to size thread pools.
    ///
    /// Explicit thread counts and externally supplied Tokio runtimes are preserved.
    /// Fixed-size pools, such as the storage I/O pool, are not affected.
    pub fn with_cpu_cores(mut self, cpu_cores: NonZeroUsize) -> Self {
        let cpu_cores = cpu_cores.get();
        if let TokioConfig::Owned { worker_threads, .. } = &mut self.tokio {
            worker_threads.get_or_insert(cpu_cores);
        }
        #[cfg(feature = "rayon")]
        self.rayon.cpu_threads.get_or_insert(cpu_cores);
        self
    }
}

/// Error returned when [`RuntimeBuilder::build`] fails.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeBuildError {
    /// Failed to build the tokio runtime.
    #[error("Failed to build tokio runtime: {0}")]
    TokioBuild(#[from] std::io::Error),
    /// Failed to build a rayon thread pool.
    #[cfg(feature = "rayon")]
    #[error("Failed to build rayon thread pool: {0}")]
    RayonBuild(#[from] ThreadPoolBuildError),
}

// ── RuntimeInner ──────────────────────────────────────────────────────

struct RuntimeInner {
    /// Owned tokio runtime, taken during shutdown even while other handles remain alive.
    tokio_runtime: Mutex<Option<TokioRuntime>>,
    /// Handle to the tokio runtime.
    handle: Handle,
    /// Receiver of the shutdown signal.
    on_shutdown: Shutdown,
    /// Fires when the command is asked to stop, before the shutdown signal.
    on_shutdown_request: Shutdown,
    /// Sender of [`RuntimeInner::on_shutdown_request`], taken when it fires.
    shutdown_request: Mutex<Option<Signal>>,
    /// Whether [`Runtime::on_shutdown_request`] was called, so the command acts on the request.
    shutdown_request_awaited: AtomicBool,
    /// Sender half for sending task events to the [`TaskManager`].
    task_events_tx: UnboundedSender<TaskEvent>,
    /// Task executor metrics.
    metrics: TaskExecutorMetrics,
    /// How many [`GracefulShutdown`] tasks are currently active.
    graceful_tasks: Arc<AtomicUsize>,
    /// General-purpose rayon CPU pool.
    #[cfg(feature = "rayon")]
    cpu_pool: ThreadPool,
    /// RPC blocking pool.
    #[cfg(feature = "rayon")]
    rpc_pool: BlockingTaskPool,
    /// Storage I/O pool.
    #[cfg(feature = "rayon")]
    storage_pool: ThreadPool,
    /// Rate limiter for expensive RPC operations.
    #[cfg(feature = "rayon")]
    blocking_guard: BlockingTaskGuard,
    /// Proof storage worker pool (trie storage proof computation).
    #[cfg(feature = "rayon")]
    proof_storage_worker_pool: WorkerPool,
    /// Proof account worker pool (trie account proof computation).
    #[cfg(feature = "rayon")]
    proof_account_worker_pool: WorkerPool,
    /// Maintains a common enqueue order across the two named proof worker queues.
    #[cfg(feature = "rayon")]
    proof_submission: parking_lot::Mutex<()>,
    /// Proof storage worker thread count the operator configured explicitly, if any.
    #[cfg(feature = "rayon")]
    proof_storage_worker_threads_override: Option<usize>,
    /// Proof account worker thread count the operator configured explicitly, if any.
    #[cfg(feature = "rayon")]
    proof_account_worker_threads_override: Option<usize>,
    /// Prewarming pool (execution prewarming workers).
    #[cfg(feature = "rayon")]
    prewarming_pool: Arc<WorkerPool>,
    /// BAL streaming pool (BAL hashed state streaming).
    #[cfg(feature = "rayon")]
    bal_streaming_pool: Arc<WorkerPool>,
    /// State trie overlay worker pool.
    #[cfg(feature = "rayon")]
    state_trie_overlay_worker_pool: Arc<WorkerPool>,
    /// Named single-thread worker map. Each unique name gets a dedicated OS thread
    /// that is reused across all tasks submitted under that name.
    worker_map: WorkerMap,
    /// Handle to the spawned [`TaskManager`] background task.
    /// The task monitors critical tasks for panics and fires the shutdown signal.
    /// Can be taken via [`Runtime::take_task_manager_handle`] to poll for panic errors.
    task_manager_handle: Mutex<Option<JoinHandle<Result<(), PanickedTaskError>>>>,
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        // The last handle can belong to an async task, including one running on this runtime.
        // Without explicit shutdown, let blocking tasks finish in the background in that case.
        #[cfg(not(all(feature = "fuzz", dst)))]
        if Handle::try_current().is_ok() &&
            let Some(runtime) = self.tokio_runtime.get_mut().unwrap().take()
        {
            runtime.shutdown_background();
        }
    }
}

// ── Runtime ───────────────────────────────────────────────────────────

/// A cheaply cloneable handle to the runtime resources.
///
/// Wraps an `Arc<RuntimeInner>` and provides access to:
/// - The tokio [`Handle`]
/// - Task spawning with shutdown awareness and panic monitoring
/// - Rayon thread pools (with `rayon` feature)
#[derive(Clone)]
pub struct Runtime(Arc<RuntimeInner>);

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime").field("handle", &self.0.handle).finish()
    }
}

// ── Pool accessors ────────────────────────────────────────────────────

impl Runtime {
    /// Takes the [`TaskManager`] handle out of this runtime, if one is stored.
    ///
    /// The handle resolves with `Err(PanickedTaskError)` if a critical task panicked,
    /// or `Ok(())` if shutdown was requested. If not taken, the background task still
    /// runs and logs panics at `debug!` level.
    pub fn take_task_manager_handle(&self) -> Option<JoinHandle<Result<(), PanickedTaskError>>> {
        self.0.task_manager_handle.lock().unwrap().take()
    }

    /// Returns the tokio runtime [`Handle`].
    pub fn handle(&self) -> &Handle {
        &self.0.handle
    }

    /// Get the general-purpose rayon CPU thread pool.
    #[cfg(feature = "rayon")]
    pub fn cpu_pool(&self) -> &ThreadPool {
        &self.0.cpu_pool
    }

    /// Get the RPC blocking task pool.
    #[cfg(feature = "rayon")]
    pub fn rpc_pool(&self) -> &BlockingTaskPool {
        &self.0.rpc_pool
    }

    /// Get the storage I/O pool.
    #[cfg(feature = "rayon")]
    pub fn storage_pool(&self) -> &ThreadPool {
        &self.0.storage_pool
    }

    /// Get a clone of the [`BlockingTaskGuard`].
    #[cfg(feature = "rayon")]
    pub fn blocking_guard(&self) -> BlockingTaskGuard {
        self.0.blocking_guard.clone()
    }

    /// Get the proof storage worker pool. Proof jobs use its dedicated blocking threads,
    /// not the Rayon threads used by ordinary installs and broadcasts.
    #[cfg(feature = "rayon")]
    pub fn proof_storage_worker_pool(&self) -> &WorkerPool {
        &self.0.proof_storage_worker_pool
    }

    /// Get the proof account worker pool. Proof jobs use its dedicated blocking threads,
    /// not the Rayon threads used by ordinary installs and broadcasts.
    #[cfg(feature = "rayon")]
    pub fn proof_account_worker_pool(&self) -> &WorkerPool {
        &self.0.proof_account_worker_pool
    }

    /// Queues a block's storage and account broadcasts on their dedicated blocking tasks.
    ///
    /// Both queues must see concurrent blocks in the same order: a block may need results
    /// from both pools before it can release either. The lock covers submission, not execution.
    #[cfg(feature = "rayon")]
    pub fn spawn_proof_workers(
        &self,
        storage: impl FnOnce(&WorkerPool) + Send + 'static,
        account: impl FnOnce(&WorkerPool) + Send + 'static,
    ) {
        let _submission = self.0.proof_submission.lock();
        let rt = self.clone();
        self.spawn_blocking_named("storage-workers", move || {
            storage(rt.proof_storage_worker_pool())
        });
        let rt = self.clone();
        self.spawn_blocking_named("account-workers", move || {
            account(rt.proof_account_worker_pool())
        });
    }

    /// Returns the proof storage worker thread count the operator configured explicitly, if any.
    /// A configured count of zero is treated as unset.
    ///
    /// Callers that size the worker count per block must use this verbatim instead of scaling it.
    #[cfg(feature = "rayon")]
    pub fn proof_storage_worker_threads_override(&self) -> Option<usize> {
        self.0.proof_storage_worker_threads_override
    }

    /// Returns the proof account worker thread count the operator configured explicitly, if any.
    /// A configured count of zero is treated as unset.
    ///
    /// Callers that size the worker count per block must use this verbatim instead of scaling it.
    #[cfg(feature = "rayon")]
    pub fn proof_account_worker_threads_override(&self) -> Option<usize> {
        self.0.proof_account_worker_threads_override
    }

    /// Get the prewarming pool.
    #[cfg(feature = "rayon")]
    pub fn prewarming_pool(&self) -> &Arc<WorkerPool> {
        &self.0.prewarming_pool
    }

    /// Get the BAL streaming pool.
    #[cfg(feature = "rayon")]
    pub fn bal_streaming_pool(&self) -> &Arc<WorkerPool> {
        &self.0.bal_streaming_pool
    }

    /// Get the state trie overlay worker pool.
    #[cfg(feature = "rayon")]
    pub fn state_trie_overlay_worker_pool(&self) -> Arc<WorkerPool> {
        Arc::clone(&self.0.state_trie_overlay_worker_pool)
    }
}

// ── Test helpers ──────────────────────────────────────────────────────

impl Runtime {
    /// Creates a lightweight [`Runtime`] for tests with minimal thread pools.
    ///
    /// If called from within a tokio runtime (e.g. `#[reth_concurrency::test]`), attaches to the
    /// existing handle to avoid shutdown panics when the test runtime is dropped.
    pub fn test() -> Self {
        #[cfg(not(all(feature = "fuzz", dst)))]
        let config = match Handle::try_current() {
            Ok(handle) => Self::test_config().with_tokio(TokioConfig::existing_handle(handle)),
            Err(_) => Self::test_config(),
        };
        #[cfg(all(feature = "fuzz", dst))]
        let config =
            Self::test_config().with_tokio(TokioConfig::existing_handle(Handle::current()));
        RuntimeBuilder::new(config).build().expect("failed to build test Runtime")
    }

    /// Creates a lightweight [`Runtime`] for tests like [`Self::test`], but always with a tokio
    /// runtime of its own.
    ///
    /// Its tasks keep running when the tokio runtime of the test is dropped, so they can still shut
    /// down gracefully after the test.
    pub fn test_owned() -> Self {
        RuntimeBuilder::new(Self::test_config()).build().expect("failed to build test Runtime")
    }

    const fn test_config() -> RuntimeConfig {
        RuntimeConfig {
            tokio: TokioConfig::Owned {
                worker_threads: Some(2),
                thread_keep_alive: DEFAULT_THREAD_KEEP_ALIVE,
                thread_name: "tokio-test",
            },
            #[cfg(feature = "rayon")]
            rayon: RayonConfig {
                cpu_threads: Some(2),
                reserved_cpu_cores: 0,
                rpc_threads: Some(2),
                storage_threads: Some(2),
                max_blocking_tasks: 16,
                proof_storage_worker_threads: Some(2),
                proof_account_worker_threads: Some(2),
                prewarming_threads: Some(2),
                bal_streaming_threads: Some(2),
                state_trie_overlay_worker_threads: Some(2),
            },
        }
    }
}

// ── Spawn methods ─────────────────────────────────────────────────────

/// Determines how a task is spawned.
enum TaskKind {
    /// Spawn the task to the default executor [`Handle::spawn`].
    Default,
    /// Spawn the task to the blocking executor [`Handle::spawn_blocking`].
    Blocking,
}

impl Runtime {
    /// Returns the receiver of the shutdown signal.
    pub fn on_shutdown_signal(&self) -> &Shutdown {
        &self.0.on_shutdown
    }

    /// Returns a future that resolves once [`Runtime::request_shutdown`] is called.
    ///
    /// The request comes before the shutdown signal, so the command can stop components that
    /// depend on spawned tasks while those tasks still run.
    pub fn on_shutdown_request(&self) -> Shutdown {
        self.0.shutdown_request_awaited.store(true, Ordering::Relaxed);
        self.0.on_shutdown_request.clone()
    }

    /// Asks the command to stop, ahead of the shutdown signal, and returns whether it listens for
    /// the request through [`Runtime::on_shutdown_request`].
    pub fn request_shutdown(&self) -> bool {
        if let Some(request) = self.0.shutdown_request.lock().unwrap().take() {
            request.fire();
        }
        self.0.shutdown_request_awaited.load(Ordering::Relaxed)
    }

    /// Spawns a future on the tokio runtime depending on the [`TaskKind`].
    fn spawn_on_rt<F>(&self, fut: F, task_kind: TaskKind) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        match task_kind {
            TaskKind::Default => spawn_async(&self.0.handle, fut),
            TaskKind::Blocking => {
                #[cfg(not(all(feature = "fuzz", dst)))]
                {
                    let handle = self.0.handle.clone();
                    self.0.handle.spawn_blocking(move || handle.block_on(fut))
                }
                #[cfg(all(feature = "fuzz", dst))]
                reth_concurrency::_async::spawn(fut)
            }
        }
    }

    /// Spawns a regular task depending on the given [`TaskKind`].
    fn spawn_task_as(&self, fut: BoxFuture<'static, ()>, task_kind: TaskKind) -> JoinHandle<()> {
        self.spawn_on_rt(self.regular_task(fut, &task_kind), task_kind)
    }

    fn regular_task(
        &self,
        fut: BoxFuture<'static, ()>,
        task_kind: &TaskKind,
    ) -> impl Future<Output = ()> + use<> {
        match task_kind {
            TaskKind::Default => self.0.metrics.inc_regular_tasks(),
            TaskKind::Blocking => self.0.metrics.inc_regular_blocking_tasks(),
        }
        let on_shutdown = self.0.on_shutdown.clone();

        let finished_counter = match task_kind {
            TaskKind::Default => self.0.metrics.finished_regular_tasks_total.clone(),
            TaskKind::Blocking => self.0.metrics.finished_regular_blocking_tasks_total.clone(),
        };

        async move {
            let _inc_counter_on_drop = IncCounterOnDrop::new(finished_counter);
            let _ = select(on_shutdown, fut).await;
        }
        .in_current_span()
    }

    /// Spawns the task onto the runtime.
    /// The given future resolves as soon as the [Shutdown] signal is received.
    ///
    /// See also [`Handle::spawn`].
    pub fn spawn_task<F>(&self, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_task_as(fut.boxed(), TaskKind::Default)
    }

    /// Spawns a blocking task onto the runtime.
    /// The given future resolves as soon as the [Shutdown] signal is received.
    ///
    /// See also [`Handle::spawn_blocking`].
    pub fn spawn_blocking_task<F>(&self, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_task_as(fut.boxed(), TaskKind::Blocking)
    }

    /// Spawns a shutdown-aware blocking task whose result is delivered separately.
    pub fn spawn_blocking_task_detached(&self, fut: impl Future<Output = ()> + Send + 'static) {
        #[cfg(not(all(feature = "fuzz", dst)))]
        self.spawn_blocking_task(fut);
        #[cfg(all(feature = "fuzz", dst))]
        self.spawn_blocking_task(async move {
            // Detached cache workers report a panic through their response drop guard.
            let _ = std::panic::AssertUnwindSafe(fut).catch_unwind().await;
        });
    }

    /// Spawns a blocking closure directly on the tokio runtime, bypassing shutdown
    /// awareness. Useful for raw CPU-bound work.
    pub fn spawn_blocking<F, R>(&self, func: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        // Erases the closure type so tokio's blocking task machinery is instantiated once per `R`
        // instead of once per closure.
        #[cfg(not(all(feature = "fuzz", dst)))]
        {
            self.0.handle.spawn_blocking(Box::new(func) as Box<dyn FnOnce() -> R + Send>)
        }
        #[cfg(all(feature = "fuzz", dst))]
        reth_concurrency::_async::spawn_blocking(Box::new(func) as Box<dyn FnOnce() -> R + Send>)
    }

    /// Spawns a blocking closure onto the runtime.
    ///
    /// Unlike [`spawn_blocking_task`](Self::spawn_blocking_task), the closure runs directly on the
    /// blocking thread instead of being driven as a future, and it also runs if the [Shutdown]
    /// signal fired before it started. Like [`spawn_blocking_task`](Self::spawn_blocking_task), it
    /// runs in the caller's span and is counted as a regular blocking task.
    ///
    /// See also [`Handle::spawn_blocking`].
    pub fn spawn_blocking_task_fn<F>(&self, func: F) -> JoinHandle<()>
    where
        F: FnOnce() + Send + 'static,
    {
        self.spawn_blocking(self.instrument_blocking_task(func))
    }

    /// Submits a blocking closure whose caller receives its result separately. Dropping
    /// the request or firing shutdown leaves the closure running. Simulation runs it on
    /// an independent logical thread in the current execution.
    pub fn spawn_blocking_task_fn_detached(&self, func: impl FnOnce() + Send + 'static) {
        #[cfg(not(all(feature = "fuzz", dst)))]
        self.spawn_blocking_task_fn(func);
        #[cfg(all(feature = "fuzz", dst))]
        thread::spawn(self.instrument_blocking_task(func));
    }

    fn instrument_blocking_task<F: FnOnce()>(&self, func: F) -> impl FnOnce() + use<F> {
        self.0.metrics.inc_regular_blocking_tasks();
        let finished_counter = self.0.metrics.finished_regular_blocking_tasks_total.clone();
        let span = Span::current();
        move || {
            let _inc_counter_on_drop = IncCounterOnDrop::new(finished_counter);
            let _enter = span.enter();
            func()
        }
    }

    /// Moves the given value to a dedicated background thread for deallocation.
    ///
    /// This is useful when dropping a value is expensive (e.g. large nested collections)
    /// and should not block the current task. Uses a persistent named thread (`"drop"`)
    /// to avoid thread creation overhead on hot paths.
    pub fn spawn_drop<T: Send + 'static>(&self, value: T) {
        self.spawn_blocking_named("drop", move || drop(value));
    }

    /// Spawns a blocking closure on a dedicated, named selected-backend thread.
    ///
    /// Unlike [`spawn_blocking`](Self::spawn_blocking) which uses tokio's blocking thread pool,
    /// this reuses the same worker for all tasks submitted under the same `name`. The worker
    /// is created lazily on first use and its name is set to `name`. It is an OS thread natively
    /// and a logical thread under `fuzz` plus `--cfg dst`.
    ///
    /// This is useful for tasks that benefit from running on a stable thread, e.g. for
    /// thread-local state reuse or to avoid thread creation overhead on hot paths.
    ///
    /// Returns a [`LazyHandle`](crate::LazyHandle) handle that resolves on first access and caches
    /// the result.
    pub fn spawn_blocking_named<F, R>(&self, name: &'static str, func: F) -> crate::LazyHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        crate::LazyHandle::new(self.0.worker_map.spawn_on(name, func))
    }

    /// Attempts to spawn a blocking closure on a dedicated, named selected-backend thread.
    ///
    /// Returns `None` if the named worker already has a task running or queued, allowing the caller
    /// to fall back to another executor instead of serializing behind the named worker.
    pub fn try_spawn_blocking_named<F, R>(
        &self,
        name: &'static str,
        func: F,
    ) -> Option<crate::LazyHandle<R>>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        self.0.worker_map.try_spawn_on(name, func).map(crate::LazyHandle::new)
    }

    /// Spawns a blocking closure on a named selected-backend thread if idle, otherwise falls back
    /// to tokio's unnamed blocking thread pool.
    ///
    /// Returns `true` if the closure was spawned on the named thread.
    pub fn spawn_blocking_named_or_tokio<F>(&self, name: &'static str, func: F) -> bool
    where
        F: FnOnce() + Send + 'static,
    {
        let func = Arc::new(parking_lot::Mutex::new(Some(func)));
        let named_func = func.clone();

        if self
            .try_spawn_blocking_named(name, move || {
                #[cfg(not(all(feature = "fuzz", dst)))]
                if let Some(func) = named_func.lock().take() {
                    func();
                }
                #[cfg(all(feature = "fuzz", dst))]
                {
                    if shuttle::current::try_get_current_task().is_some() {
                        reth_concurrency::sync::thread::yield_now();
                    }
                    let func = named_func.lock().take();
                    if let Some(func) = func {
                        func();
                    }
                }
            })
            .is_some()
        {
            return true
        }

        #[cfg(not(all(feature = "fuzz", dst)))]
        if let Some(func) = func.lock().take() {
            self.spawn_blocking(func);
        }
        #[cfg(all(feature = "fuzz", dst))]
        {
            if shuttle::current::try_get_current_task().is_some() {
                reth_concurrency::sync::thread::yield_now();
            }
            let func = func.lock().take();
            if let Some(func) = func {
                self.spawn_blocking(func);
            }
        }
        false
    }

    /// Spawns the task onto the runtime.
    /// The given future resolves as soon as the [Shutdown] signal is received.
    ///
    /// See also [`Handle::spawn`].
    pub fn spawn_with_signal<F>(&self, f: impl FnOnce(Shutdown) -> F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let on_shutdown = self.0.on_shutdown.clone();
        let fut = f(on_shutdown);
        spawn_async(&self.0.handle, fut.boxed().in_current_span())
    }

    /// Spawns a critical task depending on the given [`TaskKind`].
    fn spawn_critical_as(
        &self,
        name: &'static str,
        fut: BoxFuture<'static, ()>,
        task_kind: TaskKind,
    ) -> JoinHandle<()> {
        self.0.metrics.inc_critical_tasks();
        let panicked_tasks_tx = self.0.task_events_tx.clone();
        let on_shutdown = self.0.on_shutdown.clone();

        // wrap the task in catch unwind
        let task = std::panic::AssertUnwindSafe(fut)
            .catch_unwind()
            .map_err(move |error| {
                let task_error = PanickedTaskError::new(name, error);
                error!("{task_error}");
                let _ = panicked_tasks_tx.send(TaskEvent::Panic(task_error));
            })
            .in_current_span();

        let finished_critical_tasks_total_metrics =
            self.0.metrics.finished_critical_tasks_total.clone();
        let task = async move {
            let _inc_counter_on_drop = IncCounterOnDrop::new(finished_critical_tasks_total_metrics);
            let task = pin!(task);
            let _ = select(on_shutdown, task).await;
        };

        self.spawn_on_rt(task, task_kind)
    }

    /// This spawns a critical task onto the runtime.
    /// The given future resolves as soon as the [Shutdown] signal is received.
    ///
    /// If this task panics, the [`TaskManager`] is notified.
    pub fn spawn_critical_task<F>(&self, name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_critical_as(name, fut.boxed(), TaskKind::Default)
    }

    /// This spawns a critical blocking task onto the runtime.
    /// The given future resolves as soon as the [Shutdown] signal is received.
    ///
    /// If this task panics, the [`TaskManager`] is notified.
    pub fn spawn_critical_blocking_task<F>(&self, name: &'static str, fut: F) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_critical_as(name, fut.boxed(), TaskKind::Blocking)
    }

    /// Spawns a critical task on a dedicated named selected-backend thread.
    /// The given future resolves as soon as the [`Shutdown`] signal is received.
    ///
    /// If this task panics, the [`TaskManager`] is notified. The thread is native outside DST;
    /// under `fuzz` plus `--cfg dst`, the future runs on a logical thread using selected
    /// primitives.
    pub fn spawn_critical_os_thread<F>(
        &self,
        thread_name: &'static str,
        task_name: &'static str,
        fut: F,
    ) -> thread::JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.spawn_critical_os_thread_boxed(thread_name, task_name, fut.boxed())
    }

    fn spawn_critical_os_thread_boxed(
        &self,
        thread_name: &'static str,
        task_name: &'static str,
        fut: BoxFuture<'static, ()>,
    ) -> thread::JoinHandle<()> {
        self.0.metrics.inc_critical_tasks();
        #[cfg(not(all(feature = "fuzz", dst)))]
        let handle = self.0.handle.clone();
        let panicked_tasks_tx = self.0.task_events_tx.clone();
        let on_shutdown = self.0.on_shutdown.clone();

        let task = std::panic::AssertUnwindSafe(fut)
            .catch_unwind()
            .map_err(move |error| {
                let task_error = PanickedTaskError::new(task_name, error);
                error!("{task_error}");
                let _ = panicked_tasks_tx.send(TaskEvent::Panic(task_error));
            })
            .in_current_span();

        let finished_critical_tasks_total_metrics =
            self.0.metrics.finished_critical_tasks_total.clone();
        let task = async move {
            let _inc_counter_on_drop = IncCounterOnDrop::new(finished_critical_tasks_total_metrics);
            let task = pin!(task);
            let _ = select(on_shutdown, task).await;
        };

        thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                #[cfg(not(all(feature = "fuzz", dst)))]
                {
                    let _guard = handle.enter();
                    handle.block_on(task);
                }
                #[cfg(all(feature = "fuzz", dst))]
                shuttle::future::block_on(task);
            })
            .unwrap_or_else(|e| panic!("failed to spawn critical OS thread {thread_name:?}: {e}"))
    }

    /// This spawns a critical task onto the runtime.
    ///
    /// If this task panics, the [`TaskManager`] is notified.
    /// The [`TaskManager`] will wait until the given future has completed before shutting down.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # async fn t(executor: reth_tasks::TaskExecutor) {
    ///
    /// executor.spawn_critical_with_graceful_shutdown_signal("grace", async move |shutdown| {
    ///     // await the shutdown signal
    ///     let guard = shutdown.await;
    ///     // do work before exiting the program
    ///     reth_concurrency::_async::time::sleep(std::time::Duration::from_secs(1)).await;
    ///     // allow graceful shutdown
    ///     drop(guard);
    /// });
    /// # }
    /// ```
    pub fn spawn_critical_with_graceful_shutdown_signal<F>(
        &self,
        name: &'static str,
        f: impl FnOnce(GracefulShutdown) -> F,
    ) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let on_shutdown = GracefulShutdown::new(
            self.0.on_shutdown.clone(),
            GracefulShutdownGuard::new(Arc::clone(&self.0.graceful_tasks)),
        );
        self.spawn_critical_graceful_boxed(name, f(on_shutdown).boxed())
    }

    fn spawn_critical_graceful_boxed(
        &self,
        name: &'static str,
        fut: BoxFuture<'static, ()>,
    ) -> JoinHandle<()> {
        let panicked_tasks_tx = self.0.task_events_tx.clone();

        // wrap the task in catch unwind
        let task = std::panic::AssertUnwindSafe(fut)
            .catch_unwind()
            .map_err(move |error| {
                let task_error = PanickedTaskError::new(name, error);
                error!("{task_error}");
                let _ = panicked_tasks_tx.send(TaskEvent::Panic(task_error));
            })
            .map(drop)
            .in_current_span();

        spawn_async(&self.0.handle, task)
    }

    /// This spawns a regular task onto the runtime.
    ///
    /// The [`TaskManager`] will wait until the given future has completed before shutting down.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # async fn t(executor: reth_tasks::TaskExecutor) {
    ///
    /// executor.spawn_with_graceful_shutdown_signal(async move |shutdown| {
    ///     // await the shutdown signal
    ///     let guard = shutdown.await;
    ///     // do work before exiting the program
    ///     reth_concurrency::_async::time::sleep(std::time::Duration::from_secs(1)).await;
    ///     // allow graceful shutdown
    ///     drop(guard);
    /// });
    /// # }
    /// ```
    pub fn spawn_with_graceful_shutdown_signal<F>(
        &self,
        f: impl FnOnce(GracefulShutdown) -> F,
    ) -> JoinHandle<()>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let on_shutdown = GracefulShutdown::new(
            self.0.on_shutdown.clone(),
            GracefulShutdownGuard::new(Arc::clone(&self.0.graceful_tasks)),
        );
        spawn_async(&self.0.handle, f(on_shutdown).boxed())
    }

    /// Sends a request to the `TaskManager` to initiate a graceful shutdown.
    ///
    /// Caution: This will terminate the entire program.
    pub fn initiate_graceful_shutdown(
        &self,
    ) -> Result<GracefulShutdown, tokio::sync::mpsc::error::SendError<()>> {
        self.0
            .task_events_tx
            .send(TaskEvent::GracefulShutdown)
            .map_err(|_send_error_with_task_event| tokio::sync::mpsc::error::SendError(()))?;

        Ok(GracefulShutdown::new(
            self.0.on_shutdown.clone(),
            GracefulShutdownGuard::new(Arc::clone(&self.0.graceful_tasks)),
        ))
    }

    /// Fires the shutdown signal and waits until all graceful tasks complete.
    pub fn graceful_shutdown(&self) {
        let _ = self.do_graceful_shutdown(None);
    }

    /// Fires the shutdown signal and waits until all graceful tasks complete or the timeout
    /// elapses.
    ///
    /// Returns `true` if all tasks completed before the timeout.
    pub fn graceful_shutdown_with_timeout(&self, timeout: Duration) -> bool {
        self.do_graceful_shutdown(Some(timeout))
    }

    /// Shuts down the owned tokio runtime for all clones, waiting at most `timeout` for blocking
    /// tasks. Externally supplied runtimes are left running.
    ///
    /// Natively, panics if called from an async context while an owned runtime remains.
    /// In DST, waits for graceful tasks and releases the runtime view; the outer execution
    /// retains ownership of the scheduler.
    pub fn shutdown_timeout(self, timeout: Duration) {
        #[cfg(not(all(feature = "fuzz", dst)))]
        {
            let runtime = self.0.tokio_runtime.lock().unwrap().take();
            if let Some(runtime) = runtime {
                runtime.shutdown_timeout(timeout);
            }
        }
        // DST runtimes are views, not independently owned schedulers. Graceful tasks must
        // finish before the outer execution returns.
        #[cfg(all(feature = "fuzz", dst))]
        {
            let runtime = self.0.tokio_runtime.lock().unwrap().take();
            if let Some(_runtime) = runtime {
                self.graceful_shutdown_with_timeout(timeout);
            }
        }
    }

    fn do_graceful_shutdown(&self, timeout: Option<Duration>) -> bool {
        let _ = self.0.task_events_tx.send(TaskEvent::GracefulShutdown);
        let deadline = timeout.map(|t| Instant::now() + t);
        while self.0.graceful_tasks.load(Ordering::SeqCst) > 0 {
            if deadline.is_some_and(|d| Instant::now() > d) {
                debug!("graceful shutdown timed out");
                return false;
            }
            wait_for_shutdown_progress();
        }
        debug!("gracefully shut down");
        true
    }
}

// ── RuntimeBuilder ────────────────────────────────────────────────────

/// Builder for constructing a [`Runtime`].
#[derive(Debug, Clone)]
pub struct RuntimeBuilder {
    config: RuntimeConfig,
}

impl RuntimeBuilder {
    /// Create a new builder with the given configuration.
    pub const fn new(config: RuntimeConfig) -> Self {
        Self { config }
    }

    /// Build the [`Runtime`].
    ///
    /// The [`TaskManager`] is automatically spawned as a background task that monitors
    /// critical tasks for panics. Use [`Runtime::take_task_manager_handle`] to extract
    /// the join handle if you need to poll for panic errors.
    #[tracing::instrument(name = "RuntimeBuilder::build", level = "debug", skip_all)]
    pub fn build(self) -> Result<Runtime, RuntimeBuildError> {
        debug!(?self.config, "Building runtime");
        let config = self.config;

        let (owned_runtime, handle) = match &config.tokio {
            TokioConfig::Owned { worker_threads, thread_keep_alive, thread_name } => {
                let mut builder = reth_concurrency::_async::runtime::Builder::new_multi_thread();
                #[cfg(not(all(feature = "fuzz", dst)))]
                {
                    builder
                        .enable_all()
                        .thread_keep_alive(*thread_keep_alive)
                        .thread_name(*thread_name);
                    if let Some(threads) = worker_threads {
                        builder.worker_threads(*threads);
                    }
                }
                // The outer deterministic execution owns scheduling, not a native worker pool.
                #[cfg(all(feature = "fuzz", dst))]
                let _ = (worker_threads, thread_keep_alive, thread_name);

                let runtime = builder.build()?;
                let h = runtime.handle().clone();
                (Some(runtime), h)
            }
            TokioConfig::ExistingHandle(h) => (None, h.clone()),
        };

        let (task_manager, on_shutdown, task_events_tx, graceful_tasks) =
            TaskManager::new_parts(handle.clone());

        #[cfg(feature = "rayon")]
        let (
            cpu_pool,
            rpc_pool,
            storage_pool,
            blocking_guard,
            proof_storage_worker_pool,
            proof_account_worker_pool,
            prewarming_pool,
            bal_streaming_pool,
            state_trie_overlay_worker_pool,
        ) = {
            let default_threads = config.rayon.default_thread_count();
            let rpc_threads = config.rayon.rpc_threads.unwrap_or(default_threads);

            let cpu_pool = build_pool_with_panic_handler(
                ThreadPoolBuilder::new()
                    .num_threads(default_threads)
                    .thread_name(|i| format!("cpu-{i:02}")),
            )?;

            let rpc_raw = build_pool_with_panic_handler(
                ThreadPoolBuilder::new()
                    .num_threads(rpc_threads)
                    .thread_name(|i| format!("rpc-{i:02}")),
            )?;
            let rpc_pool = BlockingTaskPool::new(rpc_raw);

            let storage_threads =
                config.rayon.storage_threads.unwrap_or(DEFAULT_STORAGE_POOL_THREADS);
            let storage_pool = build_pool_with_panic_handler(
                ThreadPoolBuilder::new()
                    .num_threads(storage_threads)
                    .thread_name(|i| format!("storage-{i:02}")),
            )?;

            let blocking_guard = BlockingTaskGuard::new(config.rayon.max_blocking_tasks);

            // `cpu_threads` may be zero, which rayon resolves to the automatic count when the
            // cpu pool is built; size the proof pools from that resolved count so a zero never
            // reaches the per-block worker budget.
            let default_proof_worker_threads = cpu_pool.current_num_threads() * 4;

            let proof_storage_worker_threads = config
                .rayon
                .proof_storage_worker_threads_override()
                .unwrap_or(default_proof_worker_threads);
            let proof_storage_worker_pool =
                WorkerPool::new(proof_storage_worker_threads, "proof-strg");

            let proof_account_worker_threads = config
                .rayon
                .proof_account_worker_threads_override()
                .unwrap_or(default_proof_worker_threads);
            let proof_account_worker_pool =
                WorkerPool::new(proof_account_worker_threads, "proof-acct");

            let prewarming_threads = config.rayon.prewarming_threads.unwrap_or(default_threads);
            let prewarming_pool = Arc::new(WorkerPool::new(prewarming_threads, "prewarm"));

            let bal_streaming_threads =
                config.rayon.bal_streaming_threads.unwrap_or(default_threads);
            let bal_streaming_pool = Arc::new(WorkerPool::new(bal_streaming_threads, "bal-stream"));

            let state_trie_overlay_worker_threads = config
                .rayon
                .state_trie_overlay_worker_threads
                .unwrap_or(DEFAULT_STATE_TRIE_OVERLAY_WORKER_THREADS);
            let state_trie_overlay_worker_pool =
                Arc::new(WorkerPool::new(state_trie_overlay_worker_threads, "state-ovly"));

            debug!(
                default_threads,
                rpc_threads,
                storage_threads,
                proof_storage_worker_threads,
                proof_account_worker_threads,
                prewarming_threads,
                bal_streaming_threads,
                state_trie_overlay_worker_threads,
                max_blocking_tasks = config.rayon.max_blocking_tasks,
                "Configured lazy rayon worker pools"
            );

            (
                cpu_pool,
                rpc_pool,
                storage_pool,
                blocking_guard,
                proof_storage_worker_pool,
                proof_account_worker_pool,
                prewarming_pool,
                bal_streaming_pool,
                state_trie_overlay_worker_pool,
            )
        };

        let task_manager_handle = spawn_async(&handle, async move {
            let result = task_manager.await;
            if let Err(ref err) = result {
                debug!("{err}");
            }
            result
        });

        let tokio_runtime = Mutex::new(owned_runtime);
        let task_manager_handle = Mutex::new(Some(task_manager_handle));
        let (shutdown_request, on_shutdown_request) = signal();
        let inner = RuntimeInner {
            tokio_runtime,
            handle,
            on_shutdown,
            on_shutdown_request,
            shutdown_request: Mutex::new(Some(shutdown_request)),
            shutdown_request_awaited: AtomicBool::new(false),
            task_events_tx,
            metrics: Default::default(),
            graceful_tasks,
            #[cfg(feature = "rayon")]
            cpu_pool,
            #[cfg(feature = "rayon")]
            rpc_pool,
            #[cfg(feature = "rayon")]
            storage_pool,
            #[cfg(feature = "rayon")]
            blocking_guard,
            #[cfg(feature = "rayon")]
            proof_storage_worker_pool,
            #[cfg(feature = "rayon")]
            proof_account_worker_pool,
            #[cfg(feature = "rayon")]
            proof_submission: parking_lot::Mutex::new(()),
            #[cfg(feature = "rayon")]
            proof_storage_worker_threads_override: config
                .rayon
                .proof_storage_worker_threads_override(),
            #[cfg(feature = "rayon")]
            proof_account_worker_threads_override: config
                .rayon
                .proof_account_worker_threads_override(),
            #[cfg(feature = "rayon")]
            prewarming_pool,
            #[cfg(feature = "rayon")]
            bal_streaming_pool,
            #[cfg(feature = "rayon")]
            state_trie_overlay_worker_pool,
            worker_map: WorkerMap::new(),
            task_manager_handle,
        };

        Ok(Runtime(Arc::new(inner)))
    }
}

fn spawn_async<F>(handle: &Handle, future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(not(all(feature = "fuzz", dst)))]
    {
        handle.spawn(future)
    }
    #[cfg(all(feature = "fuzz", dst))]
    {
        let _ = handle;
        reth_concurrency::_async::spawn(future)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_concurrency::sync::mpsc;
    use tokio::sync::oneshot;

    #[test]
    fn test_runtime_config_default() {
        let config = RuntimeConfig::default();
        assert!(matches!(config.tokio, TokioConfig::Owned { .. }));
    }

    #[test]
    fn cpu_cores_override_sizes_tokio_workers() {
        let config = RuntimeConfig::default().with_cpu_cores(NonZeroUsize::new(8).unwrap());
        assert!(matches!(config.tokio, TokioConfig::Owned { worker_threads: Some(8), .. }));
    }

    #[test]
    fn cpu_cores_override_preserves_explicit_tokio_workers() {
        let config = RuntimeConfig::default()
            .with_tokio(TokioConfig::with_worker_threads(2))
            .with_cpu_cores(NonZeroUsize::new(8).unwrap());
        assert!(matches!(config.tokio, TokioConfig::Owned { worker_threads: Some(2), .. }));
    }

    #[reth_concurrency::test]
    fn cpu_cores_override_preserves_existing_tokio_runtime() {
        let runtime = TokioRuntime::new().unwrap();
        let config = RuntimeConfig::default()
            .with_tokio(TokioConfig::existing_handle(runtime.handle().clone()))
            .with_cpu_cores(NonZeroUsize::new(8).unwrap());
        assert!(matches!(config.tokio, TokioConfig::ExistingHandle(_)));
    }

    #[cfg(feature = "rayon")]
    #[reth_concurrency::test]
    fn cpu_cores_override_sizes_cpu_pools() {
        let runtime = RuntimeBuilder::new(
            RuntimeConfig::default().with_cpu_cores(NonZeroUsize::new(5).unwrap()),
        )
        .build()
        .unwrap();
        #[cfg(not(all(feature = "fuzz", dst)))]
        assert_eq!(runtime.handle().metrics().num_workers(), 5);
        assert_eq!(runtime.cpu_pool().current_num_threads(), 5);
        assert_eq!(
            crate::test_utils::block_on(
                runtime.rpc_pool().spawn(reth_concurrency::sync::rayon::current_num_threads)
            )
            .unwrap(),
            5
        );
        assert_eq!(runtime.prewarming_pool().current_num_threads(), 5);
        assert_eq!(runtime.bal_streaming_pool().current_num_threads(), 5);
        assert_eq!(runtime.proof_storage_worker_pool().num_threads(), 20);
        assert_eq!(runtime.proof_account_worker_pool().num_threads(), 20);
        assert_eq!(runtime.storage_pool().current_num_threads(), DEFAULT_STORAGE_POOL_THREADS);
        assert_eq!(
            runtime.state_trie_overlay_worker_pool().num_threads(),
            DEFAULT_STATE_TRIE_OVERLAY_WORKER_THREADS
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn cpu_cores_override_preserves_explicit_cpu_threads() {
        let config = RuntimeConfig::default()
            .with_rayon(RayonConfig { cpu_threads: Some(2), ..Default::default() })
            .with_cpu_cores(NonZeroUsize::new(8).unwrap());
        assert_eq!(config.rayon.default_thread_count(), 2);
    }

    #[reth_concurrency::test]
    fn test_runtime_config_existing_handle() {
        let rt = TokioRuntime::new().unwrap();
        let config =
            Runtime::test_config().with_tokio(TokioConfig::existing_handle(rt.handle().clone()));
        assert!(matches!(config.tokio, TokioConfig::ExistingHandle(_)));
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn test_rayon_config_thread_count() {
        let config = RayonConfig::default();
        let count = config.default_thread_count();
        assert!(count >= 1);
    }

    #[cfg(feature = "rayon")]
    #[reth_concurrency::test]
    fn zero_cpu_threads_still_size_the_proof_pools() {
        let rt = TokioRuntime::new().unwrap();
        let mut config =
            Runtime::test_config().with_tokio(TokioConfig::existing_handle(rt.handle().clone()));
        config.rayon.cpu_threads = Some(0);
        config.rayon.proof_storage_worker_threads = None;
        config.rayon.proof_account_worker_threads = None;
        let runtime = RuntimeBuilder::new(config).build().unwrap();

        let resolved = runtime.cpu_pool().current_num_threads();
        assert!(resolved >= 1);
        assert_eq!(runtime.proof_storage_worker_pool().current_num_threads(), resolved * 4);
        assert_eq!(runtime.proof_account_worker_pool().current_num_threads(), resolved * 4);
    }

    #[cfg(feature = "rayon")]
    #[reth_concurrency::test]
    fn proof_worker_threads_keep_pinned_counts() {
        let rt = TokioRuntime::new().unwrap();
        for configured in [1, 8, 16, 17, 64] {
            let mut config = Runtime::test_config()
                .with_tokio(TokioConfig::existing_handle(rt.handle().clone()));
            config.rayon.proof_storage_worker_threads = Some(configured);
            config.rayon.proof_account_worker_threads = Some(configured);
            let runtime = RuntimeBuilder::new(config).build().unwrap();
            assert_eq!(runtime.proof_storage_worker_pool().current_num_threads(), configured);
            assert_eq!(runtime.proof_account_worker_pool().current_num_threads(), configured);
            assert_eq!(runtime.proof_storage_worker_threads_override(), Some(configured));
            assert_eq!(runtime.proof_account_worker_threads_override(), Some(configured));
        }
    }

    #[cfg(feature = "rayon")]
    #[reth_concurrency::test]
    fn zero_proof_worker_threads_use_the_default() {
        let rt = TokioRuntime::new().unwrap();
        let mut config =
            Runtime::test_config().with_tokio(TokioConfig::existing_handle(rt.handle().clone()));
        config.rayon.proof_storage_worker_threads = Some(0);
        config.rayon.proof_account_worker_threads = Some(0);
        let runtime = RuntimeBuilder::new(config).build().unwrap();

        let default = runtime.cpu_pool().current_num_threads() * 4;
        assert_eq!(runtime.proof_storage_worker_pool().current_num_threads(), default);
        assert_eq!(runtime.proof_account_worker_pool().current_num_threads(), default);
        assert_eq!(runtime.proof_storage_worker_threads_override(), None);
        assert_eq!(runtime.proof_account_worker_threads_override(), None);
    }

    #[reth_concurrency::test]
    fn test_runtime_builder() {
        let rt = TokioRuntime::new().unwrap();
        let config =
            Runtime::test_config().with_tokio(TokioConfig::existing_handle(rt.handle().clone()));
        let runtime = RuntimeBuilder::new(config).build().unwrap();
        let _ = runtime.handle();
    }

    // Exercises native Tokio runtime ownership or OS-thread behavior.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn last_runtime_clone_can_drop_on_its_worker() {
        use crate::test_utils;

        test_utils::run(|| {
            let runtime = RuntimeBuilder::new(Runtime::test_config()).build().unwrap();
            let task_runtime = runtime.clone();
            let (release, wait) = oneshot::channel();
            let task = runtime.handle().spawn(async move {
                wait.await.unwrap();
                drop(task_runtime);
            });

            thread::spawn(move || drop(runtime)).join().unwrap();
            release.send(()).unwrap();
            Handle::current().block_on(task).unwrap();
        });
    }

    // Exercises native Tokio runtime ownership or OS-thread behavior.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn shutdown_with_live_runtime_clones() {
        use crate::test_utils;
        use std::future;

        test_utils::run(|| {
            let runtime = RuntimeBuilder::new(Runtime::test_config()).build().unwrap();
            let retained = runtime.clone();
            let task_runtime = runtime.clone();
            let (started, ready) = oneshot::channel();
            let task = runtime.handle().spawn(async move {
                let _runtime = task_runtime;
                started.send(()).unwrap();
                future::pending::<()>().await;
            });
            Handle::current().block_on(ready).unwrap();

            thread::spawn(move || runtime.shutdown_timeout(Duration::from_secs(5))).join().unwrap();

            assert!(Handle::current().block_on(task).unwrap_err().is_cancelled());
            assert!(Handle::current()
                .block_on(retained.handle().spawn(async {}))
                .unwrap_err()
                .is_cancelled());
            retained.shutdown_timeout(Duration::from_secs(5));
        });
    }

    // Exercises native Tokio runtime ownership or OS-thread behavior.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn shutdown_preserves_external_runtime() {
        use crate::test_utils;

        test_utils::run(|| {
            let runtime = RuntimeBuilder::new(
                Runtime::test_config().with_tokio(TokioConfig::existing_handle(Handle::current())),
            )
            .build()
            .unwrap();
            let retained = runtime.clone();

            runtime.shutdown_timeout(Duration::from_secs(5));

            assert_eq!(
                Handle::current().block_on(retained.handle().spawn(async { 42 })).unwrap(),
                42
            );
        });
    }

    // Exercises native Tokio runtime ownership or OS-thread behavior.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[reth_concurrency::test]
    fn critical_os_thread_uses_requested_name() {
        let runtime = Runtime::test();
        let (tx, rx) = mpsc::channel();

        let handle = runtime.spawn_critical_os_thread(
            "critical-os-test",
            "critical os thread test",
            async move {
                let name = thread::current().name().unwrap().to_string();
                tx.send(name).unwrap();
            },
        );

        let name = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(name, "critical-os-test");
        handle.join().unwrap();
    }

    // Exercises native Tokio runtime ownership or OS-thread behavior.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[reth_concurrency::test]
    fn critical_os_thread_panic_is_reported() {
        let runtime = Runtime::test();
        let manager_handle = runtime.take_task_manager_handle().unwrap();

        let handle = runtime.spawn_critical_os_thread(
            "critical-os-panic",
            "critical os thread panic test",
            async { panic!("critical os thread panic") },
        );

        let err =
            runtime.handle().block_on(async move { manager_handle.await.unwrap().unwrap_err() });
        assert_eq!(err.task_name, "critical os thread panic test");
        assert_eq!(err.error, Some("critical os thread panic".to_string()));
        handle.join().unwrap();
    }

    #[cfg(feature = "rayon")]
    #[reth_concurrency::test]
    fn test_worker_pools_are_lazy() {
        let runtime = Runtime::test();

        // Worker pools are lazy — not initialized until first access.
        assert!(!runtime.0.bal_streaming_pool.is_initialized());
        assert!(!runtime.0.proof_storage_worker_pool.is_initialized());
        assert!(!runtime.0.state_trie_overlay_worker_pool.is_initialized());

        // Accessing them triggers initialization and returns the configured thread count.
        assert_eq!(runtime.bal_streaming_pool().current_num_threads(), 2);
        assert!(runtime.0.bal_streaming_pool.is_initialized());

        assert_eq!(runtime.proof_storage_worker_pool().current_num_threads(), 2);
        assert_eq!(runtime.proof_account_worker_pool().current_num_threads(), 2);
        assert_eq!(runtime.prewarming_pool().current_num_threads(), 2);
        assert_eq!(runtime.state_trie_overlay_worker_pool().current_num_threads(), 2);
    }

    #[reth_concurrency::test]
    async fn service_can_release_a_blocking_worker() {
        let runtime = Runtime::test();
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = oneshot::channel();

        let service = runtime.spawn_critical_task("release worker", async move {
            started_rx.await.unwrap();
            release_tx.send(()).unwrap();
        });
        runtime.spawn_blocking_task_detached(async move {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            done_tx.send(()).unwrap();
        });

        done_rx.await.unwrap();
        service.await.unwrap();
    }

    #[reth_concurrency::test]
    async fn signal_tasks_run_in_async_tests() {
        let runtime = Runtime::test();
        let (signal_tx, signal_rx) = oneshot::channel();
        let (graceful_tx, graceful_rx) = oneshot::channel();
        let (critical_tx, critical_rx) = oneshot::channel();

        runtime.spawn_with_signal(|_| async move { signal_tx.send(()).unwrap() });
        runtime
            .spawn_with_graceful_shutdown_signal(|_| async move { graceful_tx.send(()).unwrap() });
        runtime.spawn_critical_with_graceful_shutdown_signal("critical", |_| async move {
            critical_tx.send(()).unwrap()
        });

        signal_rx.await.unwrap();
        graceful_rx.await.unwrap();
        critical_rx.await.unwrap();
    }
}
