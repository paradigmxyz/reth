//! Explicit entry point for a blocking workload.

use super::time::Duration;

#[cfg(all(feature = "fuzz", dst))]
use super::deterministic;

/// Runs a workload using the backend selected by the `fuzz` feature and `dst` cfg.
///
/// Simulation runs one execution, using round-robin scheduling by default.
/// On exit, async tasks are cancelled and synchronous threads
/// are drained before stopping the virtual clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct Runtime {
    #[cfg(all(feature = "fuzz", dst))]
    seed: Option<u64>,
    #[cfg(all(feature = "fuzz", dst))]
    start_time: Duration,
}

impl Runtime {
    /// Creates an execution entry point.
    pub const fn new() -> Self {
        Self {
            #[cfg(all(feature = "fuzz", dst))]
            seed: None,
            #[cfg(all(feature = "fuzz", dst))]
            start_time: Duration::ZERO,
        }
    }

    /// Schedules simulated threads and async tasks using a seeded random scheduler.
    ///
    /// Each run starts from the same seed so a deterministic workload can replay its
    /// interleaving. Shuttle's `SHUTTLE_RANDOM_SEED` environment variable overrides `seed`.
    #[cfg(all(feature = "fuzz", dst))]
    pub const fn with_seed(seed: u64) -> Self {
        Self { seed: Some(seed), ..Self::new() }
    }

    /// Starts each run's simulated system clock at `since_epoch`, instead of the Unix epoch.
    ///
    /// Use this for code that compares the system time with a schedule, such as hardfork
    /// timestamps. Monotonic time is unaffected, and native builds keep the host clock.
    #[cfg_attr(
        not(all(feature = "fuzz", dst)),
        expect(unused_mut, unused_variables, reason = "Native time comes from the host.")
    )]
    pub const fn with_start_time(mut self, since_epoch: Duration) -> Self {
        #[cfg(all(feature = "fuzz", dst))]
        {
            self.start_time = since_epoch;
        }
        self
    }

    /// Arms a one-shot crash in the current simulation, shared by all threads and async tasks.
    ///
    /// The scheduler allows `steps` more task dispatches, then calls `terminate` before the
    /// next dispatch. Zero fires at the next scheduling point, not inside this call. The caller
    /// can park to let background work proceed. If execution ends first, the callback is discarded.
    ///
    /// The callback runs inside the scheduler and must terminate the worker process without
    /// unwinding or using simulated primitives.
    ///
    /// # Panics
    ///
    /// Panics outside a simulation or if a crash is already armed.
    #[cfg(all(feature = "fuzz", dst))]
    pub fn crash_after_steps(steps: u64, terminate: fn() -> !) {
        deterministic::arm_crash(steps, terminate);
    }

    /// Runs `work` and returns its result after simulation teardown completes.
    ///
    /// Generate Arbitrary and property-test inputs before calling `run`, then move
    /// owned inputs into `work`. Derived Arbitrary implementations can use native
    /// recursion-count thread-local state, which is not simulated.
    ///
    /// Simulated primitives must be created inside `work`, not captured from a
    /// previous execution or returned from it. Runs may not be nested. Panics
    /// propagate to the caller. Simulation cancels selected async tasks and waits for selected
    /// synchronous threads, including thread-local cleanup, before checking for pending timers.
    /// Dropping a thread handle still detaches it without blocking the caller. Detached threads
    /// must terminate; blocked threads still deadlock rather than being discarded.
    ///
    /// Simulation has no step limit and Shuttle retains every scheduling step. Run workloads
    /// in a worker process with external time and memory limits. Virtual time advances
    /// automatically only when no workload task is runnable, or explicitly through async
    /// paused-clock controls; yielding while polling for a timer can run forever.
    /// After a failed execution, Shuttle may abandon suspended task stacks without running
    /// destructors, retaining resources owned by those stacks. Restart the worker instead of
    /// repeatedly catching execution failures and continuing in the same process.
    pub fn run<F, T>(&self, work: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        #[cfg(not(all(feature = "fuzz", dst)))]
        {
            work()
        }
        #[cfg(all(feature = "fuzz", dst))]
        {
            deterministic::run(self.seed, self.start_time, work)
        }
    }

    /// Runs an async workload. Construct its resources in `work` so they live
    /// within one execution. The future itself may be non-`Send`.
    ///
    /// Native workloads use a current-thread Tokio runtime. In DST, selected async
    /// tasks and timers share the synchronous workload's scheduler and virtual clock.
    /// Unfinished selected async tasks are cancelled and selected synchronous threads are
    /// drained on exit, including their thread-local cleanup.
    #[cfg(feature = "async")]
    pub fn run_async<F, T>(&self, work: impl FnOnce() -> F + Send + 'static) -> T
    where
        F: Future<Output = T>,
        T: Send + 'static,
    {
        self.run_async_with_config(AsyncConfig::default(), work)
    }

    /// Runs an async workload with native Tokio test configuration.
    ///
    /// Native execution honors the runtime flavor, worker count and paused clock. DST models
    /// either flavor on one scheduler: `worker_threads` does not create OS threads, and time
    /// stays virtual even without `start_paused`. The latter controls the preconditions of
    /// explicit clock operations. Native I/O and native Tokio service tasks are unsupported;
    /// use selected tasks and timers. Unfinished selected async tasks are cancelled and
    /// drained on exit; selected synchronous threads are then drained before stopping time.
    ///
    /// Panics for a zero worker count, a worker count on the current-thread flavor, a paused
    /// multi-thread runtime, or `start_paused` without the `async-test` feature.
    #[cfg(feature = "async")]
    pub fn run_async_with_config<F, T>(
        &self,
        config: AsyncConfig,
        work: impl FnOnce() -> F + Send + 'static,
    ) -> T
    where
        F: Future<Output = T>,
        T: Send + 'static,
    {
        assert!(config.worker_threads != Some(0), "worker_threads must be greater than zero");
        assert!(
            config.worker_threads.is_none() || config.flavor != AsyncRuntimeFlavor::CurrentThread,
            "worker_threads requires the multi-thread runtime"
        );
        assert!(
            !config.start_paused || config.flavor == AsyncRuntimeFlavor::CurrentThread,
            "start_paused requires the current-thread runtime"
        );
        assert!(
            !config.start_paused || cfg!(feature = "async-test"),
            "start_paused requires the async-test feature"
        );
        #[cfg(all(feature = "fuzz", dst))]
        {
            self.run(move || {
                #[cfg(feature = "async-test")]
                deterministic::set_start_paused(config.start_paused);
                shuttle::future::block_on(work())
            })
        }
        #[cfg(not(all(feature = "fuzz", dst)))]
        {
            let mut builder = match config.flavor {
                AsyncRuntimeFlavor::CurrentThread => tokio::runtime::Builder::new_current_thread(),
                #[cfg(not(target_family = "wasm"))]
                AsyncRuntimeFlavor::MultiThread => tokio::runtime::Builder::new_multi_thread(),
            };
            if let Some(threads) = config.worker_threads {
                builder.worker_threads(threads);
            }
            #[cfg(feature = "async-test")]
            builder.start_paused(config.start_paused);
            let runtime = builder.enable_all().build().expect("async runtime construction failed");
            // Construct the workload inside Tokio, but keep the deferred root small on the stack.
            let future = core::pin::pin!(async move { Box::pin(work()).await });
            let future: core::pin::Pin<&mut dyn Future<Output = T>> = future;
            runtime.block_on(future)
        }
    }
}

/// Native runtime flavor used by an async workload; DST models either on one scheduler.
#[cfg(feature = "async")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AsyncRuntimeFlavor {
    /// Polls native tasks on the calling thread.
    #[default]
    CurrentThread,
    /// Polls native tasks on Tokio's worker pool. Unavailable on `WebAssembly`.
    #[cfg(not(target_family = "wasm"))]
    MultiThread,
}

/// Tokio-compatible async workload settings, validated before entering the runtime.
#[cfg(feature = "async")]
#[derive(Clone, Copy, Debug, Default)]
pub struct AsyncConfig {
    /// Native task executor flavor; DST always uses one modeled scheduler.
    pub flavor: AsyncRuntimeFlavor,
    /// Native worker count, or `None` for Tokio's default. Requires `MultiThread`.
    pub worker_threads: Option<usize>,
    /// Enables paused-clock controls. Requires `CurrentThread` and `async-test`.
    pub start_paused: bool,
}
