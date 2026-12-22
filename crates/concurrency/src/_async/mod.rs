//! Deterministic task scheduling and virtual time for async workloads.
//!
//! Enter [`crate::Runtime::run`] or [`crate::Runtime::run_async`] before using DST.
//! Tasks and timers share the outer runtime's deterministic scheduler and clock; unfinished tasks
//! are cancelled and drained on exit. Native builds use Tokio's runtime.
//!
//! Import executor-independent channels, async locks, notifications and utilities
//! directly from Tokio and its companion crates. Native I/O and external events still
//! need controlled inputs; entering this runtime does not make them deterministic.

use std::time::Duration;
use tokio::sync::{
    mpsc::{error::SendTimeoutError, Sender},
    oneshot,
};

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

/// Sends a value through a bounded Tokio channel using the selected timeout clock.
///
/// Returns the unsent value if the channel closes or capacity is not available before
/// the timeout. Cancelling this future sends nothing and loses its place in the queue.
/// In DST, call inside [`crate::Runtime::run`] or [`crate::Runtime::run_async`].
pub async fn send_timeout<T>(
    sender: &Sender<T>,
    value: T,
    timeout: Duration,
) -> Result<(), SendTimeoutError<T>> {
    #[cfg(not(all(feature = "fuzz", dst)))]
    {
        sender.send_timeout(value, timeout).await
    }
    #[cfg(all(feature = "fuzz", dst))]
    {
        // Tokio's method embeds its native timer; retain its reservation and error semantics.
        let permit = match time::timeout(timeout, sender.reserve()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => return Err(SendTimeoutError::Closed(value)),
            Err(_) => return Err(SendTimeoutError::Timeout(value)),
        };
        permit.send(value);
        Ok(())
    }
}

/// Blocks the current thread until the channel's value arrives, or fails once its sender drops.
///
/// Use this instead of [`oneshot::Receiver::blocking_recv`], which parks the only OS thread in
/// DST, so the sender never runs. Natively it is that method and panics in async contexts.
pub fn blocking_recv<T>(receiver: oneshot::Receiver<T>) -> Result<T, oneshot::error::RecvError> {
    #[cfg(not(all(feature = "fuzz", dst)))]
    {
        receiver.blocking_recv()
    }
    #[cfg(all(feature = "fuzz", dst))]
    {
        block_on(receiver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{thread, Runtime};

    #[test]
    fn blocking_recv_lets_the_sender_run() {
        Runtime::new().run(|| {
            let (tx, rx) = oneshot::channel();
            let sender = thread::spawn(move || tx.send(42).unwrap());
            assert_eq!(blocking_recv(rx), Ok(42));
            sender.join().unwrap();

            let (tx, rx) = oneshot::channel::<()>();
            let sender = thread::spawn(move || drop(tx));
            assert!(blocking_recv(rx).is_err());
            sender.join().unwrap();
        });
    }
}
