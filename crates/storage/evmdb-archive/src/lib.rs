//! `reth-evmdb-archive`: hybrid static-file and history-index storage backend for `reth`
//! (`--storage.v3-history`).
//!
//! Wraps `archive-engine::HybridArchiveEngine` behind typed Reth primitives and implements
//! [`reth_storage_api::FastArchiveBackend`]:
//! - All 6 static file segments (`Headers`, `Transactions`, `Receipts`, `TransactionSenders`,
//!   `AccountChangeSets`, `StorageChangeSets`) plus block access lists (BALs).
//! - `TransactionHashNumbers`, `AccountsHistory`, and `StoragesHistory` indices.
//! - Linux `io_uring` with `O_DIRECT` (falling back automatically to buffered `io_uring` or
//!   `pread`) and a multi-core `UringReadPool` for batched QD=128 transaction hash lookups.
//! - `evmdb` `S >= C` checkpoint persistence and replay range tracking.
//! - v2 (`static_files/` + `rocksdb/`) to v3-history (`evmdb-archive/`) migration.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]

pub mod io;
pub mod migrate;
pub mod provider;

pub use archive_engine::{EngineConfig, EngineStats, PrunePlan};
pub use archive_index::{HistoryConfig, TxIndexMode};
pub use archive_manifest::Manifest;
pub use archive_static::StaticConfig;
pub use io::ArchiveIoMode;
pub use migrate::{
    migrate_v2_to_v3_history, migrate_v2_to_v3_history_with_config, ArchiveMigrationReport,
};
pub use provider::{ArchiveBlockInput, ArchiveTxInput, EvmdbArchiveProvider};

use reth_storage_errors::provider::ProviderError;
use thiserror::Error;

/// Filename of the dual-slot CRC32C manifest superblock created inside the `evmdb-archive`
/// directory.
pub const ARCHIVE_MANIFEST_FILENAME: &str = archive_manifest::MANIFEST_FILE;

/// Default I/O submission queue depth for the archive engine.
pub const DEFAULT_QUEUE_DEPTH: usize = 128;

/// Default per-slot aligned I/O buffer size (64 KiB).
pub const DEFAULT_IO_BUF_SIZE: usize = 64 * 1024;

/// Configuration for opening an [`EvmdbArchiveProvider`].
#[derive(Debug, Clone, Copy)]
pub struct ArchiveConfig {
    /// Core `HybridArchiveEngine` geometry and epoch parameters.
    pub engine: EngineConfig,
    /// Prefer `O_DIRECT` I/O when supported by the target filesystem.
    ///
    /// Automatically probes a 512-byte direct transfer and falls back to buffered I/O if the
    /// filesystem rejects 512-byte direct I/O.
    pub o_direct: bool,
    /// Prefer Linux `io_uring` when available, falling back to `pread` otherwise.
    pub prefer_io_uring: bool,
    /// Submission queue depth and aligned buffer count for the primary engine I/O handle.
    pub queue_depth: usize,
    /// Size of each aligned I/O buffer in bytes (must be a multiple of 512).
    pub io_buf_size: usize,
    /// Optional number of persistent `io_uring` worker rings for parallel batched transaction hash
    /// lookups (`0` disables eager pool creation until requested via
    /// [`EvmdbArchiveProvider::prepare_parallel_tx_reader`]).
    pub read_pool_rings: usize,
}

impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            engine: EngineConfig::default(),
            o_direct: true,
            prefer_io_uring: true,
            queue_depth: DEFAULT_QUEUE_DEPTH,
            io_buf_size: DEFAULT_IO_BUF_SIZE,
            read_pool_rings: 0,
        }
    }
}

impl ArchiveConfig {
    /// Returns a compact, buffered-I/O configuration suited for unit and differential tests.
    pub fn for_testing() -> Self {
        Self {
            engine: EngineConfig::small_epochs(),
            o_direct: false,
            prefer_io_uring: false,
            queue_depth: 64,
            io_buf_size: 16 * 1024,
            read_pool_rings: 0,
        }
    }

    /// Enables or disables `O_DIRECT`.
    pub const fn with_o_direct(mut self, o_direct: bool) -> Self {
        self.o_direct = o_direct;
        self
    }

    /// Enables or disables preferring Linux `io_uring`.
    pub const fn with_prefer_io_uring(mut self, prefer_io_uring: bool) -> Self {
        self.prefer_io_uring = prefer_io_uring;
        self
    }

    /// Sets the I/O submission queue depth.
    pub const fn with_queue_depth(mut self, queue_depth: usize) -> Self {
        self.queue_depth = queue_depth;
        self
    }

    /// Sets the aligned per-slot I/O buffer size in bytes.
    pub const fn with_io_buf_size(mut self, io_buf_size: usize) -> Self {
        self.io_buf_size = io_buf_size;
        self
    }

    /// Configures the number of persistent `io_uring` rings for parallel batched tx-hash reads.
    pub const fn with_read_pool_rings(mut self, rings: usize) -> Self {
        self.read_pool_rings = rings;
        self
    }

    /// Sets the transaction hash index epoch capacity.
    pub const fn with_tx_epoch_capacity(mut self, capacity: usize) -> Self {
        self.engine.tx_epoch_capacity = capacity;
        self
    }

    /// Sets the number of blocks per static file epoch.
    pub const fn with_blocks_per_epoch(mut self, blocks_per_epoch: u64) -> Self {
        self.engine.static_cfg.blocks_per_epoch = blocks_per_epoch;
        self
    }

    /// Enables or disables sealing all index epochs on every block batch commit.
    pub const fn with_auto_flush_indices(mut self, auto_flush: bool) -> Self {
        self.engine.auto_flush_indices_on_commit = auto_flush;
        self
    }

    /// Configures small epoch sizes for multi-epoch rotation in tests.
    pub fn with_small_epochs(mut self) -> Self {
        self.engine = EngineConfig::small_epochs();
        self
    }
}

/// Errors returned by `reth-evmdb-archive` operations.
#[derive(Debug, Error)]
pub enum ArchiveError {
    /// Error from the underlying `archive-engine` / `archive-io` layer.
    #[error("evmdb-archive engine error: {0}")]
    Engine(#[from] archive_primitives::Error),
    /// Filesystem I/O error.
    #[error("evmdb-archive I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Error from Reth's provider or database layer.
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    /// Invalid configuration or migration invariant violation.
    #[error("evmdb-archive error: {0}")]
    Message(String),
}

impl From<ArchiveError> for ProviderError {
    fn from(err: ArchiveError) -> Self {
        match err {
            ArchiveError::Provider(p) => p,
            other => Self::other(other),
        }
    }
}

/// Convenience result alias for `reth-evmdb-archive`.
pub type ArchiveResult<T> = Result<T, ArchiveError>;
