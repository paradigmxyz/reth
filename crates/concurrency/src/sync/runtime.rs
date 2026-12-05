//! Explicit entry point for a blocking workload.

#[cfg(all(feature = "fuzz", dst))]
use super::deterministic;

#[cfg(all(feature = "async-test", feature = "fuzz", dst))]
use std::rc::Rc;
#[cfg(all(feature = "async-test", feature = "fuzz", dst))]
use tokio::{runtime::Handle, task::LocalSet};

#[cfg(all(feature = "async-test", feature = "fuzz", dst))]
tokio::task_local! {
    // Scoped around the whole simulation workload so logical workers can enqueue service tasks.
    static SERVICES: (tokio::runtime::Id, Rc<LocalSet>);
}

/// Runs a workload using the backend selected by the `fuzz` feature and `dst` cfg.
///
/// Runtime construction exposes no scheduler configuration. [`Runtime::run`] simulates one fixed
/// round-robin execution, and [`Runtime::explore`] can also search random schedules; every spawned
/// task must finish before returning.
#[derive(Clone, Copy, Debug, Default)]
pub struct Runtime;

impl Runtime {
    /// Creates an execution entry point.
    pub const fn new() -> Self {
        Self
    }

    /// Runs `work` and returns its result. Callers must join or finish spawned work.
    ///
    /// Generate Arbitrary and property-test inputs before calling `run`, then move
    /// owned inputs into `work`. Derived Arbitrary implementations can use native
    /// recursion-count thread-local state, which is not simulated.
    ///
    /// Simulated primitives must be created inside `work`, not captured from a
    /// previous execution or returned from it. Runs may not be nested. Panics
    /// propagate to the caller. Simulation rejects a workload that returns with
    /// pending timers, or whose unfinished tasks later attempt a timed operation;
    /// finish or join spawned work before `work` returns.
    ///
    /// Simulation has no step limit and Shuttle retains every scheduling step. Run workloads
    /// in a worker process with external time and memory limits. Virtual time advances only
    /// when no workload task is runnable; yielding while polling for a timer can run forever.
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
            deterministic::run(work)
        }
    }

    /// Runs `work` like [`Self::run`]. In simulation with `RETH_DST_ITERATIONS` set, it reruns
    /// `work` under that many seeded random schedules instead and prints `RETH_DST_SEED`, which
    /// replays the same schedules.
    pub fn explore<F, T>(&self, work: F) -> T
    where
        F: Fn() -> T + Send + Sync + 'static,
        T: Send + 'static,
    {
        #[cfg(not(all(feature = "fuzz", dst)))]
        {
            work()
        }
        #[cfg(all(feature = "fuzz", dst))]
        {
            deterministic::explore(work)
        }
    }

    /// Runs an in-process async test. Construct the fixture in `work` so its resources live
    /// within one execution. The future itself may be non-`Send`.
    ///
    /// Native tests use a current-thread Tokio runtime. In simulation, Shuttle drives the
    /// request and the Tokio local set used by Reth's service spawner. Blocking workers run
    /// as separate logical tasks. The local set cancels unfinished services when the test
    /// returns. Tokio time stays paused and the test must complete using in-process wakeups.
    #[cfg(feature = "async-test")]
    pub fn run_async<F, T>(&self, work: impl FnOnce() -> F + Send + 'static) -> T
    where
        F: Future<Output = T>,
        T: Send + 'static,
    {
        self.run(move || block_on_async(work))
    }

    /// Runs an async test like [`Self::run_async`], exploring schedules like [`Self::explore`].
    #[cfg(feature = "async-test")]
    pub fn explore_async<F, T>(&self, work: impl Fn() -> F + Send + Sync + 'static) -> T
    where
        F: Future<Output = T>,
        T: Send + 'static,
    {
        self.explore(move || block_on_async(&work))
    }

    /// Returns the service executor for `handle` inside its active async simulation.
    /// Other Tokio runtimes and callers outside that simulation use their own executors.
    #[cfg(all(feature = "async-test", feature = "fuzz", dst))]
    pub fn local_services(handle: &Handle) -> Option<Rc<LocalSet>> {
        SERVICES
            .try_with(|(id, services)| (*id == handle.id()).then(|| Rc::clone(services)))
            .ok()
            .flatten()
    }

    /// Spawns `future` as its own task inside [`Self::run_async`]. Simulation schedules it as
    /// a separate Shuttle task, so its polls interleave with the test and other spawned tasks.
    #[cfg(feature = "async-test")]
    pub fn spawn<F>(future: F) -> impl Future<Output = F::Output> + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        #[cfg(all(feature = "fuzz", dst))]
        let task = shuttle::future::spawn(future);
        #[cfg(not(all(feature = "fuzz", dst)))]
        let task = tokio::spawn(future);
        async move { task.await.expect("spawned task panicked") }
    }
}

// Builds a Tokio runtime for one execution and blocks on the future `work` creates.
#[cfg(feature = "async-test")]
fn block_on_async<F: Future>(work: impl FnOnce() -> F) -> F::Output {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    #[cfg(all(feature = "fuzz", dst))]
    builder.start_paused(true);
    let runtime = builder.enable_all().build().unwrap();
    #[cfg(not(all(feature = "fuzz", dst)))]
    {
        runtime.block_on(async move { work().await })
    }
    #[cfg(all(feature = "fuzz", dst))]
    {
        let _entered = runtime.enter();
        let services = Rc::new(LocalSet::new());
        SERVICES.sync_scope((runtime.handle().id(), services.clone()), || {
            shuttle::future::block_on(services.run_until(work()))
        })
    }
}

#[cfg(all(test, feature = "async-test", feature = "fuzz", dst))]
mod tests {
    use super::*;
    use std::future::pending;

    #[test]
    fn local_services_are_scoped_to_the_test_runtime() {
        let other = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let other_handle = other.handle().clone();
        let (handle, service) = Runtime::new().run_async(move || async move {
            assert!(Runtime::local_services(&other_handle).is_none());
            let handle = Handle::current();
            let service = Runtime::local_services(&handle).unwrap().spawn_local(pending::<()>());
            (handle, service)
        });

        assert!(Runtime::local_services(&handle).is_none());
        assert!(other.block_on(service).unwrap_err().is_cancelled());
    }
}
