//! Direct `evmdb-radix` + `evmdb-trie` state provider (`EvmdbRadixStateProvider`) and top-level
//! zero-overhead bypass enum (`EvmdbFastState<P>`).
//!
//! Under `--storage.v3`, execution reads, batched prewarming, state-root hashing, and commits
//! bypass Reth's generic `DbTx` / `DbDupCursorRO` / Reth codec (`Encode`/`Decompress`) stack:
//! - Single unified hashed state storage on disk (`EvmdbRadixStore`: 256 partitions, fixed-size
//!   144 B accounts & 96 B storage slots, content-addressed `bytecodes.slab`, zero `Plain*`
//!   duplication, zero Reth codec).
//! - Co-located 4 KiB `NVMe` pages return both leaf state and inline Merkle `PageRevealHint` in
//!   one 4 KiB read, feeding `EvmdbTrie::prepopulate_reveal_hints` (`CoLocatedRevealCache`).

use crate::{
    delta::TableId,
    state_root::{hashed_post_state_to_delta, reth_account_to_evmdb, EvmdbStateRootStrategy},
    EvmdbConfig, EvmdbEnv, EvmdbError, EvmdbResult,
};
use alloy_consensus::constants::KECCAK_EMPTY;
use alloy_primitives::{keccak256, Address, BlockNumber, Bytes, StorageKey, StorageValue, B256, U256};
use evmdb_radix::{
    hash_address, hash_slot, AccountWithRoot, BulkIngestReport, DiskAccountRecord,
    DiskStorageRecord, EvmdbRadixStore, EvmdbStateView, PageRevealHint, RadixConfig,
    RadixStorageReveal,
};
use evmdb_trie::{
    encode_account_rlp, encode_slot_rlp, DiskMerkleSlabs, EngineTreeOverlay,
    HashedStateDelta, PrefixNibbles, SubtreeSummary, ACCOUNT_SCOPE_KEY,
};
use parking_lot::Mutex;
use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
use reth_db_api::{
    cursor::DbCursorRO, database::Database, table::{Decode, Decompress, Encode}, tables,
    transaction::DbTx, Tables,
};
use reth_errors::{ProviderError, ProviderResult};
use reth_primitives_traits::{Account, Bytecode};
use reth_stages_types::StageId;
use reth_storage_api::{
    AccountReader, BlockHashReader, BytecodeReader, EvmStateProvider, EvmStateProviderBox,
    FastPrefetchStats, FastStateBackend, HashedPostStateProvider, StateProofProvider,
    StateProvider, StateProviderBox, StateRootProvider, StorageRootProvider,
};
use reth_trie::{
    updates::TrieUpdates, AccountProof, DecodedMultiProofV2, ExecutionWitnessMode,
    HashedPostState, HashedPostStateSorted, HashedStorage, KeccakKeyHasher, MultiProofTargetsV2,
    StorageMultiProof, StorageProof, TrieInputSorted,
};
use reth_trie::bundle_state::BundleState;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tempodb_primitives::{
    Account as EvmdbAccount, Address as EvmdbAddress, EMPTY_CODE_HASH, EMPTY_ROOT_HASH, H256,
    StaticVec, U256 as EvmdbU256,
};
use tempodb_r3::{LeafVal, RevealProvider};
use tracing::{debug, trace};

/// Maximum number of entries fed into `EvmdbTrie::apply_hashed_delta` per chunk during bulk ingest.
const INGEST_TRIE_CHUNK: usize = 16_384;

#[inline]
pub(crate) const fn alloy_addr_to_evmdb(addr: Address) -> EvmdbAddress {
    EvmdbAddress::new(addr.0.0)
}

#[inline]
pub(crate) const fn alloy_b256_to_h256(b: B256) -> H256 {
    H256::new(b.0)
}

#[inline]
pub(crate) const fn alloy_u256_to_evmdb(v: U256) -> EvmdbU256 {
    EvmdbU256::from_be_bytes(v.to_be_bytes::<32>())
}

#[inline]
pub(crate) const fn evmdb_u256_to_alloy(v: EvmdbU256) -> U256 {
    U256::from_be_bytes(*v.as_be_bytes())
}

/// Converts an `evmdb-radix` [`AccountWithRoot`] into a Reth [`Account`] with zero heap allocation.
#[inline]
pub fn evmdb_account_to_reth(acc: AccountWithRoot) -> Account {
    Account {
        nonce: acc.nonce,
        balance: evmdb_u256_to_alloy(acc.balance),
        bytecode_hash: (acc.code_hash != EMPTY_CODE_HASH).then_some(B256::from(acc.code_hash.0)),
    }
}

/// Converts a Reth [`Account`] into an `evmdb-radix` [`AccountWithRoot`].
#[inline]
pub fn reth_account_to_radix(acc: &Account, storage_root: H256) -> AccountWithRoot {
    AccountWithRoot {
        nonce: acc.nonce,
        balance: alloy_u256_to_evmdb(acc.balance),
        code_hash: acc.bytecode_hash.map_or(EMPTY_CODE_HASH, alloy_b256_to_h256),
        storage_root,
    }
}

#[inline]
fn map_radix_err(err: tempodb_primitives::Error) -> ProviderError {
    ProviderError::other(std::io::Error::other(format!("evmdb-radix error: {err:?}")))
}

#[inline]
fn map_trie_err(err: tempodb_primitives::Error) -> ProviderError {
    ProviderError::other(std::io::Error::other(format!("evmdb-trie error: {err:?}")))
}

/// Builds a [`RadixConfig`] from an [`EvmdbConfig`] pointing at `radix_dir`.
pub fn radix_config_from_evmdb(radix_dir: impl Into<PathBuf>, config: &EvmdbConfig) -> RadixConfig {
    let mut cfg = RadixConfig::new(radix_dir);
    cfg.num_workers = config.worker_threads.max(1);
    cfg.prefer_uring = config.o_direct;
    cfg
}

/// Converts an account record and its inline [`PageRevealHint`] from a single 4 KiB radix page
/// read into a leaf-scoped [`SubtreeSummary`] safe to feed into `EvmdbTrie::prepopulate_reveal_hints`.
///
/// Using the exact 64-nibble leaf prefix preserves `CoLocatedRevealCache` soundness when on-disk
/// `DiskMerkleSlabs` holds multi-leaf 2-nibble buckets (no sibling leaves can ever be shadowed).
fn account_page_hint_to_summary(
    hashed_addr: H256,
    acct: Option<AccountWithRoot>,
    hint: PageRevealHint,
) -> Option<SubtreeSummary> {
    let mut leaves = Vec::new();
    if let Some(a) = acct {
        let evm_acc = EvmdbAccount {
            nonce: a.nonce,
            balance: a.balance,
            storage_root: a.storage_root,
            code_hash: a.code_hash,
        };
        if let Ok(lv) = encode_account_rlp(&evm_acc) {
            leaves.push((hashed_addr, lv));
        }
    }
    Some(SubtreeSummary {
        scope_key: ACCOUNT_SCOPE_KEY,
        prefix: PrefixNibbles::from_h256_prefix(&hashed_addr, 64),
        root_hash: hint.subtree_hash,
        inline_len: 0,
        inline_bytes: [0u8; 32],
        child_mask: hint.sibling_mask,
        leaves,
    })
}

/// Converts a storage slot record and its inline [`PageRevealHint`] from a single 4 KiB radix
/// page read into a leaf-scoped [`SubtreeSummary`] for `EvmdbTrie::prepopulate_reveal_hints`.
fn storage_page_hint_to_summary(
    hashed_addr: H256,
    hashed_slot: H256,
    val: Option<EvmdbU256>,
    hint: PageRevealHint,
) -> Option<SubtreeSummary> {
    let mut leaves = Vec::new();
    if let Some(v) = val && !v.is_zero() && let Ok(lv) = encode_slot_rlp(&v) {
        leaves.push((hashed_slot, lv));
    }
    Some(SubtreeSummary {
        scope_key: hashed_addr.0,
        prefix: PrefixNibbles::from_h256_prefix(&hashed_slot, 64),
        root_hash: hint.subtree_hash,
        inline_len: 0,
        inline_bytes: [0u8; 32],
        child_mask: hint.sibling_mask,
        leaves,
    })
}

/// Cumulative telemetry for inline co-located Merkle reveal hints collected from radix reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RadixHintStats {
    /// Inline `PageRevealHint` headers extracted from 4 KiB account pages.
    pub account_page_hints: u64,
    /// Inline `PageRevealHint` headers extracted from 4 KiB storage pages.
    pub storage_page_hints: u64,
    /// Reveal summaries pushed into `EvmdbTrie::prepopulate_reveal_hints`.
    pub trie_hints_populated: u64,
}

#[derive(Debug, Default)]
struct RadixHintStatsAtomic {
    account_page_hints: AtomicU64,
    storage_page_hints: AtomicU64,
    trie_hints_populated: AtomicU64,
}

impl RadixHintStatsAtomic {
    fn snapshot(&self) -> RadixHintStats {
        RadixHintStats {
            account_page_hints: self.account_page_hints.load(Ordering::Relaxed),
            storage_page_hints: self.storage_page_hints.load(Ordering::Relaxed),
            trie_hints_populated: self.trie_hints_populated.load(Ordering::Relaxed),
        }
    }
}

/// Summary returned by [`EvmdbRadixStateProvider::prefetch_accounts_and_slots`].
pub type RadixPrefetchReport = FastPrefetchStats;

/// Summary returned by [`EvmdbRadixStateProvider::apply_bundle_state_direct`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectApplyReport {
    /// Accounts upserted or tombstoned directly in `EvmdbRadixStore`.
    pub accounts_written: u64,
    /// Storage slots upserted or tombstoned directly in `EvmdbRadixStore`.
    pub storage_slots_written: u64,
    /// Immutable bytecodes written directly to `bytecodes.slab`.
    pub bytecodes_written: u64,
}

/// Summary returned by [`EvmdbRadixStateProvider::bulk_ingest_from_mdbx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadixBulkIngestReport {
    /// Report from `EvmdbRadixStore::bulk_ingest_accounts_and_storage`.
    pub radix_report: BulkIngestReport,
    /// Number of bytecodes streamed directly into `bytecodes.slab` (zero Reth codec).
    pub bytecodes_ingested: u64,
    /// Tip block number detected in source MDBX.
    pub tip_block: BlockNumber,
    /// Tip block hash detected in source MDBX.
    pub tip_hash: B256,
    /// Verified bit-exact Ethereum MPT `state_root`.
    pub state_root: B256,
    /// Total wall-clock duration.
    pub elapsed: Duration,
}

/// Direct on-disk `--storage.v3` state provider backed by `Arc<EvmdbRadixStore>` and
/// `EvmdbTrie` (with `CoLocatedRevealCache`).
///
/// Completely bypasses Reth's `DbTx` / `DbDupCursorRO` / `Encode` / `Decompress` stack:
/// - Accounts (144 B) and storage slots (96 B) live as unified hashed fixed-size binary records
///   across 256 shared-nothing radix partitions.
/// - Bytecodes live as raw bytes in content-addressed CRC32C `bytecodes.slab`.
/// - Single 4 KiB `NVMe` page reads return both state records and inline Merkle [`PageRevealHint`]
///   headers that feed [`EvmdbTrie::prepopulate_reveal_hints`].
#[derive(Clone)]
pub struct EvmdbRadixStateProvider {
    radix: Arc<EvmdbRadixStore>,
    trie_overlay: Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>>,
    block_hashes: Option<Arc<dyn BlockHashReader + Send + Sync>>,
    metadata_env: Option<EvmdbEnv>,
    hint_stats: Arc<RadixHintStatsAtomic>,
}

impl std::fmt::Debug for EvmdbRadixStateProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sb = self.radix.superblock();
        f.debug_struct("EvmdbRadixStateProvider")
            .field("checkpoint_block", &sb.checkpoint_block)
            .field("total_accounts", &sb.total_accounts)
            .field("total_storage_slots", &sb.total_storage_slots)
            .field("hint_stats", &self.hint_stats.snapshot())
            .finish_non_exhaustive()
    }
}

impl EvmdbRadixStateProvider {
    /// Opens (or creates) an `EvmdbRadixStore` in `<evmdb_dir>/radix` and an `EvmdbTrie`
    /// `EngineTreeOverlay` in `<evmdb_dir>/trie`, sharing both under one state provider.
    pub fn open(
        evmdb_dir: impl AsRef<Path>,
        genesis_hash: B256,
        config: &EvmdbConfig,
    ) -> EvmdbResult<Self> {
        let root = evmdb_dir.as_ref();
        let radix_dir = root.join("radix");
        let trie_dir = root.join("trie");
        std::fs::create_dir_all(&radix_dir)?;
        std::fs::create_dir_all(&trie_dir)?;

        let radix = Arc::new(EvmdbRadixStore::open(radix_config_from_evmdb(&radix_dir, config))?);
        let strategy = EvmdbStateRootStrategy::open(&trie_dir, genesis_hash, config)?;
        Ok(Self::new(radix, Arc::clone(strategy.overlay())))
    }

    /// Constructs a provider from an existing `Arc<EvmdbRadixStore>` and shared trie overlay.
    pub fn new(
        radix: Arc<EvmdbRadixStore>,
        trie_overlay: Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>>,
    ) -> Self {
        Self {
            radix,
            trie_overlay,
            block_hashes: None,
            metadata_env: None,
            hint_stats: Arc::new(RadixHintStatsAtomic::default()),
        }
    }

    /// Attaches a [`BlockHashReader`] for `BLOCKHASH` opcode and canonical header lookups.
    pub fn with_block_hash_reader(
        mut self,
        reader: Arc<dyn BlockHashReader + Send + Sync>,
    ) -> Self {
        self.block_hashes = Some(reader);
        self
    }

    /// Attaches the operational metadata [`EvmdbEnv`] (used for `CanonicalHeaders` lookups when no
    /// separate [`BlockHashReader`] is attached).
    pub fn with_metadata_env(mut self, env: EvmdbEnv) -> Self {
        self.metadata_env = Some(env);
        self
    }

    /// Returns a handle to the underlying 256-partition [`EvmdbRadixStore`].
    #[inline]
    pub const fn radix(&self) -> &Arc<EvmdbRadixStore> {
        &self.radix
    }

    /// Returns the shared `EvmdbTrie` [`EngineTreeOverlay`].
    #[inline]
    pub const fn trie_overlay(&self) -> &Arc<Mutex<EngineTreeOverlay<DiskMerkleSlabs>>> {
        &self.trie_overlay
    }

    /// Returns an [`EvmdbStateRootStrategy`] sharing the exact same live `EvmdbTrie` and
    /// `CoLocatedRevealCache` as this state provider.
    pub fn state_root_strategy(&self) -> EvmdbStateRootStrategy {
        EvmdbStateRootStrategy::from_shared_overlay(Arc::clone(&self.trie_overlay))
    }

    /// Returns cumulative inline Merkle reveal hint statistics.
    #[inline]
    pub fn hint_stats(&self) -> RadixHintStats {
        self.hint_stats.snapshot()
    }

    /// Directly feeds complete [`SubtreeSummary`] reveal hints into `EvmdbTrie::prepopulate_reveal_hints`
    /// (`CoLocatedRevealCache`) so blinded subtrees reveal with zero `DiskMerkleSlabs` I/O.
    pub fn prepopulate_reveal_hints(&self, hints: &[(H256, Vec<SubtreeSummary>)]) {
        let total: u64 = hints.iter().map(|(_, v)| v.len() as u64).sum();
        if total == 0 {
            return;
        }
        self.trie_overlay.lock().trie_mut().prepopulate_reveal_hints(hints);
        self.hint_stats.trie_hints_populated.fetch_add(total, Ordering::Relaxed);
    }

    /// Reveals storage leaves matching nibble `prefix` directly from `EvmdbRadixStore` via
    /// [`RadixStorageReveal`] (implementing `tempodb_r3::RevealProvider`).
    pub fn reveal_storage_leaves_from_radix(
        &self,
        prefix: &[u8],
    ) -> EvmdbResult<Vec<(H256, LeafVal)>> {
        let mut provider = RadixStorageReveal::new(&self.radix);
        let mut out: StaticVec<(H256, LeafVal)> = StaticVec::with_capacity(4096, "radix_reveal");
        provider.reveal_leaves(prefix, &mut out)?;
        Ok(out.as_slice().to_vec())
    }

    /// Batched direct `NVMe` prefetch for plain addresses and storage slots.
    ///
    /// Each 4 KiB `NVMe` read returns both state and an inline [`PageRevealHint`]; collected hints
    /// are fed directly into `EvmdbTrie::prepopulate_reveal_hints`.
    pub fn prefetch_accounts_and_slots(
        &self,
        accounts: &[Address],
        slots: &[(Address, StorageKey)],
    ) -> ProviderResult<RadixPrefetchReport> {
        let hashed_accounts: Vec<B256> = accounts.iter().map(keccak256).collect();
        let hashed_slots: Vec<(B256, B256)> = slots
            .iter()
            .map(|(addr, slot)| (keccak256(addr), keccak256(slot)))
            .collect();
        self.prefetch_hashed_accounts_and_slots(&hashed_accounts, &hashed_slots)
    }

    /// Batched direct `NVMe` prefetch for pre-hashed account keys and `(hashed_addr, hashed_slot)`.
    pub fn prefetch_hashed_accounts_and_slots(
        &self,
        hashed_accounts: &[B256],
        hashed_slots: &[(B256, B256)],
    ) -> ProviderResult<RadixPrefetchReport> {
        let before = self.radix.stats();

        let h_accts: Vec<H256> = hashed_accounts.iter().map(|b| alloy_b256_to_h256(*b)).collect();
        let h_slots: Vec<(H256, H256)> = hashed_slots
            .iter()
            .map(|(ha, hs)| (alloy_b256_to_h256(*ha), alloy_b256_to_h256(*hs)))
            .collect();

        let acct_res = if h_accts.is_empty() {
            Vec::new()
        } else {
            self.radix.get_batch_accounts_with_hints(&h_accts).map_err(map_radix_err)?
        };
        let stor_res = if h_slots.is_empty() {
            Vec::new()
        } else {
            self.radix.get_batch_storage_with_hints(&h_slots).map_err(map_radix_err)?
        };

        let mut accounts_found = 0usize;
        let mut slots_found = 0usize;
        let mut page_hints_collected = 0usize;
        let mut trie_hints: Vec<(H256, Vec<SubtreeSummary>)> = Vec::new();

        for (ha, (maybe_acc, maybe_hint)) in h_accts.iter().zip(acct_res) {
            if maybe_acc.is_some() {
                accounts_found += 1;
            }
            if let Some(hint) = maybe_hint {
                page_hints_collected += 1;
                self.hint_stats.account_page_hints.fetch_add(1, Ordering::Relaxed);
                if let Some(summary) = account_page_hint_to_summary(*ha, maybe_acc, hint) {
                    trie_hints.push((*ha, vec![summary]));
                }
            }
        }

        for ((ha, hs), (maybe_val, maybe_hint)) in h_slots.iter().zip(stor_res) {
            if maybe_val.is_some() {
                slots_found += 1;
            }
            if let Some(hint) = maybe_hint {
                page_hints_collected += 1;
                self.hint_stats.storage_page_hints.fetch_add(1, Ordering::Relaxed);
                if let Some(summary) = storage_page_hint_to_summary(*ha, *hs, maybe_val, hint) {
                    trie_hints.push((*hs, vec![summary]));
                }
            }
        }

        let trie_hints_populated = trie_hints.len();
        if !trie_hints.is_empty() {
            self.trie_overlay.lock().trie_mut().prepopulate_reveal_hints(&trie_hints);
            self.hint_stats
                .trie_hints_populated
                .fetch_add(trie_hints_populated as u64, Ordering::Relaxed);
        }

        let after = self.radix.stats();
        let report = RadixPrefetchReport {
            accounts_requested: hashed_accounts.len(),
            accounts_found,
            slots_requested: hashed_slots.len(),
            slots_found,
            page_hints_collected,
            trie_hints_populated,
            bloom_skips: after.bloom_skips.saturating_sub(before.bloom_skips),
            nvme_pages_read: after.nvme_pages_read.saturating_sub(before.nvme_pages_read),
        };
        trace!(target: "storage::evmdb::radix", ?report, "batched radix prefetch complete");
        Ok(report)
    }

    /// Directly applies a post-execution [`BundleState`] (and optional pre-hashed
    /// [`HashedPostState`]) into `EvmdbRadixStore` (single unified hashed state + raw
    /// `bytecodes.slab`, zero `Plain*` duplication, zero `DbTxMut`, zero Reth codec).
    pub fn apply_bundle_state_direct(
        &self,
        bundle_state: &BundleState,
        hashed_state: Option<&HashedPostState>,
    ) -> ProviderResult<DirectApplyReport> {
        let mut report = DirectApplyReport::default();

        // 1. Write new immutable bytecodes directly as raw bytes into `bytecodes.slab`.
        for (code_hash, bytecode) in &bundle_state.contracts {
            let raw = bytecode.original_byte_slice();
            if !raw.is_empty() && *code_hash != KECCAK_EMPTY {
                self.radix.put_code(raw).map_err(map_radix_err)?;
                report.bytecodes_written += 1;
            }
        }

        // 2. Write unified hashed accounts and storage slots directly to radix L0 partitions.
        if let Some(hs) = hashed_state {
            for (&h_addr, maybe_acc) in &hs.accounts {
                let ha = alloy_b256_to_h256(h_addr);
                let storage_root = self.trie_overlay.lock().trie().storage_root_hashed(&ha);
                let radix_acc = maybe_acc.as_ref().map(|a| reth_account_to_radix(a, storage_root));
                self.radix.put_account_hashed(ha, radix_acc).map_err(map_radix_err)?;
                report.accounts_written += 1;
            }
            for (&h_addr, storage) in &hs.storages {
                let ha = alloy_b256_to_h256(h_addr);
                for (&h_slot, &val) in &storage.storage {
                    self.radix
                        .put_storage_hashed(ha, alloy_b256_to_h256(h_slot), alloy_u256_to_evmdb(val))
                        .map_err(map_radix_err)?;
                    report.storage_slots_written += 1;
                }
            }
        } else {
            for (&addr, bundle_acct) in bundle_state.state() {
                let ha = hash_address(&alloy_addr_to_evmdb(addr));
                let storage_root = self.trie_overlay.lock().trie().storage_root_hashed(&ha);
                let radix_acc = bundle_acct.info.as_ref().map(|info| {
                    let acc: Account = info.clone().into();
                    reth_account_to_radix(&acc, storage_root)
                });
                self.radix.put_account_hashed(ha, radix_acc).map_err(map_radix_err)?;
                report.accounts_written += 1;

                for (&slot, slot_val) in &bundle_acct.storage {
                    let slot_b256 = B256::from(slot.to_be_bytes::<32>());
                    let hs = hash_slot(&alloy_b256_to_h256(slot_b256));
                    self.radix
                        .put_storage_hashed(ha, hs, alloy_u256_to_evmdb(slot_val.present_value))
                        .map_err(map_radix_err)?;
                    report.storage_slots_written += 1;
                }
            }
        }

        Ok(report)
    }

    /// Directly applies a [`HashedPostStateSorted`] into `EvmdbRadixStore`, bypassing
    /// `DbTxMut`/`HashedAccounts`/`HashedStorages` cursors.
    pub fn apply_hashed_post_state_direct(
        &self,
        hashed_state: &HashedPostStateSorted,
    ) -> ProviderResult<DirectApplyReport> {
        let mut report = DirectApplyReport::default();
        for (h_addr, maybe_acc) in hashed_state.accounts() {
            let ha = alloy_b256_to_h256(*h_addr);
            let storage_root = self.trie_overlay.lock().trie().storage_root_hashed(&ha);
            let radix_acc = maybe_acc.as_ref().map(|a| reth_account_to_radix(a, storage_root));
            self.radix.put_account_hashed(ha, radix_acc).map_err(map_radix_err)?;
            report.accounts_written += 1;
        }
        for (h_addr, storage) in hashed_state.account_storages() {
            let ha = alloy_b256_to_h256(*h_addr);
            for &(h_slot, val) in storage.storage_slots_ref() {
                self.radix
                    .put_storage_hashed(ha, alloy_b256_to_h256(h_slot), alloy_u256_to_evmdb(val))
                    .map_err(map_radix_err)?;
                report.storage_slots_written += 1;
            }
        }
        Ok(report)
    }

    /// Applies a [`BundleState`] (or pre-computed [`HashedPostState`]) directly to BOTH
    /// `EvmdbTrie` (computing bit-exact Ethereum `state_root`) and `EvmdbRadixStore`.
    pub fn apply_bundle_state_and_root(
        &self,
        block_number: BlockNumber,
        bundle_state: &BundleState,
        hashed_state: Option<&HashedPostState>,
    ) -> ProviderResult<(B256, DirectApplyReport)> {
        let owned_hs;
        let hs = match hashed_state {
            Some(h) => h,
            None => {
                owned_hs = self.hashed_post_state(bundle_state)?;
                &owned_hs
            }
        };
        let delta = hashed_post_state_to_delta(hs);
        let root = {
            let mut ov = self.trie_overlay.lock();
            ov.trie_mut().apply_hashed_delta(block_number, &delta).map_err(map_trie_err)?
        };
        let report = self.apply_bundle_state_direct(bundle_state, Some(hs))?;
        Ok((B256::from(root.0), report))
    }

    /// Streams `HashedAccounts`, `HashedStorages`, and `Bytecodes` directly from a read-only MDBX
    /// database into `EvmdbRadixStore::bulk_ingest_accounts_and_storage` (parallel 256-partition
    /// 512 KiB MDTS bursts) + `bytecodes.slab` + `EvmdbTrie`, verifying bit-exact `state_root`.
    pub fn bulk_ingest_from_mdbx(
        &self,
        mdbx_datadir: impl AsRef<Path>,
        expected_tip_root: Option<B256>,
        static_file_tip: Option<BlockNumber>,
    ) -> EvmdbResult<RadixBulkIngestReport> {
        let start = Instant::now();
        let src = mdbx_datadir.as_ref();
        let nested = src.join("db");
        let mdbx_path = if nested.join("mdbx.dat").exists() { nested } else { src.to_path_buf() };

        let mdbx = open_db_read_only(&mdbx_path, DatabaseArguments::default())
            .map_err(|e| EvmdbError::Other(format!("failed to open source MDBX read-only: {e}")))?;
        let mut src_tx = mdbx.tx()?;
        src_tx.disable_long_read_transaction_safety();

        let tip_block = src_tx
            .get::<tables::StageCheckpoints>(StageId::Finish.to_string())?
            .map(|cp| cp.block_number)
            .or_else(|| {
                src_tx
                    .cursor_read::<tables::CanonicalHeaders>()
                    .ok()
                    .and_then(|mut c| c.last().ok().flatten())
                    .map(|(num, _)| num)
            })
            .unwrap_or(0);
        let tip_hash = src_tx.get::<tables::CanonicalHeaders>(tip_block)?.unwrap_or(B256::ZERO);
        let sf_tip = static_file_tip.unwrap_or(tip_block);

        // 1. Stream HashedAccounts + build EvmdbTrie account leaves.
        let mut acct_records: Vec<DiskAccountRecord> = Vec::new();
        let mut chunk_epoch = 1u64;
        {
            let mut cur = src_tx.cursor_read::<tables::HashedAccounts>()?;
            let mut delta = HashedStateDelta::new();
            for row in cur.walk(None)? {
                let (hashed_addr, acct) = row?;
                let ha = alloy_b256_to_h256(hashed_addr);
                delta.put_account(ha, reth_account_to_evmdb(&acct));
                acct_records.push(DiskAccountRecord::present(
                    ha,
                    reth_account_to_radix(&acct, EMPTY_ROOT_HASH),
                ));
                if delta.accounts.len() >= INGEST_TRIE_CHUNK {
                    self.trie_overlay.lock().trie_mut().apply_hashed_delta(chunk_epoch, &delta)?;
                    delta = HashedStateDelta::new();
                    chunk_epoch += 1;
                }
            }
            if !delta.is_empty() {
                self.trie_overlay.lock().trie_mut().apply_hashed_delta(chunk_epoch, &delta)?;
                chunk_epoch += 1;
            }
        }

        // 2. Stream HashedStorages + build EvmdbTrie storage tries.
        let mut stor_records: Vec<DiskStorageRecord> = Vec::new();
        {
            let mut cur = src_tx.cursor_read::<tables::HashedStorages>()?;
            let mut delta = HashedStateDelta::new();
            for row in cur.walk(None)? {
                let (hashed_addr, entry) = row?;
                if entry.value.is_zero() {
                    continue;
                }
                let ha = alloy_b256_to_h256(hashed_addr);
                let hs = alloy_b256_to_h256(entry.key);
                let val = alloy_u256_to_evmdb(entry.value);
                delta.put_slot(ha, hs, val);
                stor_records.push(DiskStorageRecord::new(ha, hs, val));
                if delta.storage.len() >= INGEST_TRIE_CHUNK {
                    self.trie_overlay.lock().trie_mut().apply_hashed_delta(chunk_epoch, &delta)?;
                    delta = HashedStateDelta::new();
                    chunk_epoch += 1;
                }
            }
            if !delta.is_empty() {
                self.trie_overlay.lock().trie_mut().apply_hashed_delta(chunk_epoch, &delta)?;
            }
        }

        // 3. Stream Bytecodes directly as raw bytes into `bytecodes.slab` (zero Reth codec).
        let mut bytecodes_ingested = 0u64;
        {
            let mut cur = src_tx.cursor_read::<tables::Bytecodes>()?;
            for row in cur.walk(None)? {
                let (code_hash, bytecode) = row?;
                let raw = bytecode.original_byte_slice();
                if !raw.is_empty() && code_hash != KECCAK_EMPTY {
                    self.radix.put_code(raw)?;
                    bytecodes_ingested += 1;
                }
            }
        }

        drop(src_tx);
        drop(mdbx);

        // 4. Compute bit-exact state_root and attach real per-account storage_roots to records.
        let computed_root = {
            let mut ov = self.trie_overlay.lock();
            let root = ov.trie_mut().state_root()?;
            for rec in &mut acct_records {
                let ha = H256::new(rec.hashed_addr);
                rec.storage_root = ov.trie().storage_root_hashed(&ha).0;
            }
            B256::from(root.0)
        };

        if let Some(expected) = expected_tip_root && computed_root != expected {
            return Err(EvmdbError::StateRootMismatch {
                block_number: tip_block,
                expected,
                actual: computed_root,
            });
        }

        // 5. Parallel 256-partition 512 KiB MDTS bulk ingest + single superblock flip.
        let radix_report = self.radix.bulk_ingest_accounts_and_storage(
            acct_records,
            stor_records,
            tip_block,
            alloy_b256_to_h256(tip_hash),
            alloy_b256_to_h256(computed_root),
            sf_tip,
        )?;

        let _ = self.trie_overlay.lock().checkpoint_to_slabs(tip_block)?;

        let elapsed = start.elapsed();
        debug!(
            target: "storage::evmdb::radix",
            accounts = radix_report.accounts_ingested,
            storage_slots = radix_report.storage_slots_ingested,
            bytecodes_ingested,
            state_root = ?computed_root,
            ?elapsed,
            "bulk_ingest_from_mdbx completed"
        );

        Ok(RadixBulkIngestReport {
            radix_report,
            bytecodes_ingested,
            tip_block,
            tip_hash,
            state_root: computed_root,
            elapsed,
        })
    }

    /// Flushes dirty `EvmdbRadixStore` L0 partitions and `EvmdbTrie` flat Merkle slabs durably at
    /// `checkpoint_block`, enforcing Option B invariant `static_file_tip >= checkpoint_block`.
    pub fn flush_checkpoint(
        &self,
        checkpoint_block: BlockNumber,
        checkpoint_hash: B256,
        state_root: B256,
        static_file_tip: BlockNumber,
    ) -> EvmdbResult<u64> {
        if static_file_tip < checkpoint_block {
            return Err(EvmdbError::StaticFilesBehindCheckpoint {
                static_file_tip,
                evmdb_checkpoint: checkpoint_block,
            });
        }
        let _ = self.trie_overlay.lock().checkpoint_to_slabs(checkpoint_block)?;
        let bytes = self.radix.flush_all(
            checkpoint_block,
            alloy_b256_to_h256(checkpoint_hash),
            alloy_b256_to_h256(state_root),
            static_file_tip,
        )?;
        Ok(bytes)
    }
}

// ================================ Reth StateProvider Impls ================================

impl BlockHashReader for EvmdbRadixStateProvider {
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        if let Some(reader) = self.block_hashes.as_ref() {
            return reader.block_hash(number);
        }
        if let Some(env) = self.metadata_env.as_ref() {
            let disk_tid = TableId::Standard(Tables::CanonicalHeaders as usize).disk_table_id();
            let encoded_key = number.encode();
            if let Some(bytes) = env.store().get(disk_tid, encoded_key.as_ref()).map_err(map_radix_err)? {
                let hash = B256::decompress(&bytes).map_err(|e| ProviderError::Database(e.into()))?;
                return Ok(Some(hash));
            }
        }
        Ok(None)
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        if let Some(reader) = self.block_hashes.as_ref() {
            return reader.canonical_hashes_range(start, end);
        }
        if let Some(env) = self.metadata_env.as_ref() {
            let disk_tid = TableId::Standard(Tables::CanonicalHeaders as usize).disk_table_id();
            let start_key = start.encode();
            let end_key = end.encode();
            let iter = env
                .store()
                .scan_range(disk_tid, start_key.as_ref(), Some(end_key.as_ref()))
                .map_err(map_radix_err)?;
            let mut out = Vec::new();
            for item in iter {
                let (k, v) = item.map_err(map_radix_err)?;
                let num = BlockNumber::decode(&k).map_err(ProviderError::Database)?;
                if num >= start && num < end {
                    out.push(B256::decompress(&v).map_err(|e| ProviderError::Database(e.into()))?);
                }
            }
            return Ok(out);
        }
        Ok(Vec::new())
    }
}

impl AccountReader for EvmdbRadixStateProvider {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        let ha = hash_address(&alloy_addr_to_evmdb(*address));
        let (acct, hint) = self.radix.get_account_hashed_with_hint(&ha).map_err(map_radix_err)?;
        if let Some(h) = hint {
            self.hint_stats.account_page_hints.fetch_add(1, Ordering::Relaxed);
            if let Some(summary) = account_page_hint_to_summary(ha, acct, h) {
                self.trie_overlay
                    .lock()
                    .trie_mut()
                    .prepopulate_reveal_hints(&[(ha, vec![summary])]);
                self.hint_stats.trie_hints_populated.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(acct.map(evmdb_account_to_reth))
    }
}

impl BytecodeReader for EvmdbRadixStateProvider {
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        if *code_hash == KECCAK_EMPTY {
            return Ok(Some(Bytecode::default()));
        }
        let raw = self.radix.get_code(&alloy_b256_to_h256(*code_hash)).map_err(map_radix_err)?;
        Ok(raw.map(|b| Bytecode::new_raw(Bytes::from(b))))
    }
}

impl StateRootProvider for EvmdbRadixStateProvider {
    fn state_root(&self, hashed_state: HashedPostState) -> ProviderResult<B256> {
        let mut ov = self.trie_overlay.lock();
        if hashed_state.is_empty() {
            let root = ov.trie_mut().state_root().map_err(map_trie_err)?;
            return Ok(B256::from(root.0));
        }
        let delta = hashed_post_state_to_delta(&hashed_state);
        let next_blk = ov.canonical_block_num().saturating_add(1);
        let (root, undo) = ov
            .trie_mut()
            .apply_hashed_delta_with_undo(next_blk, &delta)
            .map_err(map_trie_err)?;
        ov.trie_mut().apply_undo(next_blk, &undo).map_err(map_trie_err)?;
        Ok(B256::from(root.0))
    }

    fn state_root_with_updates(
        &self,
        hashed_state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        let root = self.state_root(hashed_state)?;
        // Under `--storage.v3`, trie nodes live in `evmdb-trie` flat Merkle slabs; MDBX
        // `TrieUpdates` are intentionally empty.
        Ok((root, TrieUpdates::default()))
    }

    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInputSorted,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        self.state_root_with_updates(Arc::unwrap_or_clone(input.state).into())
    }
}

impl StorageRootProvider for EvmdbRadixStateProvider {
    fn storage_root(
        &self,
        address: Address,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        let mut ov = self.trie_overlay.lock();
        let evm_addr = alloy_addr_to_evmdb(address);
        if hashed_storage.storage.is_empty() {
            let root = ov.trie_mut().storage_root(&evm_addr).map_err(map_trie_err)?;
            return Ok(B256::from(root.0));
        }
        let ha = hash_address(&evm_addr);
        let mut delta = HashedStateDelta::new();
        for (&h_slot, &val) in &hashed_storage.storage {
            delta.put_slot(ha, alloy_b256_to_h256(h_slot), alloy_u256_to_evmdb(val));
        }
        let next_blk = ov.canonical_block_num().saturating_add(1);
        let (_state_root, undo) = ov
            .trie_mut()
            .apply_hashed_delta_with_undo(next_blk, &delta)
            .map_err(map_trie_err)?;
        let sroot = ov.trie_mut().storage_root(&evm_addr).map_err(map_trie_err)?;
        ov.trie_mut().apply_undo(next_blk, &undo).map_err(map_trie_err)?;
        Ok(B256::from(sroot.0))
    }

    fn storage_proof(
        &self,
        _address: Address,
        _slot: B256,
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        Err(ProviderError::UnsupportedProvider)
    }

    fn storage_multiproof(
        &self,
        _address: Address,
        _slots: &[B256],
        _hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        Err(ProviderError::UnsupportedProvider)
    }
}

impl StateProofProvider for EvmdbRadixStateProvider {
    fn proof(&self, _address: Address, _slots: &[B256]) -> ProviderResult<AccountProof> {
        Err(ProviderError::UnsupportedProvider)
    }

    fn multiproof_v2(
        &self,
        _targets: MultiProofTargetsV2,
        _requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        Err(ProviderError::UnsupportedProvider)
    }

    fn witness(
        &self,
        _target: HashedPostState,
        _mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        Err(ProviderError::UnsupportedProvider)
    }
}

impl HashedPostStateProvider for EvmdbRadixStateProvider {
    fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        Ok(HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle_state.state()))
    }
}

impl StateProvider for EvmdbRadixStateProvider {
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        let ha = hash_address(&alloy_addr_to_evmdb(account));
        let hs = hash_slot(&alloy_b256_to_h256(storage_key));
        let (val, hint) =
            self.radix.get_storage_hashed_with_hint(&ha, &hs).map_err(map_radix_err)?;
        if let Some(h) = hint {
            self.hint_stats.storage_page_hints.fetch_add(1, Ordering::Relaxed);
            if let Some(summary) = storage_page_hint_to_summary(ha, hs, val, h) {
                self.trie_overlay
                    .lock()
                    .trie_mut()
                    .prepopulate_reveal_hints(&[(hs, vec![summary])]);
                self.hint_stats.trie_hints_populated.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(val.map(evmdb_u256_to_alloy).filter(|v| !v.is_zero()))
    }
}

impl EvmStateProvider for EvmdbRadixStateProvider {
    #[inline]
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        AccountReader::basic_account(self, address)
    }

    #[inline]
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        BlockHashReader::block_hash(self, number)
    }

    #[inline]
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        BytecodeReader::bytecode_by_hash(self, code_hash)
    }

    #[inline]
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        StateProvider::storage(self, account, storage_key)
    }
}

impl FastStateBackend for EvmdbRadixStateProvider {
    fn prefetch_accounts_and_slots(
        &self,
        accounts: &[Address],
        slots: &[(Address, StorageKey)],
    ) -> ProviderResult<FastPrefetchStats> {
        Self::prefetch_accounts_and_slots(self, accounts, slots)
    }

    fn prefetch_hashed_accounts_and_slots(
        &self,
        hashed_accounts: &[B256],
        hashed_slots: &[(B256, B256)],
    ) -> ProviderResult<FastPrefetchStats> {
        Self::prefetch_hashed_accounts_and_slots(self, hashed_accounts, hashed_slots)
    }

    fn apply_bundle_state_direct(
        &self,
        bundle_state: &BundleState,
        hashed_state: Option<&HashedPostState>,
    ) -> ProviderResult<()> {
        let _ = Self::apply_bundle_state_direct(self, bundle_state, hashed_state)?;
        Ok(())
    }

    fn apply_hashed_post_state_direct(
        &self,
        hashed_state: &HashedPostStateSorted,
    ) -> ProviderResult<()> {
        let _ = Self::apply_hashed_post_state_direct(self, hashed_state)?;
        Ok(())
    }

    fn write_bytecodes_direct(&self, bytecodes: &[(B256, Bytecode)]) -> ProviderResult<()> {
        for (code_hash, bytecode) in bytecodes {
            let raw = bytecode.original_byte_slice();
            if !raw.is_empty() && *code_hash != KECCAK_EMPTY {
                self.radix.put_code(raw).map_err(map_radix_err)?;
            }
        }
        Ok(())
    }

    fn into_state_provider_box(self: Arc<Self>) -> StateProviderBox {
        Box::new(self)
    }

    fn into_evm_state_provider_box(self: Arc<Self>) -> EvmStateProviderBox {
        Box::new(self.into_evm_state_provider())
    }
}

// ============================ Top-Level Bypass Enum ============================

/// Top-level monomorphized bypass enum for Reth execution, prewarming, state-root hashing, and
/// commits.
///
/// When `--storage.v3` is active, [`EvmdbFastState::EvmdbRadix`] dispatches directly into
/// [`EvmdbRadixStateProvider`] (`evmdb-radix` + `evmdb-trie`), bypassing Reth's `DbTx`,
/// `DbDupCursorRO`, and `Encode`/`Decompress` codec stack completely.
#[derive(Debug, Clone)]
pub enum EvmdbFastState<P> {
    /// Standard Reth `StateProvider` (MDBX / `LatestStateProvider` / `OverlayStateProvider`).
    Generic(P),
    /// Direct `evmdb-radix` + `evmdb-trie` on-disk state provider.
    EvmdbRadix(Arc<EvmdbRadixStateProvider>),
}

impl<P> EvmdbFastState<P> {
    /// Returns `true` when this instance uses the direct `evmdb-radix` fast path.
    #[inline]
    pub const fn is_evmdb_radix(&self) -> bool {
        matches!(self, Self::EvmdbRadix(_))
    }

    /// Returns the inner [`EvmdbRadixStateProvider`] if active.
    #[inline]
    pub const fn as_evmdb_radix(&self) -> Option<&Arc<EvmdbRadixStateProvider>> {
        match self {
            Self::EvmdbRadix(r) => Some(r),
            Self::Generic(_) => None,
        }
    }

    /// Batched direct `NVMe` prefetch when [`EvmdbFastState::EvmdbRadix`] is active; returns
    /// `Ok(None)` for generic providers.
    pub fn prefetch_accounts_and_slots(
        &self,
        accounts: &[Address],
        slots: &[(Address, StorageKey)],
    ) -> ProviderResult<Option<RadixPrefetchReport>> {
        match self {
            Self::EvmdbRadix(r) => Ok(Some(r.prefetch_accounts_and_slots(accounts, slots)?)),
            Self::Generic(_) => Ok(None),
        }
    }

    /// Directly applies a [`BundleState`] when [`EvmdbFastState::EvmdbRadix`] is active; returns
    /// `Ok(None)` for generic providers.
    pub fn apply_bundle_state_direct(
        &self,
        bundle_state: &BundleState,
        hashed_state: Option<&HashedPostState>,
    ) -> ProviderResult<Option<DirectApplyReport>> {
        match self {
            Self::EvmdbRadix(r) => {
                Ok(Some(r.apply_bundle_state_direct(bundle_state, hashed_state)?))
            }
            Self::Generic(_) => Ok(None),
        }
    }
}

impl<P: BlockHashReader> BlockHashReader for EvmdbFastState<P> {
    #[inline]
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        match self {
            Self::Generic(p) => p.block_hash(number),
            Self::EvmdbRadix(r) => BlockHashReader::block_hash(r.as_ref(), number),
        }
    }

    #[inline]
    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        match self {
            Self::Generic(p) => p.canonical_hashes_range(start, end),
            Self::EvmdbRadix(r) => r.canonical_hashes_range(start, end),
        }
    }
}

impl<P: AccountReader> AccountReader for EvmdbFastState<P> {
    #[inline]
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        match self {
            Self::Generic(p) => p.basic_account(address),
            Self::EvmdbRadix(r) => AccountReader::basic_account(r.as_ref(), address),
        }
    }
}

impl<P: BytecodeReader> BytecodeReader for EvmdbFastState<P> {
    #[inline]
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        match self {
            Self::Generic(p) => p.bytecode_by_hash(code_hash),
            Self::EvmdbRadix(r) => BytecodeReader::bytecode_by_hash(r.as_ref(), code_hash),
        }
    }
}

impl<P: StateRootProvider> StateRootProvider for EvmdbFastState<P> {
    #[inline]
    fn state_root(&self, hashed_state: HashedPostState) -> ProviderResult<B256> {
        match self {
            Self::Generic(p) => p.state_root(hashed_state),
            Self::EvmdbRadix(r) => r.state_root(hashed_state),
        }
    }

    #[inline]
    fn state_root_with_updates(
        &self,
        hashed_state: HashedPostState,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        match self {
            Self::Generic(p) => p.state_root_with_updates(hashed_state),
            Self::EvmdbRadix(r) => r.state_root_with_updates(hashed_state),
        }
    }

    #[inline]
    fn state_root_from_nodes_with_updates(
        &self,
        input: TrieInputSorted,
    ) -> ProviderResult<(B256, TrieUpdates)> {
        match self {
            Self::Generic(p) => p.state_root_from_nodes_with_updates(input),
            Self::EvmdbRadix(r) => r.state_root_from_nodes_with_updates(input),
        }
    }
}

impl<P: StorageRootProvider> StorageRootProvider for EvmdbFastState<P> {
    #[inline]
    fn storage_root(
        &self,
        address: Address,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<B256> {
        match self {
            Self::Generic(p) => p.storage_root(address, hashed_storage),
            Self::EvmdbRadix(r) => r.storage_root(address, hashed_storage),
        }
    }

    #[inline]
    fn storage_proof(
        &self,
        address: Address,
        slot: B256,
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageProof> {
        match self {
            Self::Generic(p) => p.storage_proof(address, slot, hashed_storage),
            Self::EvmdbRadix(r) => r.storage_proof(address, slot, hashed_storage),
        }
    }

    #[inline]
    fn storage_multiproof(
        &self,
        address: Address,
        slots: &[B256],
        hashed_storage: HashedStorage,
    ) -> ProviderResult<StorageMultiProof> {
        match self {
            Self::Generic(p) => p.storage_multiproof(address, slots, hashed_storage),
            Self::EvmdbRadix(r) => r.storage_multiproof(address, slots, hashed_storage),
        }
    }
}

impl<P: StateProofProvider> StateProofProvider for EvmdbFastState<P> {
    #[inline]
    fn proof(&self, address: Address, slots: &[B256]) -> ProviderResult<AccountProof> {
        match self {
            Self::Generic(p) => p.proof(address, slots),
            Self::EvmdbRadix(r) => r.proof(address, slots),
        }
    }

    #[inline]
    fn multiproof_v2(
        &self,
        targets: MultiProofTargetsV2,
        requires_masks: bool,
    ) -> ProviderResult<DecodedMultiProofV2> {
        match self {
            Self::Generic(p) => p.multiproof_v2(targets, requires_masks),
            Self::EvmdbRadix(r) => r.multiproof_v2(targets, requires_masks),
        }
    }

    #[inline]
    fn witness(
        &self,
        target: HashedPostState,
        mode: ExecutionWitnessMode,
    ) -> ProviderResult<Vec<Bytes>> {
        match self {
            Self::Generic(p) => p.witness(target, mode),
            Self::EvmdbRadix(r) => r.witness(target, mode),
        }
    }
}

impl<P: HashedPostStateProvider> HashedPostStateProvider for EvmdbFastState<P> {
    #[inline]
    fn hashed_post_state(&self, bundle_state: &BundleState) -> ProviderResult<HashedPostState> {
        match self {
            Self::Generic(p) => p.hashed_post_state(bundle_state),
            Self::EvmdbRadix(r) => r.hashed_post_state(bundle_state),
        }
    }
}

impl<P: StateProvider> StateProvider for EvmdbFastState<P> {
    #[inline]
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        match self {
            Self::Generic(p) => p.storage(account, storage_key),
            Self::EvmdbRadix(r) => StateProvider::storage(r.as_ref(), account, storage_key),
        }
    }
}

impl<P: EvmStateProvider> EvmStateProvider for EvmdbFastState<P> {
    #[inline]
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        match self {
            Self::Generic(p) => p.basic_account(address),
            Self::EvmdbRadix(r) => AccountReader::basic_account(r.as_ref(), address),
        }
    }

    #[inline]
    fn block_hash(&self, number: BlockNumber) -> ProviderResult<Option<B256>> {
        match self {
            Self::Generic(p) => p.block_hash(number),
            Self::EvmdbRadix(r) => BlockHashReader::block_hash(r.as_ref(), number),
        }
    }

    #[inline]
    fn bytecode_by_hash(&self, code_hash: &B256) -> ProviderResult<Option<Bytecode>> {
        match self {
            Self::Generic(p) => p.bytecode_by_hash(code_hash),
            Self::EvmdbRadix(r) => BytecodeReader::bytecode_by_hash(r.as_ref(), code_hash),
        }
    }

    #[inline]
    fn storage(
        &self,
        account: Address,
        storage_key: StorageKey,
    ) -> ProviderResult<Option<StorageValue>> {
        match self {
            Self::Generic(p) => p.storage(account, storage_key),
            Self::EvmdbRadix(r) => StateProvider::storage(r.as_ref(), account, storage_key),
        }
    }
}
