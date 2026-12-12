//! Blocking broadcasts on dedicated worker threads.

use super::WorkerPool;
use reth_concurrency::sync::{channel, parking_lot::Mutex, pool::discard_panic, thread};
use std::{
    any::Any,
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    sync::Arc,
};

impl WorkerPool {
    /// Runs `run` once on each of the first `count` threads, passing its zero-based index.
    ///
    /// Unlike [`Self::broadcast`], this uses dedicated threads rather than Rayon. The first
    /// blocking broadcast starts the configured number of threads. Only selected workers
    /// wake on subsequent calls, and they cannot steal work from each other.
    ///
    /// Blocking broadcasts are serialized. Do not call this recursively on the same pool.
    /// The caller waits for all invocations before returning or resuming the first panic.
    ///
    /// # Panics
    ///
    /// Panics if `count` exceeds the pool's capacity, a thread fails to start or a worker panics.
    pub fn broadcast_blocking(&self, count: usize, run: impl Fn(usize) + Send + Sync + 'static) {
        assert!(count <= self.num_threads);
        let span = tracing::Span::current();
        let run = Arc::new(move |id| {
            let _entered = span.enter();
            run(id);
        });
        // A broadcast owns its completion channel. Only panics send a message; normally
        // dropping the last sender wakes the caller once, after every worker has returned.
        let (panics, finished) = channel::bounded(1);
        let workers = self
            .blocking
            .get_or_init(|| Mutex::new(Workers::new(self.num_threads, self.thread_name_prefix)))
            .lock();
        for tx in &workers.jobs[..count] {
            let job = Job { run: run.clone(), panics: panics.clone() };
            assert!(tx.send(job).is_ok(), "blocking worker exited before broadcast");
        }
        drop(panics);
        if let Ok(panic) = finished.recv() {
            // Drain the group before unwinding so that the next broadcast can reuse every worker.
            for secondary in finished {
                discard_panic(secondary);
            }
            resume_unwind(panic);
        }
    }
}

struct Job {
    run: Arc<dyn Fn(usize) + Send + Sync>,
    panics: channel::Sender<Box<dyn Any + Send>>,
}

#[derive(Debug)]
pub(super) struct Workers {
    jobs: Vec<channel::Sender<Job>>,
    handles: Vec<thread::JoinHandle<()>>,
}

impl Workers {
    fn new(count: usize, prefix: &str) -> Self {
        // Construct the owner first so a spawn failure also joins the threads already started.
        let mut workers =
            Self { jobs: Vec::with_capacity(count), handles: Vec::with_capacity(count) };
        for id in 0..count {
            let (tx, rx) = channel::bounded::<Job>(1);
            let handle = thread::Builder::new()
                .name(format!("{prefix}-b{id:02}"))
                .spawn(move || {
                    while let Ok(Job { run, panics }) = rx.recv() {
                        if let Err(panic) = catch_unwind(AssertUnwindSafe(move || run(id))) &&
                            let Err(err) = panics.send(panic)
                        {
                            // The caller is already unwinding.
                            discard_panic(err.0);
                        }
                    }
                })
                .unwrap_or_else(|err| panic!("failed to spawn {prefix} worker: {err}"));
            workers.jobs.push(tx);
            workers.handles.push(handle);
        }
        workers
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.jobs.clear();
        for handle in self.handles.drain(..) {
            if let Err(err) = handle.join() {
                tracing::error!(?err, "Blocking worker thread panicked");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Runtime;
    use reth_concurrency::sync::{rayon, time::Duration};
    use std::panic::panic_any;

    #[reth_concurrency::test]
    fn selected_workers_are_distinct_and_reused() {
        let pool = WorkerPool::new(4, "test");
        assert!(!pool.is_initialized());
        let run = |count| {
            let (tx, rx) = channel::bounded(4);
            pool.broadcast_blocking(count, move |id| {
                assert_eq!(rayon::current_thread_index(), None);
                tx.send((id, thread::current().id())).unwrap();
            });
            let mut calls = rx.into_iter().collect::<Vec<_>>();
            calls.sort_unstable_by_key(|(id, _)| *id);
            assert_eq!(calls.len(), count);
            for (i, (id, thread)) in calls.iter().enumerate() {
                assert_eq!(*id, i);
                assert!(calls[..i].iter().all(|(_, other)| other != thread));
            }
            calls
        };
        let all = run(4);
        assert!(!pool.is_initialized(), "blocking work must not start the Rayon pool");
        assert!(run(0).is_empty());
        assert_eq!(run(1), all[..1]);
        assert_eq!(run(2), all[..2]);
        assert_eq!(run(4), all);
    }

    #[reth_concurrency::test]
    fn broadcast_drains_panics_and_reuses_threads() {
        let pool = WorkerPool::new(3, "test");
        let (tx, rx) = channel::bounded(1);
        let panic = catch_unwind(AssertUnwindSafe(|| {
            pool.broadcast_blocking(3, move |id| {
                if id < 2 {
                    panic_any(tx.clone());
                }
                tx.send(id).unwrap();
            });
        }))
        .unwrap_err();
        assert!(panic.is::<channel::Sender<usize>>());
        drop(panic);
        assert_eq!(rx.try_recv(), Ok(2));
        // Neither panic payload may keep the channel open after the caller drops the first.
        assert_eq!(rx.try_recv(), Err(channel::TryRecvError::Disconnected));
        let (tx, rx) = channel::bounded(3);
        pool.broadcast_blocking(3, move |id| tx.send(id).unwrap());
        assert_eq!(rx.len(), 3);
    }

    /// The first block needs both pools before it can release either for the next block.
    #[reth_concurrency::test]
    fn concurrent_submissions_keep_both_pools_in_order() {
        let runtime = Runtime::test();
        let (started_tx, started_rx) = channel::bounded(4);
        thread::scope(|scope| {
            for block in 0..2 {
                let runtime = runtime.clone();
                let started = started_tx.clone();
                scope.spawn(move || {
                    let serve = move |pool: &WorkerPool| {
                        pool.broadcast_blocking(block + 1, move |id| {
                            if id != 0 {
                                return;
                            }
                            let (release, wait) = channel::bounded(1);
                            started.send((block, release)).unwrap();
                            wait.recv_timeout(Duration::from_secs(30)).unwrap();
                        });
                    };
                    runtime.spawn_proof_workers(serve.clone(), serve);
                });
            }
        });

        drop(started_tx);
        let next = || started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let release_block = || {
            let (first, release_first) = next();
            let (second, release_second) = next();
            assert_eq!(first, second);
            release_first.send(()).unwrap();
            release_second.send(()).unwrap();
            first
        };
        assert_ne!(release_block(), release_block());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(30)).unwrap_err(),
            channel::RecvTimeoutError::Disconnected
        );
    }
}
