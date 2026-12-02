//! Tokio-shaped async primitives for the selected execution backend.
//!
//! Enable `async` and enter [`crate::Runtime::run_async`] before using these primitives.
//! Native builds re-export Tokio; `fuzz` plus `--cfg dst` selects Shuttle tasks and
//! synchronization with the same virtual clock as [`crate::sync::time`]. Rust requires
//! the raw identifier in imports: `use reth_concurrency::r#async`.
//!
//! This is a migration surface, not a replacement for the whole Tokio crate. Native
//! sockets, files, processes and third-party tasks are not made deterministic by
//! entering the runtime. All selected tasks and resources must finish inside its scope.
//! Shuttle task panics fail the execution instead of becoming recoverable join errors;
//! its blocking tasks are logical tasks, not an operating-system blocking pool.

pub mod time;

/// Task spawning, cancellation and joining.
///
/// In DST, task panics fail the execution. Panic payload extraction and task IDs
/// on `JoinError` are not supported by the upstream wrapper.
pub mod task {
    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_tokio::task::{
        spawn, spawn_blocking, yield_now, AbortHandle, JoinError, JoinHandle,
    };

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio::task::{spawn, spawn_blocking, yield_now, AbortHandle, JoinError, JoinHandle};
}

pub use task::{spawn, spawn_blocking};

/// Async synchronization selected for the execution backend.
///
/// The initial surface includes locks, semaphores, notifications and channels.
/// Broadcast and `mpsc::Sender::closed` are deliberately not supported in DST by
/// the upstream implementation; callers must not rely on them during migration.
pub mod sync {
    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_tokio::sync::{
        mpsc, oneshot, watch, AcquireError, Mutex, MutexGuard, Notify, OnceCell, OwnedMutexGuard,
        OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, RwLockReadGuard,
        RwLockWriteGuard, Semaphore, SemaphorePermit, TryAcquireError, TryLockError,
    };

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio::sync::{
        mpsc, oneshot, watch, AcquireError, Mutex, MutexGuard, Notify, OnceCell, OwnedMutexGuard,
        OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, RwLockReadGuard,
        RwLockWriteGuard, Semaphore, SemaphorePermit, TryAcquireError, TryLockError,
    };
}

// The DST select macro draws polling order from Shuttle, not Tokio's host RNG.
#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_tokio::{join, pin, select, try_join};

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::{join, pin, select, try_join};
