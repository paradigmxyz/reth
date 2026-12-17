//! Storage metadata models.

use alloc::{string::String, vec::Vec};
use reth_codecs::{add_arbitrary_tests, Compact};
use serde::{Deserialize, Serialize};

/// Storage configuration settings for this node.
///
/// Controls whether this node uses v3 storage layout (v2 + `evmdb` state/trie backend),
/// v3 history layout (`evmdb-archive` hybrid archive for static files + history indices),
/// v2 storage layout (static files + `RocksDB` routing), or v1/legacy layout (everything in MDBX).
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
    /// Whether this node uses v3 storage layout (`evmdb` state/trie backend).
    ///
    /// Defaults to `false` for backwards compatibility with persisted v1/v2 metadata.
    #[serde(default)]
    pub storage_v3: bool,
    /// Whether this node uses `evmdb-archive` hybrid storage for static files and history indices.
    ///
    /// Defaults to `false` for backwards compatibility with persisted v1/v2/v3 metadata.
    #[serde(default)]
    pub storage_v3_history: bool,
}

impl StorageSettings {
    /// Returns the default base `StorageSettings`.
    pub const fn base() -> Self {
        Self::v2()
    }

    /// Creates `StorageSettings` for v3 nodes (`evmdb` state/trie backend on top of v2 layout).
    ///
    /// Use this when the `--storage.v3` CLI flag is set.
    pub const fn v3() -> Self {
        Self { storage_v2: true, storage_v3: true, storage_v3_history: false }
    }

    /// Creates `StorageSettings` for v3 hybrid archive nodes (`evmdb-archive` for static files
    /// and history indices on top of v2 layout).
    ///
    /// Use this when the `--storage.v3-history` CLI flag is set standalone.
    pub const fn v3_history() -> Self {
        Self { storage_v2: true, storage_v3: false, storage_v3_history: true }
    }

    /// Enables `evmdb-archive` hybrid archive storage on top of these settings.
    pub const fn with_v3_history(mut self) -> Self {
        self.storage_v2 = true;
        self.storage_v3_history = true;
        self
    }

    /// Creates `StorageSettings` for v2 nodes with all storage features enabled:
    /// - Receipts and transaction senders in static files
    /// - History indices in `RocksDB` (storages, accounts, transaction hashes)
    /// - Account and storage changesets in static files
    /// - Hashed state as canonical state representation
    ///
    /// Use this when the `--storage.v2` CLI flag is set.
    pub const fn v2() -> Self {
        Self { storage_v2: true, storage_v3: false, storage_v3_history: false }
    }

    /// Creates `StorageSettings` for v1/legacy nodes.
    ///
    /// This keeps all data in MDBX, matching the original storage layout.
    pub const fn v1() -> Self {
        Self { storage_v2: false, storage_v3: false, storage_v3_history: false }
    }

    /// Returns `true` if this node uses v2 storage layout (including v3, which builds on v2).
    pub const fn is_v2(&self) -> bool {
        self.storage_v2
    }

    /// Returns `true` if this node uses v3 storage layout.
    pub const fn is_v3(&self) -> bool {
        self.storage_v3
    }

    /// Returns `true` if this node uses v3 hybrid archive storage (`--storage.v3-history`).
    pub const fn is_v3_history(&self) -> bool {
        self.storage_v3_history
    }

    /// Returns `true` if this node uses `evmdb` as its state/trie storage backend.
    pub const fn uses_evmdb(&self) -> bool {
        self.storage_v3
    }

    /// Returns `true` if this node uses `evmdb-archive` for static files and history indices.
    pub const fn uses_evmdb_archive(&self) -> bool {
        self.storage_v3_history
    }

    /// Returns `true` if this node skips MDBX trie tables because trie state lives in `evmdb`.
    pub const fn skips_trie_tables(&self) -> bool {
        self.storage_v3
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_settings_serde_backwards_compat() {
        let v2: StorageSettings = serde_json::from_str(r#"{"storage_v2":true}"#).unwrap();
        assert_eq!(v2, StorageSettings::v2());
        assert!(v2.is_v2());
        assert!(!v2.storage_v3);
        assert!(!v2.is_v3());
        assert!(!v2.uses_evmdb());
        assert!(!v2.skips_trie_tables());
        assert!(!v2.storage_v3_history);
        assert!(!v2.is_v3_history());
        assert!(!v2.uses_evmdb_archive());

        let v1: StorageSettings = serde_json::from_str(r#"{"storage_v2":false}"#).unwrap();
        assert_eq!(v1, StorageSettings::v1());
        assert!(!v1.is_v2());
        assert!(!v1.storage_v3);
        assert!(!v1.is_v3());
        assert!(!v1.uses_evmdb());
        assert!(!v1.skips_trie_tables());
        assert!(!v1.storage_v3_history);
        assert!(!v1.is_v3_history());
        assert!(!v1.uses_evmdb_archive());

        let legacy_v3: StorageSettings =
            serde_json::from_str(r#"{"storage_v2":true,"storage_v3":true}"#).unwrap();
        assert_eq!(legacy_v3, StorageSettings::v3());
        assert!(!legacy_v3.storage_v3_history);
        assert!(!legacy_v3.uses_evmdb_archive());
    }

    #[test]
    fn test_storage_settings_v3_serde_roundtrip() {
        let v3 = StorageSettings::v3();
        assert!(v3.is_v2());
        assert!(v3.is_v3());
        assert!(v3.uses_evmdb());
        assert!(v3.skips_trie_tables());
        assert!(!v3.is_v3_history());
        assert!(!v3.uses_evmdb_archive());

        let serialized = serde_json::to_string(&v3).unwrap();
        let deserialized: StorageSettings = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, v3);
    }

    #[test]
    fn test_storage_settings_v3_history_serde_roundtrip() {
        let v3_hist = StorageSettings::v3_history();
        assert!(v3_hist.is_v2());
        assert!(!v3_hist.is_v3());
        assert!(!v3_hist.uses_evmdb());
        assert!(v3_hist.is_v3_history());
        assert!(v3_hist.uses_evmdb_archive());
        assert!(v3_hist.receipts_in_static_files());
        assert!(v3_hist.transaction_senders_in_static_files());
        assert!(v3_hist.storages_history_in_rocksdb());
        assert!(v3_hist.transaction_hash_numbers_in_rocksdb());
        assert!(v3_hist.account_history_in_rocksdb());

        let serialized = serde_json::to_string(&v3_hist).unwrap();
        let deserialized: StorageSettings = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, v3_hist);

        let combined = StorageSettings::v3().with_v3_history();
        assert!(combined.is_v2());
        assert!(combined.is_v3());
        assert!(combined.uses_evmdb());
        assert!(combined.is_v3_history());
        assert!(combined.uses_evmdb_archive());

        let serialized = serde_json::to_string(&combined).unwrap();
        let deserialized: StorageSettings = serde_json::from_str(&serialized).unwrap();
        assert_eq!(deserialized, combined);
    }
}
