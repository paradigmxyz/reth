//! Compute pools backed by Rayon normally and Shuttle logical threads under `fuzz` plus `--cfg
//! dst`.

use std::{
    any::Any,
    mem,
    panic::{catch_unwind, AssertUnwindSafe},
};

#[cfg(all(feature = "fuzz", dst))]
pub use deterministic::*;
#[cfg(not(all(feature = "fuzz", dst)))]
pub use rayon::{
    current_num_threads, current_thread_index, in_place_scope, join, scope, spawn, spawn_fifo,
    BroadcastContext, Scope, ThreadPool, ThreadPoolBuildError, ThreadPoolBuilder,
};

/// Drops a caught panic payload without letting its destructor interrupt worker cleanup.
///
/// If the destructor itself panics, the new payload is forgotten to prevent recursion.
pub fn discard_panic(panic: Box<dyn Any + Send>) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
        mem::forget(panic);
    }
}

#[cfg(all(feature = "fuzz", dst))]
mod deterministic {
    use super::discard_panic;
    use crate::sync::deterministic::{with_pool_slots, Waiter};
    use shuttle::{
        sync::{mpsc, Mutex},
        thread, thread_local,
    };
    use std::{
        any::Any,
        cell::RefCell,
        error::Error,
        fmt, mem,
        panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, OnceLock,
        },
    };

    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "Native identities outlive executions; pool occupancy and waiters are execution-local."
    )]
    static NEXT_POOL: AtomicUsize = AtomicUsize::new(1);
    #[allow(
        clippy::disallowed_types,
        clippy::disallowed_methods,
        reason = "Native storage retains only pool configuration; scheduling state is execution-local."
    )]
    static GLOBAL_POOL: OnceLock<ThreadPool> = OnceLock::new();

    thread_local! {
        static CONTEXT: RefCell<Option<WorkerContext>> = RefCell::new(None);
    }

    type Panic = Box<dyn Any + Send + 'static>;
    type PanicHandler = Arc<dyn Fn(Panic) + Send + Sync>;
    type Job<'env> = Box<dyn FnOnce(&Scope<'env>) + Send + 'env>;

    /// A compute pool whose jobs are managed by Shuttle's scheduler.
    #[derive(Clone)]
    pub struct ThreadPool {
        id: usize,
        names: Arc<Vec<Option<String>>>,
        panic_handler: Option<PanicHandler>,
    }

    impl ThreadPool {
        /// Returns the number of logical workers configured for this pool.
        pub fn current_num_threads(&self) -> usize {
            self.names.len()
        }

        /// Returns this job's logical index when it belongs to this pool.
        pub fn current_thread_index(&self) -> Option<usize> {
            CONTEXT.with(|context| {
                context
                    .borrow()
                    .as_ref()
                    .filter(|c| c.pool.id == self.id && c.owns_slot)
                    .map(|c| c.index)
            })
        }

        /// Executes on a logical worker, inline only when already on this pool.
        ///
        /// External calls use a separate task so they do not inherit the caller's thread-locals.
        /// Logical worker-local storage is not retained between separate jobs.
        pub fn install<T: Send>(&self, f: impl FnOnce() -> T + Send) -> T {
            if self.current_thread_index().is_some() {
                f()
            } else {
                without_current_slot(|| {
                    thread::scope(|threads| {
                        let result = threads
                            .spawn(|| catch_unwind(AssertUnwindSafe(|| self.execute(None, f))))
                            .join()
                            .unwrap_or_else(|panic| resume_unwind(panic));
                        result.unwrap_or_else(|panic| resume_unwind(panic))
                    })
                })
            }
        }

        /// Starts a scheduler-managed job, waiting for pool capacity before executing it.
        pub fn spawn(&self, f: impl FnOnce() + Send + 'static) {
            let pool = self.clone();
            let handle = thread::Builder::new()
                .name(self.names[0].clone().unwrap_or_else(|| "compute".into()))
                .spawn(move || {
                    pool.execute(None, || {
                        if let Err(panic) = catch_unwind(AssertUnwindSafe(f)) {
                            if let Some(handler) = &pool.panic_handler {
                                handler(panic);
                            } else {
                                resume_unwind(panic);
                            }
                        }
                    });
                })
                .expect("Shuttle logical thread creation is infallible");
            drop(handle);
        }

        /// Starts a scheduler-managed job; logical scheduling determines execution order.
        pub fn spawn_fifo(&self, f: impl FnOnce() + Send + 'static) {
            self.spawn(f);
        }

        /// Runs one callback per logical worker, exclusively owning each slot until it completes.
        pub fn broadcast<T: Send>(&self, f: impl Fn(BroadcastContext<'_>) -> T + Sync) -> Vec<T> {
            without_current_slot(|| {
                let results = scope_inner(None, |scope| {
                    let (sender, receiver) = mpsc::channel();
                    let f = &f;
                    for index in 0..self.current_num_threads() {
                        let sender = sender.clone();
                        scope.spawn(move |_| {
                            let result = self
                                .execute(Some(index), || f(BroadcastContext { pool: self, index }));
                            sender.send((index, result)).unwrap_or_else(|_| {
                                panic!("broadcast receiver outlives callbacks")
                            });
                        });
                    }
                    drop(sender);
                    receiver.into_iter().collect::<Vec<_>>()
                });
                let mut results = results;
                results.sort_unstable_by_key(|(index, _)| *index);
                results.into_iter().map(|(_, result)| result).collect()
            })
        }

        /// Runs the borrowing callback inline; its children exclusively acquire this pool's slots.
        ///
        /// An external caller does not consume pool capacity. A caller already on this pool keeps
        /// its slot while the callback runs, releasing it while draining completed scope work.
        pub fn in_place_scope<'env, T>(&self, f: impl FnOnce(&Scope<'env>) -> T) -> T {
            scope_inner(Some(self.clone()), f)
        }

        /// Executes the scope callback on this pool, draining descendants before unwinding.
        ///
        /// When multiple jobs panic, the first recorded panic propagates after draining.
        pub fn scope<'env, T: Send>(&self, f: impl FnOnce(&Scope<'env>) -> T + Send) -> T {
            self.install(|| self.in_place_scope(f))
        }

        /// Returns a stable identity for logical worker-local state owned by this pool.
        pub const fn id(&self) -> usize {
            self.id
        }

        fn execute<T>(&self, index: Option<usize>, f: impl FnOnce() -> T) -> T {
            let index = self.acquire(index);
            let _lease = Lease { pool: self.clone(), index };
            WorkerContext { pool: self.clone(), index, owns_slot: true }.with(f)
        }

        fn acquire(&self, index: Option<usize>) -> usize {
            // A private notification leaves the caller's public park token untouched.
            let waiter = Waiter::new();
            loop {
                let available = with_pool_slots(self.id, self.current_num_threads(), |slots| {
                    let available = match index {
                        Some(index) => (!slots.occupied[index]).then_some(index),
                        None => slots.occupied.iter().position(|occupied| !occupied),
                    };
                    if let Some(index) = available {
                        slots.occupied[index] = true;
                    } else {
                        slots.waiters.push(waiter.clone());
                    }
                    available
                });
                if let Some(index) = available {
                    return index;
                }
                waiter.wait();
            }
        }

        fn release(&self, index: usize) {
            let waiters = with_pool_slots(self.id, self.current_num_threads(), |slots| {
                slots.occupied[index] = false;
                mem::take(&mut slots.waiters)
            });
            for waiter in waiters {
                waiter.notify();
            }
        }

        fn current() -> Option<Self> {
            CONTEXT.with(|context| context.borrow().as_ref().map(|context| context.pool.clone()))
        }

        #[allow(
            clippy::disallowed_methods,
            reason = "Global pool configuration is shared across executions, not used to schedule or wait for work."
        )]
        fn global() -> Self {
            GLOBAL_POOL
                .get_or_init(|| {
                    ThreadPoolBuilder::new()
                        .build()
                        .expect("logical pool construction is infallible")
                })
                .clone()
        }
    }

    impl fmt::Debug for ThreadPool {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("ThreadPool")
                .field("num_threads", &self.current_num_threads())
                .finish_non_exhaustive()
        }
    }

    /// Configures a deterministic compute pool without starting native worker threads.
    #[derive(Default)]
    pub struct ThreadPoolBuilder {
        num_threads: usize,
        thread_name: Option<Box<dyn FnMut(usize) -> String + Send>>,
        panic_handler: Option<PanicHandler>,
    }

    impl ThreadPoolBuilder {
        /// Creates a builder with one logical worker by default.
        pub fn new() -> Self {
            Self::default()
        }
        /// Sets the logical worker count, capped at Rayon's maximum.
        ///
        /// Zero selects the deterministic default of one.
        pub const fn num_threads(mut self, threads: usize) -> Self {
            self.num_threads = threads;
            self
        }
        /// Configures worker names for native API compatibility.
        ///
        /// Shuttle fixes task metadata before slots are leased: unscoped tasks use worker zero's
        /// name, while new scoped tasks (including external installs) are unnamed. Names do not
        /// track worker leases.
        pub fn thread_name(mut self, name: impl FnMut(usize) -> String + Send + 'static) -> Self {
            self.thread_name = Some(Box::new(name));
            self
        }
        /// Sets the handler for panics from unscoped jobs.
        pub fn panic_handler(mut self, handler: impl Fn(Panic) + Send + Sync + 'static) -> Self {
            self.panic_handler = Some(Arc::new(handler));
            self
        }
        /// Configures the process-wide logical pool, returning an error if it is already
        /// configured.
        #[allow(
            clippy::disallowed_methods,
            reason = "Only process-wide pool configuration is stored here; scheduling state is execution-local."
        )]
        pub fn build_global(self) -> Result<(), ThreadPoolBuildError> {
            if GLOBAL_POOL.get().is_some() {
                return Err(ThreadPoolBuildError::GlobalPoolAlreadyInitialized);
            }
            // Naming callbacks may yield, so run them outside the native initialization lock.
            // Another task may initialize the global pool while these callbacks are running.
            let pool = self.build()?;
            GLOBAL_POOL.set(pool).map_err(|_| ThreadPoolBuildError::GlobalPoolAlreadyInitialized)
        }
        /// Builds a pool; constructing logical workers cannot fail.
        pub fn build(mut self) -> Result<ThreadPool, ThreadPoolBuildError> {
            let names = (0..self.num_threads.max(1).min(rayon::max_num_threads()))
                .map(|index| self.thread_name.as_mut().map(|name| name(index)))
                .collect();
            Ok(ThreadPool {
                id: NEXT_POOL.fetch_add(1, Ordering::Relaxed),
                names: Arc::new(names),
                panic_handler: self.panic_handler,
            })
        }
    }

    impl fmt::Debug for ThreadPoolBuilder {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("ThreadPoolBuilder")
                .field("num_threads", &self.num_threads)
                .finish_non_exhaustive()
        }
    }

    /// A compute pool could not be installed as the process-wide pool.
    #[derive(Debug)]
    pub enum ThreadPoolBuildError {
        /// The global pool was already configured or used.
        GlobalPoolAlreadyInitialized,
    }
    impl fmt::Display for ThreadPoolBuildError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("the global compute pool is already initialized")
        }
    }
    impl Error for ThreadPoolBuildError {}

    /// Identifies the logical worker executing a broadcast callback.
    #[derive(Debug)]
    pub struct BroadcastContext<'pool> {
        pool: &'pool ThreadPool,
        index: usize,
    }
    impl BroadcastContext<'_> {
        /// Returns the callback's distinct zero-based worker index.
        pub const fn index(&self) -> usize {
            self.index
        }
        /// Returns the total number of callbacks in the broadcast.
        pub fn num_threads(&self) -> usize {
            self.pool.current_num_threads()
        }
    }

    /// A borrowing scope that keeps all submitted jobs alive until they have finished.
    pub struct Scope<'env> {
        sender: mpsc::Sender<Message<'env>>,
    }
    impl<'env> Scope<'env> {
        /// Submits a borrowing job; nested submissions are included in the scope's drain.
        pub fn spawn(&self, f: impl FnOnce(&Self) + Send + 'env) {
            self.sender
                .send(Message::Job(Box::new(f)))
                .unwrap_or_else(|_| panic!("scope dispatcher outlives its jobs"));
        }
    }
    impl fmt::Debug for Scope<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Scope").finish_non_exhaustive()
        }
    }

    enum Message<'env> {
        Job(Job<'env>),
        Done,
    }
    struct Lease {
        pool: ThreadPool,
        index: usize,
    }
    impl Drop for Lease {
        fn drop(&mut self) {
            self.pool.release(self.index);
        }
    }
    #[derive(Clone)]
    struct WorkerContext {
        pool: ThreadPool,
        index: usize,
        owns_slot: bool,
    }
    struct RestoreContext(Option<WorkerContext>);
    impl Drop for RestoreContext {
        fn drop(&mut self) {
            CONTEXT.with(|context| context.replace(self.0.take()));
        }
    }
    impl WorkerContext {
        fn with<T>(self, f: impl FnOnce() -> T) -> T {
            let _restore = RestoreContext(CONTEXT.with(|slot| slot.replace(Some(self))));
            f()
        }
    }
    struct ResumeSlot(WorkerContext);
    impl Drop for ResumeSlot {
        fn drop(&mut self) {
            self.0.pool.acquire(Some(self.0.index));
            CONTEXT.with(|context| {
                context
                    .borrow_mut()
                    .as_mut()
                    .expect("suspended context remains installed")
                    .owns_slot = true;
            });
        }
    }
    fn without_current_slot<T>(f: impl FnOnce() -> T) -> T {
        let context = CONTEXT.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.as_mut().filter(|context| context.owns_slot).map(|context| {
                context.owns_slot = false;
                context.clone()
            })
        });
        let _resume = context.map(|context| {
            context.pool.release(context.index);
            ResumeSlot(context)
        });
        f()
    }

    /// Runs a scope on the caller and drains all spawned jobs, including when the caller panics.
    pub fn in_place_scope<'env, T>(f: impl FnOnce(&Scope<'env>) -> T) -> T {
        scope_inner(Some(ThreadPool::current().unwrap_or_else(ThreadPool::global)), f)
    }

    fn scope_inner<'env, T>(pool: Option<ThreadPool>, f: impl FnOnce(&Scope<'env>) -> T) -> T {
        let (sender, receiver) = mpsc::channel();
        let scope = Scope { sender };
        let first_panic = Mutex::new(None);
        let result = thread::scope(|threads| {
            let scope = &scope;
            let first_panic = &first_panic;
            let dispatcher = threads.spawn(move || {
                let mut running = 1usize;
                while running != 0 {
                    match receiver.recv().expect("scope sender outlives dispatcher") {
                        Message::Job(job) => {
                            running += 1;
                            let pool = pool.clone();
                            threads.spawn(move || {
                                let execute = || {
                                    if let Err(panic) =
                                        catch_unwind(AssertUnwindSafe(|| job(scope)))
                                    {
                                        record_scope_panic(first_panic, panic);
                                    }
                                };
                                if let Some(pool) = pool {
                                    pool.execute(None, execute);
                                } else {
                                    execute();
                                }
                                scope
                                    .sender
                                    .send(Message::Done)
                                    .unwrap_or_else(|_| panic!("scope dispatcher drains all jobs"));
                            });
                        }
                        Message::Done => running -= 1,
                    }
                }
            });
            let result = match catch_unwind(AssertUnwindSafe(|| f(scope))) {
                Ok(value) => Some(value),
                Err(panic) => {
                    record_scope_panic(first_panic, panic);
                    None
                }
            };
            scope
                .sender
                .send(Message::Done)
                .unwrap_or_else(|_| panic!("scope dispatcher drains root completion"));
            without_current_slot(|| {
                dispatcher.join().unwrap_or_else(|panic| resume_unwind(panic));
            });
            result
        });
        if let Some(panic) =
            first_panic.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            resume_unwind(panic);
        }
        result.expect("scope callback returned when no panic was recorded")
    }

    fn record_scope_panic(first_panic: &Mutex<Option<Panic>>, panic: Panic) {
        let mut first = first_panic.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if first.is_none() {
            *first = Some(panic);
        } else {
            // Root and child panics share one winner. Drop losing payloads on the task that
            // caught them, outside the lock, so their destructors cannot stall dispatch.
            drop(first);
            discard_panic(panic);
        }
    }

    /// Runs the callback on the current or global pool and waits for all descendants.
    pub fn scope<'env, T: Send>(f: impl FnOnce(&Scope<'env>) -> T + Send) -> T {
        ThreadPool::current().unwrap_or_else(ThreadPool::global).scope(f)
    }
    /// Returns the current pool size, or the configured global pool size outside a pool.
    pub fn current_num_threads() -> usize {
        ThreadPool::current().unwrap_or_else(ThreadPool::global).current_num_threads()
    }
    /// Returns the current pool identity for indexing logical worker-local state.
    pub fn current_pool_id() -> Option<usize> {
        CONTEXT.with(|context| context.borrow().as_ref().filter(|c| c.owns_slot).map(|c| c.pool.id))
    }
    /// Returns this managed job's logical worker index, or `None` outside a pool.
    pub fn current_thread_index() -> Option<usize> {
        CONTEXT.with(|context| context.borrow().as_ref().filter(|c| c.owns_slot).map(|c| c.index))
    }
    /// Starts a Shuttle job, acquiring current-pool capacity when called from a pool.
    pub fn spawn(f: impl FnOnce() + Send + 'static) {
        ThreadPool::current().unwrap_or_else(ThreadPool::global).spawn(f);
    }
    /// Starts an unscoped job through Shuttle; its scheduler selects execution order.
    pub fn spawn_fifo(f: impl FnOnce() + Send + 'static) {
        spawn(f);
    }
    /// Evaluates two borrowing computations and waits for both before propagating a panic.
    pub fn join<A: Send, B: Send>(
        a: impl FnOnce() -> A + Send,
        b: impl FnOnce() -> B + Send,
    ) -> (A, B) {
        let (sender, receiver) = mpsc::channel();
        let a = scope(|scope| {
            scope.spawn(move |_| {
                let result = catch_unwind(AssertUnwindSafe(b));
                sender.send(result).unwrap_or_else(|_| panic!("join receiver outlives producer"));
            });
            catch_unwind(AssertUnwindSafe(a))
        });
        let b = receiver.recv().expect("join producer completed before scope returned");
        match (a, b) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(a), b) => {
                if let Err(b) = b {
                    discard_panic(b);
                }
                resume_unwind(a)
            }
            (Ok(_), Err(b)) => resume_unwind(b),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::sync::Runtime;
        use shuttle::sync::Barrier;
        use std::time::Duration;

        #[test]
        fn retained_pool_isolated_between_concurrent_executions() {
            assert_concurrent_executions(ThreadPoolBuilder::new().num_threads(2).build().unwrap());
        }

        #[test]
        fn global_pool_isolated_between_concurrent_executions() {
            assert_concurrent_executions(ThreadPool::global());
        }

        #[test]
        fn retained_pool_reusable_between_executions() {
            // This observation counter survives executions; explicit yields schedule the jobs.
            #[allow(
                clippy::disallowed_types,
                reason = "Counts panic callbacks across separate simulations, not execution-local scheduling state."
            )]
            let handled = Arc::new(AtomicUsize::new(0));
            let handler = handled.clone();
            let pool = ThreadPoolBuilder::new()
                .num_threads(2)
                .thread_name(|index| format!("retained-{index}"))
                .panic_handler(move |panic| {
                    assert_eq!(panic.downcast_ref::<&str>(), Some(&"retained job panicked"));
                    handler.fetch_add(1, Ordering::SeqCst);
                })
                .build()
                .unwrap();
            let id = pool.id();
            for expected in 1..=3 {
                let pool = pool.clone();
                let handled = handled.clone();
                Runtime::new().run(move || {
                    assert_eq!(pool.id(), id);
                    assert_eq!(pool.broadcast(|context| context.index()), [0, 1]);
                    let (sender, receiver) = mpsc::channel();
                    pool.spawn(move || {
                        sender.send(thread::current().name().map(str::to_owned)).unwrap();
                    });
                    assert_eq!(receiver.recv().unwrap().as_deref(), Some("retained-0"));
                    pool.spawn(|| panic!("retained job panicked"));
                    for _ in 0..10 {
                        if handled.load(Ordering::SeqCst) == expected {
                            break;
                        }
                        thread::yield_now();
                    }
                    assert_eq!(handled.load(Ordering::SeqCst), expected);
                });
            }
        }

        #[test]
        fn pool_capacity_shared_and_released_on_unwind() {
            let pool = ThreadPoolBuilder::new().num_threads(1).build().unwrap();
            Runtime::new().run(move || {
                let mut waiter = None;
                let panic = catch_unwind(AssertUnwindSafe(|| {
                    pool.install(|| {
                        let contender = pool.clone();
                        waiter = Some(thread::spawn(move || {
                            contender.install(|| contender.current_thread_index())
                        }));
                        wait_for_slot_waiter(&pool);
                        panic!("slot owner panicked");
                    });
                }))
                .unwrap_err();
                assert_eq!(panic.downcast_ref::<&str>(), Some(&"slot owner panicked"));
                assert_eq!(waiter.unwrap().join().unwrap(), Some(0));
                with_pool_slots(pool.id(), 1, |slots| {
                    assert_eq!(slots.occupied, [false]);
                    assert!(slots.waiters.is_empty());
                });
            });
        }

        #[test]
        fn retained_pool_reusable_after_execution_panic() {
            let pool = ThreadPoolBuilder::new().num_threads(1).build().unwrap();
            let failed_pool = pool.clone();
            let panic = catch_unwind(AssertUnwindSafe(|| {
                Runtime::new().run(move || {
                    let (sender, receiver) = mpsc::channel();
                    failed_pool.spawn(move || {
                        sender.send(()).unwrap();
                        thread::park();
                    });
                    receiver.recv().unwrap();
                    failed_pool.spawn(|| {});
                    wait_for_slot_waiter(&failed_pool);
                    panic!("runtime workload panicked");
                });
            }))
            .unwrap_err();
            assert_eq!(panic.downcast_ref::<&str>(), Some(&"runtime workload panicked"));
            Runtime::new().run(move || {
                with_pool_slots(pool.id(), 1, |slots| {
                    assert_eq!(slots.occupied, [false]);
                    assert!(slots.waiters.is_empty());
                });
                assert_eq!(pool.broadcast(|context| context.index()), [0]);
            });
        }

        #[allow(
            clippy::disallowed_types,
            clippy::disallowed_methods,
            reason = "Host channels and lock coordinate two independent simulations, not logical workers within one simulation."
        )]
        fn assert_concurrent_executions(pool: ThreadPool) {
            let threads = pool.current_num_threads();
            let first_pool = pool.clone();
            let (entered, entering) = std::sync::mpsc::channel();
            let (release, releasing) = std::sync::mpsc::channel();
            let first = std::thread::spawn(move || {
                Runtime::new().run(move || {
                    let occupied = Barrier::new(threads);
                    let finished = Barrier::new(threads);
                    let releasing = std::sync::Mutex::new(releasing);
                    first_pool.broadcast(|context| {
                        occupied.wait();
                        if context.index() == 0 {
                            // Keep every slot leased while the other host runs its simulation.
                            entered.send(()).unwrap();
                            releasing
                                .lock()
                                .unwrap()
                                .recv_timeout(Duration::from_secs(10))
                                .unwrap();
                        }
                        finished.wait();
                        context.index()
                    })
                })
            });
            entering.recv_timeout(Duration::from_secs(10)).unwrap();
            let second = catch_unwind(AssertUnwindSafe(|| {
                Runtime::new().run(move || pool.broadcast(|context| context.index()))
            }));
            // Always release the first execution, even when the second execution panics.
            release.send(()).unwrap();
            let first = first.join();
            let expected = (0..threads).collect::<Vec<_>>();
            assert_eq!(second.unwrap(), expected);
            assert_eq!(first.unwrap(), expected);
        }

        fn wait_for_slot_waiter(pool: &ThreadPool) {
            // Round-robin scheduling must let the contender register without releasing the owner.
            for _ in 0..10 {
                if with_pool_slots(pool.id(), 1, |slots| !slots.waiters.is_empty()) {
                    break;
                }
                thread::yield_now();
            }
            with_pool_slots(pool.id(), 1, |slots| {
                assert_eq!(slots.occupied, [true]);
                assert_eq!(slots.waiters.len(), 1);
            });
        }
    }
}
