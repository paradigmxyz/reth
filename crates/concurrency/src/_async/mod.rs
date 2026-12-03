//! Deterministic task scheduling and virtual time for async workloads.
//!
//! Enter [`crate::Runtime::run_async`] before using the DST backend. Tasks and timers
//! share the outer runtime's deterministic scheduler and clock; unfinished tasks are
//! cancelled and drained on exit. Native builds use Tokio's runtime.
//!
//! Import executor-independent channels, async locks, notifications and utilities
//! directly from Tokio and its companion crates. Native I/O and external events still
//! need controlled inputs; entering this runtime does not make them deterministic.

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
