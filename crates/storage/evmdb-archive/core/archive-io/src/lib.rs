//! Submission boundary for the archive. A batch contains independent requests;
//! use a separate submission for reads after writes and for durability barriers.
//! File names are single UTF-8 components relative to an engine's directory.
//! A successful fdatasync also publishes the file name. Unlink is durable on
//! success, but already open descriptors keep referring to their original file.
#![deny(unsafe_op_in_unsafe_fn)]

pub mod engine;
pub mod pool;
#[cfg(unix)]
pub mod pread;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod read_pool;
pub mod sim;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub mod uring;

pub use engine::{Completion, FileSlot, IoEngine, IoOp, IoOpKind, IoStats, MAX_FILES, SubmitBatch};
pub use pool::AlignedPagePool;
#[cfg(unix)]
pub use pread::PreadIo;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use read_pool::{ReadReq, UringReadPool};
pub use sim::{FaultConfig, SimIo};
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use uring::{UringConfig, UringIo};
