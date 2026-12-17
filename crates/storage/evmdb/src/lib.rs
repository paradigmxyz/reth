//! `reth-evmdb`: `evmdb` storage and state-root backend for `reth` (`--storage.v3`).
//!
//! Replaces MDBX for canonical state and trie storage with:
//! - [`EvmdbEnv`]: zero-`mdbx.dat` implementation of [`reth_db_api::database::Database`] and
//!   [`reth_db_api::database_metrics::DatabaseMetrics`] backed by `evmdb-disk` on-disk immutable
//!   slabs and an L0 coalescing memtable, skipping `AccountsTrie`/`StoragesTrie` writes under
//!   [`StorageSettings::v3()`](reth_db_api::models::StorageSettings::v3).
//! - [`EvmdbStateRootStrategy`][]: [`reth_engine_tree::tree::state_root_strategy::StateRootStrategy`]
//!   implementation backed by `evmdb-trie::EvmdbTrie` (`ParallelR3` + flat Merkle slabs +
//!   `EngineTree` fork overlays + CLOCK re-blinding), bypassing `SparseStateTrie`,
//!   `AccountsTrie`, and `StoragesTrie`.
//! - [`recovery`]: Option B crash recovery treating Static Files as the write-ahead log
//!   (`static_file_tip S >= evmdb_checkpoint_block C`).
//! - [`migrate`]: v2-to-v3 migration streaming `HashedAccounts`, `HashedStorages`, `Bytecodes`,
//!   and metadata sequentially from MDBX into `evmdb` slabs while leaving `static_files/` and
//!   `rocksdb/` untouched.

pub mod delta;
pub mod env;
pub mod migrate;
pub mod radix_state;
pub mod recovery;
pub mod state_root;

pub use env::{EvmdbCursorRO, EvmdbCursorRW, EvmdbEnv, EvmdbTx, EvmdbTxMut};
pub use migrate::{migrate_v2_to_v3, MigrationReport};
pub use radix_state::{
    DirectApplyReport, EvmdbFastState, EvmdbRadixStateProvider, RadixBulkIngestReport,
    RadixHintStats, RadixPrefetchReport,
};
pub use recovery::{recover_from_static_files, RecoveryMode, RecoveryReport};
pub use state_root::{EvmdbStateRootJob, EvmdbStateRootStrategy};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default L0 coalescing memtable byte budget (256 MiB).
pub const DEFAULT_MAX_L0_BYTES: usize = 256 * 1024 * 1024;

/// Default bounded RAM budget for `evmdb-trie` CLOCK re-blinding (512 MiB).
pub const DEFAULT_MAX_TRIE_RAM_BYTES: usize = 512 * 1024 * 1024;

/// Default block interval between durable `evmdb` slab checkpoints.
pub const DEFAULT_CHECKPOINT_INTERVAL_BLOCKS: u64 = 64;

/// Configuration for opening and running an `evmdb` storage and trie backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvmdbConfig {
    /// Maximum byte size of the L0 coalescing memtable before flushing to an immutable slab.
    pub max_l0_bytes: usize,
    /// Maximum RAM budget for resident `evmdb-trie` nodes before CLOCK subtrie re-blinding.
    pub max_trie_ram_bytes: usize,
    /// Number of canonical blocks between durable `evmdb` superblock checkpoints.
    pub checkpoint_interval_blocks: u64,
    /// Whether to open on-disk slab files with `O_DIRECT` to bypass the OS page cache.
    pub o_direct: bool,
    /// Number of persistent worker threads for parallel Keccak hashing and slab I/O.
    pub worker_threads: usize,
}

impl Default for EvmdbConfig {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism().map(usize::from).unwrap_or(4);
        Self {
            max_l0_bytes: DEFAULT_MAX_L0_BYTES,
            max_trie_ram_bytes: DEFAULT_MAX_TRIE_RAM_BYTES,
            checkpoint_interval_blocks: DEFAULT_CHECKPOINT_INTERVAL_BLOCKS,
            o_direct: true,
            worker_threads: cpus.clamp(1, 32),
        }
    }
}

impl EvmdbConfig {
    /// Returns a compact, buffered-I/O configuration suitable for unit and integration tests.
    pub const fn for_testing() -> Self {
        Self {
            max_l0_bytes: 16 * 1024 * 1024,
            max_trie_ram_bytes: 32 * 1024 * 1024,
            checkpoint_interval_blocks: 4,
            o_direct: false,
            worker_threads: 2,
        }
    }

    /// Sets [`Self::max_l0_bytes`].
    pub const fn with_max_l0_bytes(mut self, bytes: usize) -> Self {
        self.max_l0_bytes = bytes;
        self
    }

    /// Sets [`Self::max_trie_ram_bytes`].
    pub const fn with_max_trie_ram_bytes(mut self, bytes: usize) -> Self {
        self.max_trie_ram_bytes = bytes;
        self
    }

    /// Sets [`Self::checkpoint_interval_blocks`].
    pub const fn with_checkpoint_interval_blocks(mut self, blocks: u64) -> Self {
        self.checkpoint_interval_blocks = blocks;
        self
    }

    /// Sets [`Self::o_direct`].
    pub const fn with_o_direct(mut self, enabled: bool) -> Self {
        self.o_direct = enabled;
        self
    }

    /// Sets [`Self::worker_threads`].
    pub const fn with_worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = if threads == 0 { 1 } else { threads };
        self
    }
}

/// Errors returned by `reth-evmdb` storage, recovery, and migration operations.
#[derive(Debug, Error)]
pub enum EvmdbError {
    /// Underlying [`reth_db_api::DatabaseError`].
    #[error("database error: {0}")]
    Database(#[from] reth_db_api::DatabaseError),

    /// Underlying [`reth_errors::ProviderError`].
    #[error("provider error: {0}")]
    Provider(#[from] reth_errors::ProviderError),

    /// Underlying I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Underlying [`tempodb_primitives::Error`].
    #[error("evmdb primitive error: {0:?}")]
    Primitive(tempodb_primitives::Error),

    /// Static file tip lagged behind the durable `evmdb` checkpoint, violating Option B
    /// `S >= C` invariant.
    #[error(
        "Option B invariant violated: static file tip ({static_file_tip}) < evmdb checkpoint ({evmdb_checkpoint})"
    )]
    StaticFilesBehindCheckpoint {
        /// Highest block durably present in Static Files (`S`).
        static_file_tip: u64,
        /// Highest block durably checkpointed in `evmdb` (`C`).
        evmdb_checkpoint: u64,
    },

    /// State root mismatch observed during recovery replay or v2->v3 migration.
    #[error("state root mismatch at block {block_number}: expected {expected}, got {actual}")]
    StateRootMismatch {
        /// Block number whose state root mismatched.
        block_number: u64,
        /// Expected header or tip state root.
        expected: alloy_primitives::B256,
        /// Computed `evmdb-trie` state root.
        actual: alloy_primitives::B256,
    },

    /// Missing block or header required from Static Files during Option B crash recovery.
    #[error("missing block {block_number} in static files during crash recovery")]
    MissingRecoveryBlock {
        /// Missing block number.
        block_number: u64,
    },

    /// Generic backend error with context message.
    #[error("{0}")]
    Other(String),
}

impl From<tempodb_primitives::Error> for EvmdbError {
    fn from(err: tempodb_primitives::Error) -> Self {
        Self::Primitive(err)
    }
}

/// Convenience result alias for `reth-evmdb`.
pub type EvmdbResult<T> = Result<T, EvmdbError>;
