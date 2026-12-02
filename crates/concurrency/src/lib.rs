//! Concurrency primitives selected for native execution or opt-in fuzz simulation.
//!
//! The `fuzz` feature alone keeps native primitives. Add `--cfg dst` to `RUSTFLAGS`
//! with `fuzz` enabled to select simulation; callers must enter `sync::Runtime::run`.

#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

#[cfg(all(feature = "fuzz", dst))]
use parking_lot as _;
#[cfg(all(feature = "fuzz", dst))]
use rayon as _;
#[cfg(all(feature = "fast-time", feature = "fuzz", dst))]
use reth_primitives_traits as _;

#[cfg(feature = "std")]
use once_cell as _;

#[cfg(all(feature = "fuzz", not(dst)))]
use {either as _, shuttle as _, shuttle_parking_lot as _, shuttle_sync as _};

pub mod sync;

/// Marks a test that runs in the selected runtime. Async tests require the `async-test`
/// feature.
#[cfg(feature = "std")]
pub use reth_concurrency_macros::test;

/// Runs an async entrypoint in the selected runtime. Requires `async`.
#[cfg(feature = "async")]
pub use reth_concurrency_macros::main;

/// Async primitives selected for Tokio or deterministic execution.
#[cfg(feature = "async")]
pub mod _async;

#[cfg(feature = "std")]
pub use sync::Runtime;

#[cfg(all(feature = "async", not(all(feature = "fuzz", dst))))]
use {futures_util as _, shuttle_tokio as _, shuttle_tokio_stream as _, shuttle_tokio_util as _};
