//! Deterministic task scheduling and virtual time for async workloads.
//!
//! Enter [`crate::Runtime::run`] or [`crate::Runtime::run_async`] before using DST.
//! Tasks and timers share the outer runtime's deterministic scheduler and clock; unfinished tasks
//! are cancelled and drained on exit. Native builds use Tokio's runtime.
//!
//! Import executor-independent channels, async locks, notifications and utilities
//! directly from Tokio and its companion crates. Native I/O and external events still
//! need controlled inputs; entering this runtime does not make them deterministic.

#[cfg(all(feature = "fuzz", dst))]
use futures as _;

pub mod runtime;
pub mod task;
pub mod time;
pub mod util;

pub use task::{spawn, spawn_blocking};

// Tokio's default select order uses host randomness; Shuttle uses the selected scheduler.
#[cfg(all(feature = "fuzz", dst))]
pub use shuttle_tokio::select;

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio::select;

/// Runs a future to completion on the current thread.
///
/// In DST, call inside [`crate::Runtime::run`]; waiting yields to its scheduler.
#[cfg(all(feature = "fuzz", dst))]
pub use shuttle::future::block_on;

/// Runs a future to completion, blocking the current thread while it is pending.
#[cfg(not(all(feature = "fuzz", dst)))]
pub use futures::executor::block_on;
