//! Blocking execution primitives selected at compile time.
//!
//! The default backend uses native threads, Crossbeam channels, and Rayon. With
//! both `fuzz` and `--cfg dst`, run callers inside `Runtime::run`: stackful Shuttle tasks execute
//! on one OS thread in round-robin order by default. Only primitives from this crate may
//! block simulated tasks; native blocking or OS I/O is outside the simulation.

#[cfg(not(feature = "std"))]
pub use once_cell::sync::{Lazy as LazyLock, OnceCell as OnceLock};

#[cfg(all(feature = "std", not(all(feature = "fuzz", dst))))]
pub use std::{sync::*, thread_local};

#[cfg(all(feature = "fuzz", dst))]
pub use shuttle::thread_local;
#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_sync::sync::{
    atomic, Arc, Barrier, BarrierWaitResult, LockResult, Once, OnceState, PoisonError, RwLock,
    RwLockReadGuard, RwLockWriteGuard, TryLockError, TryLockResult, Weak,
};

#[cfg(feature = "std")]
pub mod channel;
#[cfg(feature = "std")]
pub mod dashmap;
#[cfg(feature = "std")]
pub mod iter;
#[cfg(feature = "std")]
pub mod pool;
#[cfg(feature = "std")]
pub mod runtime;

#[cfg(feature = "std")]
pub mod thread;
#[cfg(feature = "std")]
pub mod time;

#[cfg(all(feature = "fuzz", dst))]
pub(crate) mod deterministic;

#[cfg(all(feature = "fuzz", dst))]
mod condvar;
#[cfg(all(feature = "fuzz", dst))]
pub use condvar::{Condvar, WaitTimeoutResult};

#[cfg(all(feature = "fuzz", dst))]
mod mutex;
#[cfg(all(feature = "fuzz", dst))]
pub use mutex::{Mutex, MutexGuard};

#[cfg(all(feature = "fuzz", dst))]
pub use channel::mpsc;

#[cfg(all(feature = "fuzz", dst))]
mod once;
#[cfg(all(feature = "fuzz", dst))]
pub use once::{LazyLock, OnceLock};

#[cfg(feature = "std")]
pub use pool::{ThreadPool, ThreadPoolBuilder};

#[cfg(feature = "std")]
pub use runtime::Runtime;

/// Rayon-compatible compute operations selected with the executor backend.
#[cfg(feature = "std")]
pub mod rayon {
    pub use crate::sync::pool::*;
    /// Parallel iterator extension traits for the selected compute backend.
    pub mod prelude {
        #[cfg(all(feature = "fuzz", dst))]
        pub use crate::sync::iter::*;
        #[cfg(not(all(feature = "fuzz", dst)))]
        pub use ::rayon::prelude::*;
    }
    /// Slice sorting operations for the selected compute backend.
    pub mod slice {
        #[cfg(all(feature = "fuzz", dst))]
        pub use crate::sync::iter::ParallelSliceMut;
        #[cfg(not(all(feature = "fuzz", dst)))]
        pub use ::rayon::slice::*;
    }
    /// Parallel iterator types for the selected compute backend.
    pub mod iter {
        pub use crate::sync::iter::*;
    }
}

/// Native non-poisoning locks, or their Shuttle equivalents under `fuzz` plus `--cfg dst`.
///
/// Shuttle's `RwLock` currently queues readers behind pending writers even when an
/// upgradable reader prevents that writer from acquiring the lock. Native `parking_lot`
/// admits readers in that situation, so simulations of this pattern are unsupported.
#[cfg(feature = "std")]
pub mod parking_lot {
    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use ::parking_lot::*;
    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_parking_lot::*;

    #[cfg(all(feature = "fuzz", dst))]
    pub use super::Once;
}

/// Whether these primitives require an active simulated runtime.
///
/// Crates with backend-specific integration must select the same `fuzz` feature and `dst` cfg.
pub const IS_SIMULATED: bool = cfg!(all(feature = "fuzz", dst));

#[cfg(all(test, feature = "std"))]
mod tests {
    use super::*;
    use crate::sync::{thread, time, Runtime};
    use std::{
        any::Any,
        panic::{catch_unwind, AssertUnwindSafe},
    };

    #[cfg(all(feature = "fuzz", dst))]
    #[test]
    fn seeded_runtime_replays_thread_interleavings() {
        let run = |seed| {
            Runtime::with_seed(seed).run(|| {
                let order = Mutex::new(Vec::new());
                thread::scope(|scope| {
                    for id in 0..4 {
                        let order = &order;
                        scope.spawn(move || {
                            for _ in 0..8 {
                                order.lock().unwrap().push(id);
                                thread::yield_now();
                            }
                        });
                    }
                });
                order.into_inner().unwrap()
            })
        };

        let first = run(0);
        assert_eq!(first, run(0));
        assert_ne!(first, run(1));
    }

    #[cfg(all(feature = "fuzz", dst))]
    #[test]
    fn priority_seeds_preempt_a_late_race_window() {
        // Whether another thread runs to completion between the last two of 100 steps.
        let preempted = |seed| {
            Runtime::with_priority_seed(seed).run(|| {
                let steps = Arc::new(Mutex::new(0));
                let other = thread::spawn({
                    let steps = steps.clone();
                    move || (0..5).for_each(|_| *steps.lock().unwrap() += 1)
                });
                for _ in 0..99 {
                    drop(steps.lock().unwrap());
                }
                let before = *steps.lock().unwrap();
                let after = *steps.lock().unwrap();
                other.join().unwrap();
                (before, after) == (0, 5)
            })
        };
        let found = (0..2_000).filter(|seed| preempted(*seed)).collect::<Vec<_>>();
        assert!(!found.is_empty());
        assert!(found.into_iter().all(preempted));
    }

    #[test]
    fn lazy_lock_initializes_once_for_racing_threads() {
        Runtime::new().run(|| {
            let calls = atomic::AtomicUsize::new(0);
            let lazy = LazyLock::new(|| {
                calls.fetch_add(1, atomic::Ordering::SeqCst);
                // A simulated initializer must be able to block while contenders wait.
                time::sleep(time::Duration::from_millis(1));
                42
            });
            thread::scope(|scope| {
                let handles = (0..4)
                    .map(|_| scope.spawn(|| assert_eq!(*LazyLock::force(&lazy), 42)))
                    .collect::<Vec<_>>();
                for handle in handles {
                    handle.join().unwrap();
                }
            });
            assert_eq!(*lazy, 42);
            assert_eq!(calls.load(atomic::Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn lazy_lock_poison_wakes_contenders_without_retrying_initializer() {
        Runtime::new().run(|| {
            let calls = atomic::AtomicUsize::new(0);
            let lazy = LazyLock::new(|| -> usize {
                calls.fetch_add(1, atomic::Ordering::SeqCst);
                time::sleep(time::Duration::from_millis(1));
                panic!("lazy initializer failed");
            });
            let mut messages = thread::scope(|scope| {
                let handles = (0..2)
                    .map(|_| {
                        scope.spawn(|| {
                            panic_message(
                                catch_unwind(AssertUnwindSafe(|| LazyLock::force(&lazy)))
                                    .unwrap_err(),
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                handles.into_iter().map(|handle| handle.join().unwrap()).collect::<Vec<_>>()
            });
            messages.sort();
            assert_eq!(
                messages,
                ["LazyLock instance has previously been poisoned", "lazy initializer failed"]
            );
            assert_eq!(calls.load(atomic::Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn static_lazy_lock_retains_value_across_executions() {
        static VALUE: LazyLock<Arc<usize>> = LazyLock::new(|| {
            thread::yield_now();
            Arc::new(42)
        });
        let values = (0..2)
            .map(|_| {
                Runtime::new().run(|| {
                    thread::scope(|scope| {
                        let first = scope.spawn(|| LazyLock::force(&VALUE));
                        let second = scope.spawn(|| LazyLock::force(&VALUE));
                        let first = first.join().unwrap();
                        let second = second.join().unwrap();
                        assert!(std::ptr::eq(first, second));
                        assert_eq!(**second, 42);
                        first.clone()
                    })
                })
            })
            .collect::<Vec<_>>();
        // Keeping the first allocation alive also detects a newly initialized replacement.
        assert!(Arc::ptr_eq(&values[0], &values[1]));
    }

    #[test]
    fn static_lazy_lock_retains_poison_across_executions() {
        static VALUE: LazyLock<usize> = LazyLock::new(|| panic!("static initializer failed"));
        for expected in
            ["static initializer failed", "LazyLock instance has previously been poisoned"]
        {
            Runtime::new().run(move || {
                assert_eq!(
                    panic_message(
                        catch_unwind(AssertUnwindSafe(|| LazyLock::force(&VALUE))).unwrap_err()
                    ),
                    expected
                );
            });
        }
    }

    #[test]
    fn lazy_lock_default_and_value_drop() {
        Runtime::new().run(|| {
            let default: LazyLock<usize> = LazyLock::default();
            assert_eq!(*default, 0);
            let dropped = Arc::new(atomic::AtomicUsize::new(0));
            let lazy = LazyLock::new({
                let dropped = dropped.clone();
                move || DropCounter(dropped)
            });
            LazyLock::force(&lazy);
            assert_eq!(dropped.load(atomic::Ordering::SeqCst), 0);
            drop(lazy);
            assert_eq!(dropped.load(atomic::Ordering::SeqCst), 1);
        });
    }

    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn native_lazy_lock_is_the_standard_type() {
        let standard = std::sync::LazyLock::new(|| 42);
        let selected: LazyLock<usize, _> = standard;
        let round_trip: std::sync::LazyLock<usize, _> = selected;
        assert_eq!(*std::sync::LazyLock::force(&round_trip), 42);
    }

    #[cfg(all(feature = "fuzz", dst))]
    #[test]
    fn crash_after_steps_counts_dispatches() {
        const OFFSET: &str = "RETH_TEST_CRASH_OFFSET";
        if let Ok(offset) = std::env::var(OFFSET) {
            Runtime::new().run(move || {
                // Let the clock driver park so only this task can be dispatched.
                time::sleep(time::Duration::from_millis(1));
                std::thread_local! {
                    static PROGRESS: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
                }
                Runtime::crash_after_steps(offset.parse().unwrap(), || {
                    std::process::exit(PROGRESS.get())
                });
                for step in 1..=5 {
                    PROGRESS.set(step);
                    thread::yield_now();
                }
                panic!("crash callback did not run");
            });
            return;
        }

        for steps in [0, 3] {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "sync::tests::crash_after_steps_counts_dispatches"])
                .env(OFFSET, steps.to_string())
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(steps + 1));
        }
    }

    #[cfg(all(feature = "fuzz", dst))]
    #[test]
    #[should_panic(expected = "a crash is already scheduled")]
    fn cannot_arm_two_crashes() {
        Runtime::new().run(|| {
            Runtime::crash_after_steps(1, || unreachable!());
            Runtime::crash_after_steps(2, || unreachable!());
        });
    }

    struct DropCounter(Arc<atomic::AtomicUsize>);

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, atomic::Ordering::SeqCst);
        }
    }

    fn panic_message(panic: Box<dyn Any + Send>) -> String {
        if let Some(message) = panic.downcast_ref::<&str>() {
            (*message).to_owned()
        } else {
            *panic.downcast::<String>().unwrap()
        }
    }
}
