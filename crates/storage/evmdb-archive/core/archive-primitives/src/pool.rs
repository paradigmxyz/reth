//! Synchronous scoped dispatch. A mutex publishes each job and a completion
//! barrier keeps its borrowed data alive, including during panic propagation.
use std::any::Any;
use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

type Panic = Box<dyn Any + Send>;

thread_local! {
    static IN_DISPATCH: Cell<bool> = const { Cell::new(false) };
}

// Never unwind through a worker or past the caller's completion barrier.
fn invoke(f: impl FnOnce()) -> Result<(), Panic> {
    struct Restore<'a>(&'a Cell<bool>, bool);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }

    catch_unwind(AssertUnwindSafe(|| {
        IN_DISPATCH.with(|flag| {
            let _restore = Restore(flag, flag.replace(true));
            f();
        });
    }))
}

#[derive(Debug, Clone, Copy)]
struct Job {
    data: *const (),
    run: unsafe fn(*const (), usize, usize),
    active: usize,
}

// SAFETY: the erased closure is Sync, is accessed only via shared references,
// and is kept alive by execute_n until all participating workers finish.
unsafe impl Send for Job {}

#[derive(Debug, Default)]
struct State {
    job: Option<Job>,
    generation: u64,
    remaining: usize,
    panics: Vec<Panic>,
    shutdown: bool,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    finished: Condvar,
}

impl Shared {
    fn worker(&self, id: usize) {
        let mut seen = 0;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            while !state.shutdown && seen == state.generation {
                state = self
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.shutdown {
                return;
            }
            seen = state.generation;
            let Some(job) = state.job else { continue };
            if id >= job.active {
                continue;
            }
            drop(state);
            let result = invoke(|| {
                // SAFETY: the state mutex pairs run with its data. The caller
                // cannot clear the job until we decrement remaining below.
                unsafe { (job.run)(job.data, id, job.active) };
            });
            state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Err(payload) = result {
                state.panics.push(payload);
            }
            state.remaining -= 1;
            if state.remaining == 0 {
                self.finished.notify_all();
            }
        }
    }
}

/// Fixed-size persistent pool. The dispatching thread participates as worker 0.
#[derive(Debug)]
pub struct WorkerPool {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    pub fn new(num_threads: usize) -> Self {
        let mut pool = Self {
            shared: Arc::default(),
            handles: Vec::new(),
        };
        for id in 1..num_threads.clamp(1, u16::MAX as usize) {
            let shared = pool.shared.clone();
            pool.handles.push(thread::spawn(move || shared.worker(id)));
        }
        pool
    }

    pub fn num_threads(&self) -> usize {
        self.handles.len() + 1
    }

    /// Run a borrowing closure once per worker and wait for completion.
    pub fn scope(&self, f: impl Fn(usize, usize) + Sync) {
        self.execute(f);
    }

    pub fn execute(&self, f: impl Fn(usize, usize) + Sync) {
        self.execute_n(self.num_threads(), f);
    }

    /// Nested calls on this pool run serially rather than waiting on themselves.
    pub fn execute_n<F: Fn(usize, usize) + Sync>(&self, requested: usize, f: F) {
        let active = requested.clamp(1, self.num_threads());
        if active == 1 {
            f(0, 1);
            return;
        }
        unsafe fn run<F: Fn(usize, usize) + Sync>(data: *const (), id: usize, n: usize) {
            // SAFETY: execute_n supplies &F and waits for completion before returning.
            unsafe { (&*data.cast::<F>())(id, n) }
        }
        let shared = &self.shared;
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        while state.job.is_some() {
            if IN_DISPATCH.get() {
                // A nested dispatch cannot wait on its own completion barrier.
                drop(state);
                f(0, 1);
                return;
            }
            state = shared
                .finished
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.generation = state.generation.wrapping_add(1);
        state.remaining = active - 1;
        state.job = Some(Job {
            data: (&raw const f).cast(),
            run: run::<F>,
            active,
        });
        shared.ready.notify_all();
        drop(state);

        let caller = invoke(|| f(0, active));
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        while state.remaining != 0 {
            state = shared
                .finished
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.job = None;
        let mut panics = std::mem::take(&mut state.panics);
        shared.finished.notify_all();
        drop(state);
        if let Some(payload) = caller.err().or_else(|| panics.pop()) {
            // Destructors on other workers' panic payloads are user code too.
            // Run them only after all borrows and locks have been released.
            for other in panics {
                if let Err(nested) = catch_unwind(AssertUnwindSafe(|| drop(other))) {
                    std::mem::forget(nested);
                }
            }
            resume_unwind(payload);
        }
    }

    /// Evaluate each index in 0..len exactly once, with contiguous worker slices.
    pub fn parallel_for(&self, len: usize, f: impl Fn(usize) + Sync) {
        self.execute_n(len, |id, n| {
            let base = len / n;
            let start = id * base + id.min(len % n);
            for i in start..start + base + usize::from(id < len % n) {
                f(i);
            }
        });
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown = true;
        self.shared.ready.notify_all();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[test]
    fn concurrent_callers_keep_their_worker_counts() {
        let pool = WorkerPool::new(4);
        thread::scope(|scope| {
            for n in [2, 3, 4] {
                let shared = &pool;
                scope.spawn(move || {
                    for _ in 0..100 {
                        let sum = AtomicUsize::new(0);
                        shared.execute_n(n, |id, count| {
                            assert_eq!(count, n);
                            sum.fetch_add(id + 1, Relaxed);
                        });
                        assert_eq!(sum.load(Relaxed), n * (n + 1) / 2);
                    }
                });
            }
        });
    }

    #[test]
    fn scoped_reuse_subsets_and_panics() {
        let pool = WorkerPool::new(4);
        for n in (1..=4).cycle().take(100) {
            let seen = AtomicUsize::new(0);
            pool.execute_n(n, |id, count| {
                assert_eq!(count, n);
                seen.fetch_or(1 << id, Relaxed);
            });
            assert_eq!(seen.load(Relaxed), (1 << n) - 1);
        }
        for bad in 0..4 {
            let result = catch_unwind(AssertUnwindSafe(|| pool.scope(|id, _| assert_ne!(bad, id))));
            assert!(result.is_err());
        }
        let hits = [const { AtomicUsize::new(0) }; 31];
        pool.parallel_for(hits.len(), |i| {
            pool.parallel_for(3, |_| {
                hits[i].fetch_add(1, Relaxed);
            })
        });
        assert!(hits.iter().all(|v| v.load(Relaxed) == 3));
        WorkerPool::new(0).execute(|i, n| assert_eq!((i, n), (0, 1)));
    }
}
