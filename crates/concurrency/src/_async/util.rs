//! Tokio-util-shaped helpers for the selected execution backend.

#[cfg(all(feature = "fuzz", dst))]
mod mpsc;

/// Cancellation, poll-based channel sending and reusable future storage.
pub mod sync {
    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_tokio_util::sync::*;
    // This is only pinned future storage; it has no runtime or scheduler state.
    #[cfg(all(feature = "fuzz", dst))]
    pub use tokio_util::sync::ReusableBoxFuture;

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio_util::sync::*;

    #[cfg(all(feature = "fuzz", dst))]
    pub use super::mpsc::{PollSendError, PollSender};
}

/// Task tracking for the selected execution backend.
///
/// The DST tracker uses Shuttle tasks; local-task spawning is not supported by
/// the pinned upstream wrapper.
pub mod task {
    #[cfg(all(feature = "fuzz", dst))]
    pub use shuttle_tokio_util::task::*;

    #[cfg(not(all(feature = "fuzz", dst)))]
    pub use tokio_util::task::*;
}
