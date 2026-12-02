//! Stream adapters for the selected execution backend.
//!
//! Channel adapters use selected synchronization and intervals use the selected
//! clock. Native builds retain Tokio's I/O wrappers as direct aliases, not modeled
//! I/O: exposing them does not make external events deterministic.
//!
//! DST deliberately omits `StreamExt`: the upstream timer combinators do not use
//! the selected clock. Pure combinators can still be imported from `tokio_stream`
//! or `futures_util`; waits must use the selected time module.

#[cfg(not(all(feature = "fuzz", dst)))]
pub use tokio_stream::*;

#[cfg(all(feature = "fuzz", dst))]
pub use tokio_stream::{iter, Stream};

#[cfg(all(feature = "fuzz", dst))]
mod broadcast;
#[cfg(all(feature = "fuzz", dst))]
mod interval;
#[cfg(all(feature = "fuzz", dst))]
mod mpsc;

/// Wrappers around selected channels and timers.
#[cfg(all(feature = "fuzz", dst))]
pub mod wrappers {
    pub use shuttle_tokio_stream::wrappers::WatchStream;

    pub use super::{
        broadcast::BroadcastStream,
        interval::IntervalStream,
        mpsc::{ReceiverStream, UnboundedReceiverStream},
    };

    /// Data-only stream error types, shared with native builds.
    pub mod errors {
        pub use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
    }
}
