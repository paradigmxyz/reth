//! Immutable hash sectors and compressed history runs. A flush syncs a new file, but
//! does not commit it: the caller publishes the live epoch IDs in its manifest.
//! After a crash, recover on a fresh index and replay the unsealed suffix.
//! Use deferred reclamation when old manifests can still reference retired files.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use archive_primitives::WorkerPool;
use std::{sync::LazyLock, thread};

static POOL: LazyLock<WorkerPool> = LazyLock::new(|| {
    WorkerPool::new(
        thread::available_parallelism()
            .map_or(1, usize::from)
            .saturating_sub(1)
            .min(32),
    )
});

mod disk;
mod history;
mod tx;

pub use archive_primitives::HistoryInfo;
pub use history::{AccountKey, HistoryConfig, HistoryIndex, HistoryQuery, StorageKey};
pub use tx::{TxHashIndex, TxIndexMode, TxReadPlan};

/// Deliberate simulation mutants. Never enable in production.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IndexFaults {
    pub skip_bucket_crc: bool,
    pub stale_locator_on_unwind: bool,
    pub wrong_before_first_write: bool,
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod measurements;
