//! Storage metadata models.

use alloc::{string::String, vec::Vec};
use alloy_eips::{eip1898::BlockWithParent, BlockNumHash};
use alloy_primitives::B256;
use reth_codecs::{add_arbitrary_tests, Compact};
use reth_stages_types::CheckpointBlockRange;
use serde::{Deserialize, Serialize};

/// Storage configuration settings for this node.
///
/// Controls whether this node uses v2 storage layout (static files + `RocksDB` routing)
/// or v1/legacy layout (everything in MDBX).
///
/// These should be set during `init_genesis` or `init_db` depending on whether we want dictate
/// behaviour of new or old nodes respectively.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Compact, Serialize, Deserialize)]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(compact)]
pub struct StorageSettings {
    /// Whether this node uses v2 storage layout.
    ///
    /// When `true`, enables all v2 storage features:
    /// - Receipts and transaction senders in static files
    /// - History indices in `RocksDB` (accounts, storages, transaction hashes)
    /// - Account and storage changesets in static files
    /// - Hashed state tables as canonical state representation
    ///
    /// When `false`, uses v1/legacy layout (everything in MDBX).
    pub storage_v2: bool,
}

impl StorageSettings {
    /// Returns the default base `StorageSettings`.
    pub const fn base() -> Self {
        Self::v2()
    }

    /// Creates `StorageSettings` for v2 nodes with all storage features enabled:
    /// - Receipts and transaction senders in static files
    /// - History indices in `RocksDB` (storages, accounts, transaction hashes)
    /// - Account and storage changesets in static files
    /// - Hashed state as canonical state representation
    ///
    /// Use this when the `--storage.v2` CLI flag is set.
    pub const fn v2() -> Self {
        Self { storage_v2: true }
    }

    /// Creates `StorageSettings` for v1/legacy nodes.
    ///
    /// This keeps all data in MDBX, matching the original storage layout.
    pub const fn v1() -> Self {
        Self { storage_v2: false }
    }

    /// Returns `true` if this node uses v2 storage layout.
    pub const fn is_v2(&self) -> bool {
        self.storage_v2
    }

    /// Whether receipts are stored in static files.
    pub const fn receipts_in_static_files(&self) -> bool {
        self.storage_v2
    }

    /// Whether transaction senders are stored in static files.
    pub const fn transaction_senders_in_static_files(&self) -> bool {
        self.storage_v2
    }

    /// Whether storages history is stored in `RocksDB`.
    pub const fn storages_history_in_rocksdb(&self) -> bool {
        self.storage_v2
    }

    /// Whether transaction hash numbers are stored in `RocksDB`.
    pub const fn transaction_hash_numbers_in_rocksdb(&self) -> bool {
        self.storage_v2
    }

    /// Whether account history is stored in `RocksDB`.
    pub const fn account_history_in_rocksdb(&self) -> bool {
        self.storage_v2
    }

    /// Whether to use hashed state tables (`HashedAccounts`/`HashedStorages`) as the canonical
    /// state representation instead of plain state tables. Implied by v2 storage layout.
    pub const fn use_hashed_state(&self) -> bool {
        self.storage_v2
    }

    /// Returns `true` if any tables are configured to be stored in `RocksDB`.
    pub const fn any_in_rocksdb(&self) -> bool {
        self.storage_v2
    }
}

/// Marker for an in-progress partial state trie unwind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialStateTrieUnwindMarker {
    /// The Finish stage block number before the unwind started.
    pub finish_block_number: u64,
    /// The partial state trie frontier the pipeline is unwinding to.
    pub partial_state_trie: u64,
}

/// A pipeline unwind that must finish before forward execution can resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineUnwind {
    /// Last block to retain.
    pub target: u64,
    /// Stages in execution order. Offline unwinds intentionally exclude online stages.
    pub stages: Vec<String>,
    /// Invalid block that caused the unwind, if any.
    pub bad_block: Option<u64>,
}

/// A rejected file import whose downloaded ancestors still need verification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRecovery {
    /// Last candidate block before the rejection.
    pub parent: BlockNumHash,
    /// Hash of the header rejected during import.
    pub rejected: B256,
    /// Whether the original import skipped state-dependent stages.
    pub no_state: bool,
    /// Blocks whose Execution writes retained both account and storage changesets in this chunk.
    /// An absent range gives recovery no exemption from configured history distances.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_history: Option<CheckpointBlockRange>,
    /// Reason replay stopped early, preserved until the final unwind and migration complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_error: Option<String>,
}

impl ImportRecovery {
    /// Identifies the rejected block even after its header has been unwound.
    pub const fn rejected_block(&self) -> BlockWithParent {
        BlockWithParent::new(
            self.parent.hash,
            BlockNumHash::new(self.parent.number + 1, self.rejected),
        )
    }
}
