//! Tokio-shaped async primitives for the selected execution backend.
//!
//! Enable `async` and enter [`crate::Runtime::run_async`] before using these primitives.
//! Native builds re-export Tokio; `fuzz` plus `--cfg dst` selects Shuttle tasks and
//! synchronization with the same virtual clock as [`crate::sync::time`].
//!
//! This is a migration surface, not a replacement for the whole Tokio crate. Native
//! sockets, files, processes and third-party tasks are not made deterministic by
//! entering the runtime. All selected tasks and resources must finish inside its scope.
//! Shuttle task panics fail the execution instead of becoming recoverable join errors;
//! its blocking tasks are logical tasks, not an operating-system blocking pool.

pub mod time;
pub mod util;

#[cfg(all(feature = "fuzz", dst))]
mod broadcast;

pub mod task;

pub use task::{spawn, spawn_blocking};

/// Async synchronization selected for the execution backend.
///
/// The initial surface includes locks, semaphores, notifications and channels.
/// `mpsc::Sender::closed` remains unsupported in DST by the upstream implementation.
pub mod sync {
    /// Bounded broadcast channels with independent receiver cursors.
    #[cfg(all(feature = "fuzz", dst))]
    pub mod broadcast {
        pub use super::super::broadcast::*;
    }

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio::sync::broadcast;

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
