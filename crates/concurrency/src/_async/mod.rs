//! Tokio-shaped async primitives for the selected execution backend.
//!
//! Enable `async` and enter [`crate::Runtime::run_async`] before using these primitives.
//! Native builds re-export Tokio; `fuzz` plus `--cfg dst` selects Shuttle tasks and
//! synchronization with the same virtual clock as [`crate::sync::time`].
//!
//! This is a migration surface, not a replacement for the whole Tokio crate. Native
//! sockets, files, processes and third-party tasks are not made deterministic by
//! entering the runtime. Unfinished selected async tasks are cancelled and drained on
//! exit; resources must stay inside the execution scope.
//! Shuttle task panics fail the execution instead of becoming recoverable join errors;
//! its blocking tasks are logical tasks, not an operating-system blocking pool.

pub mod runtime;
pub mod stream;
pub mod time;
pub mod util;

#[cfg(all(feature = "fuzz", dst))]
mod broadcast;

#[cfg(all(feature = "fuzz", dst))]
mod mpsc;

pub mod task;

pub use task::{spawn, spawn_blocking};

/// Async synchronization selected for the execution backend.
///
/// Includes locks, semaphores, notifications and cancellation-safe channels.
pub mod sync {
    /// Bounded broadcast channels with independent receiver cursors.
    #[cfg(all(feature = "fuzz", dst))]
    pub mod broadcast {
        pub use super::super::broadcast::*;
    }

    /// Bounded and unbounded channels with deterministic closure notification.
    #[cfg(all(feature = "fuzz", dst))]
    pub mod mpsc {
        pub use super::super::mpsc::*;
    }

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio::sync::broadcast;

    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_tokio::sync::{
        oneshot, watch, AcquireError, Mutex, MutexGuard, Notify, OnceCell, OwnedMutexGuard,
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

/// Runs an async entrypoint in the selected execution backend.
pub use reth_concurrency_macros::main;
