//! `EvmdbEnv`: zero-`mdbx.dat` implementation of [`reth_db_api::database::Database`],
//! [`DatabaseMetrics`], [`DbTx`], [`DbTxMut`], [`DbCursorRO`], [`DbCursorRW`],
//! [`DbDupCursorRO`], and [`DbDupCursorRW`] backed by `evmdb-disk`.
//!
//! Under [`StorageSettings::v3()`], writes to `AccountsTrie` and `StoragesTrie` are skipped
//! because trie state lives natively in `evmdb-trie` flat Merkle slabs.

use crate::{
    delta::{
        decode_dupsort_key, encode_dupsort_key, encode_dupsort_key_prefix, max_pair, max_val,
        min_pair, min_val, DupSortDelta, NormalDelta, TableDelta, TableId, TxWriteOverlay,
    },
    EvmdbConfig, EvmdbError, EvmdbResult,
};
use crate::radix_state::{evmdb_account_to_reth, radix_config_from_evmdb};
use alloy_primitives::{Bytes, B256};
use evmdb_disk::{CheckpointReceipt, EvmdbDiskStore, FlushHandle, StoreConfig, TelemetrySnapshot};
use evmdb_radix::{EvmdbRadixStore, EvmdbStateView};
use reth_primitives_traits::Bytecode;
use metrics::Label;
use parking_lot::{Condvar, Mutex, RwLock};
use reth_db_api::{
    common::{PairResult, ValueOnlyResult},
    cursor::{
        DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW, DupWalker, RangeWalker,
        ReverseWalker, Walker,
    },
    database::Database,
    database_metrics::DatabaseMetrics,
    models::StorageSettings,
    table::{Compress, Decode, Decompress, DupSort, Encode, IntoVec, Table, TableImporter},
    transaction::{DbTx, DbTxMut},
    DatabaseError, Tables,
};
use reth_storage_api::metadata::keys as metadata_keys;
use std::{
    collections::BTreeMap,
    marker::PhantomData,
    ops::{Bound, RangeBounds},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};
use tempodb_primitives::H256;

#[inline]
fn map_disk_err(err: tempodb_primitives::Error) -> DatabaseError {
    DatabaseError::Other(format!("evmdb-disk error: {err:?}"))
}

#[inline]
fn decode_pair<T: Table>(k: &[u8], v: &[u8]) -> Result<(T::Key, T::Value), DatabaseError> {
    Ok((T::Key::decode(k)?, T::Value::decompress(v)?))
}

/// Computes the lexicographically smallest byte slice strictly greater than `key`.
#[inline]
fn next_byte_key(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len() + 1);
    out.extend_from_slice(key);
    out.push(0x00);
    out
}

/// Exclusive upper bound for all keys starting with `prefix`.
fn prefix_exclusive_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xFF {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// Serializes write transactions (matching MDBX single-writer MVCC semantics) without blocking
/// concurrent read transactions.
#[derive(Debug, Default)]
struct WriterGate {
    active: Mutex<bool>,
    cvar: Condvar,
}

struct WriterPermit {
    inner: Arc<EvmdbInner>,
}

impl std::fmt::Debug for WriterPermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriterPermit")
    }
}

impl WriterPermit {
    fn acquire(inner: Arc<EvmdbInner>) -> Self {
        let mut active = inner.write_gate.active.lock();
        while *active {
            inner.write_gate.cvar.wait(&mut active);
        }
        *active = true;
        drop(active);
        Self { inner }
    }
}

impl Drop for WriterPermit {
    fn drop(&mut self) {
        let mut active = self.inner.write_gate.active.lock();
        *active = false;
        self.inner.write_gate.cvar.notify_one();
    }
}

#[derive(Debug)]
struct EvmdbInner {
    path: PathBuf,
    config: EvmdbConfig,
    store: EvmdbDiskStore,
    radix: Option<Arc<EvmdbRadixStore>>,
    write_gate: WriterGate,
    last_txnid: AtomicU64,
    active_readers: Mutex<BTreeMap<u64, usize>>,
    skip_trie_tables: AtomicBool,
    storage_settings: RwLock<StorageSettings>,
    trie_writes_skipped: AtomicU64,
}

/// Zero-MDBX `evmdb` database environment implementing [`Database`] and [`DatabaseMetrics`].
///
/// Backed by `evmdb-disk::EvmdbDiskStore` (256-shard coalescing L0 memtable + 512 B sector-aligned
/// immutable CRC32C slabs + 8 B/slot DRAM fingerprint index + dual-slot 4 KiB CRC32C
/// `evmdb.superblock`). Never creates `mdbx.dat`.
#[derive(Clone, Debug)]
pub struct EvmdbEnv {
    inner: Arc<EvmdbInner>,
}

impl EvmdbEnv {
    /// Opens or creates an `evmdb` database directory with the given [`EvmdbConfig`].
    ///
    /// Inspects persisted `Metadata[storage_settings]` if present; otherwise defaults to
    /// [`StorageSettings::v3()`] so `AccountsTrie` and `StoragesTrie` writes are skipped.
    pub fn open(dir: impl AsRef<Path>, config: EvmdbConfig) -> EvmdbResult<Self> {
        let path = dir.as_ref().to_path_buf();
        let store_cfg = StoreConfig {
            max_batch_size: 4096,
            o_direct: config.o_direct,
            l1_compaction_trigger: 8,
            background_worker: true,
        };
        let store = EvmdbDiskStore::open_with_config(&path, store_cfg)?;
        let initial_txnid = store.superblock_generation().max(1);

        // Load persisted storage settings if present, else default to StorageSettings::v3().
        let meta_tid = TableId::Standard(Tables::Metadata as usize).disk_table_id();
        let settings = store
            .get(meta_tid, metadata_keys::STORAGE_SETTINGS.as_bytes())?
            .and_then(|bytes| serde_json::from_slice::<StorageSettings>(&bytes).ok())
            .unwrap_or_else(StorageSettings::v3);

        let radix_dir = path.join("radix");
        let radix = if radix_dir.join("superblock.rdx").exists() {
            Some(Arc::new(EvmdbRadixStore::open(radix_config_from_evmdb(
                &radix_dir,
                &config,
            ))?))
        } else {
            None
        };

        let inner = Arc::new(EvmdbInner {
            path,
            config,
            store,
            radix,
            write_gate: WriterGate::default(),
            last_txnid: AtomicU64::new(initial_txnid),
            active_readers: Mutex::new(BTreeMap::new()),
            skip_trie_tables: AtomicBool::new(settings.skips_trie_tables()),
            storage_settings: RwLock::new(settings),
            trie_writes_skipped: AtomicU64::new(0),
        });
        Ok(Self { inner })
    }

    /// Opens or creates an `evmdb` database directory with [`EvmdbConfig::default()`].
    pub fn open_default(dir: impl AsRef<Path>) -> EvmdbResult<Self> {
        Self::open(dir, EvmdbConfig::default())
    }

    /// Returns a reference to the underlying `evmdb-disk` store.
    #[inline]
    pub fn store(&self) -> &EvmdbDiskStore {
        &self.inner.store
    }

    /// Returns the attached `EvmdbRadixStore` (present when `<dir>/radix/superblock.rdx`
    /// exists, e.g. after v2 -> v3 bulk migration or radix initialization).
    #[inline]
    pub fn radix(&self) -> Option<&Arc<EvmdbRadixStore>> {
        self.inner.radix.as_ref()
    }

    /// Returns the [`EvmdbConfig`] used to open this environment.
    #[inline]
    pub fn config(&self) -> &EvmdbConfig {
        &self.inner.config
    }

    /// Returns the current [`StorageSettings`] cached by this environment.
    #[inline]
    pub fn storage_settings(&self) -> StorageSettings {
        *self.inner.storage_settings.read()
    }

    /// Updates the active [`StorageSettings`] and toggles trie-table write skipping accordingly.
    pub fn set_storage_settings(&self, settings: StorageSettings) {
        *self.inner.storage_settings.write() = settings;
        self.inner.skip_trie_tables.store(settings.skips_trie_tables(), Ordering::Release);
    }

    /// Returns `true` if `AccountsTrie` and `StoragesTrie` writes are currently skipped.
    #[inline]
    pub fn skips_trie_tables(&self) -> bool {
        self.inner.skip_trie_tables.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of skipped `AccountsTrie`/`StoragesTrie` write operations.
    #[inline]
    pub fn trie_writes_skipped(&self) -> u64 {
        self.inner.trie_writes_skipped.load(Ordering::Relaxed)
    }

    /// Returns the durable checkpoint block number recorded in `evmdb.superblock`.
    #[inline]
    pub fn checkpoint_block(&self) -> u64 {
        self.inner.store.checkpoint_block()
    }

    /// Returns the durable checkpoint block hash recorded in `evmdb.superblock`.
    #[inline]
    pub fn checkpoint_hash(&self) -> B256 {
        B256::from(self.inner.store.checkpoint_hash().0)
    }

    /// Returns the durable checkpoint state root recorded in `evmdb.superblock`.
    #[inline]
    pub fn checkpoint_state_root(&self) -> B256 {
        B256::from(self.inner.store.state_root().0)
    }

    /// Returns point-in-time telemetry from the underlying `evmdb-disk` store.
    #[inline]
    pub fn telemetry(&self) -> TelemetrySnapshot {
        self.inner.store.telemetry()
    }

    /// Flushes active L0 entries into an immutable 512 B-aligned CRC32C slab and atomically flips
    /// `evmdb.superblock` at `checkpoint_block`, enforcing `checkpoint_block <= static_file_tip`.
    pub fn flush_checkpoint(
        &self,
        checkpoint_block: u64,
        checkpoint_hash: B256,
        state_root: B256,
        static_file_tip: u64,
    ) -> EvmdbResult<CheckpointReceipt> {
        if checkpoint_block > static_file_tip {
            return Err(EvmdbError::StaticFilesBehindCheckpoint {
                static_file_tip,
                evmdb_checkpoint: checkpoint_block,
            });
        }
        let receipt = self.inner.store.flush_checkpoint(
            checkpoint_block,
            H256::new(checkpoint_hash.0),
            H256::new(state_root.0),
            static_file_tip,
        )?;
        Ok(receipt)
    }

    /// Non-blocking background checkpoint flush.
    pub fn flush_checkpoint_async(
        &self,
        checkpoint_block: u64,
        checkpoint_hash: B256,
        state_root: B256,
        static_file_tip: u64,
    ) -> EvmdbResult<FlushHandle> {
        if checkpoint_block > static_file_tip {
            return Err(EvmdbError::StaticFilesBehindCheckpoint {
                static_file_tip,
                evmdb_checkpoint: checkpoint_block,
            });
        }
        let handle = self.inner.store.flush_checkpoint_async(
            checkpoint_block,
            H256::new(checkpoint_hash.0),
            H256::new(state_root.0),
            static_file_tip,
        )?;
        Ok(handle)
    }

    /// Flushes a durable checkpoint if either L0 byte size reached `config.max_l0_bytes` or
    /// `block_number` advanced at least `config.checkpoint_interval_blocks` past the last
    /// durable checkpoint.
    pub fn maybe_flush_for_block(
        &self,
        block_number: u64,
        block_hash: B256,
        state_root: B256,
        static_file_tip: u64,
    ) -> EvmdbResult<Option<CheckpointReceipt>> {
        let l0_bytes = self.inner.store.telemetry().l0_bytes as usize;
        let last_ckpt = self.checkpoint_block();
        let interval = self.inner.config.checkpoint_interval_blocks.max(1);
        let due_by_mem = l0_bytes >= self.inner.config.max_l0_bytes;
        let due_by_blocks = block_number >= last_ckpt.saturating_add(interval);
        if due_by_mem || due_by_blocks {
            let receipt =
                self.flush_checkpoint(block_number, block_hash, state_root, static_file_tip)?;
            return Ok(Some(receipt));
        }
        Ok(None)
    }

    fn register_reader(&self) -> u64 {
        let txnid = self.inner.last_txnid.load(Ordering::Acquire);
        let mut readers = self.inner.active_readers.lock();
        *readers.entry(txnid).or_insert(0) += 1;
        txnid
    }

    fn unregister_reader(&self, txnid: u64) {
        let mut readers = self.inner.active_readers.lock();
        if let Some(count) = readers.get_mut(&txnid) {
            if *count <= 1 {
                readers.remove(&txnid);
            } else {
                *count -= 1;
            }
        }
    }
}

impl Database for EvmdbEnv {
    type TX = EvmdbTx;
    type TXMut = EvmdbTxMut;

    fn tx(&self) -> Result<Self::TX, DatabaseError> {
        let txnid = self.register_reader();
        Ok(EvmdbTx { env: self.clone(), txnid })
    }

    fn tx_mut(&self) -> Result<Self::TXMut, DatabaseError> {
        let permit = WriterPermit::acquire(Arc::clone(&self.inner));
        Ok(EvmdbTxMut {
            env: self.clone(),
            overlay: Arc::new(RwLock::new(TxWriteOverlay::default())),
            _permit: permit,
        })
    }

    fn path(&self) -> PathBuf {
        self.inner.path.clone()
    }

    fn oldest_reader_txnid(&self) -> Option<u64> {
        self.inner.active_readers.lock().keys().next().copied()
    }

    fn last_txnid(&self) -> Option<u64> {
        Some(self.inner.last_txnid.load(Ordering::Acquire))
    }
}

impl DatabaseMetrics for EvmdbEnv {
    fn gauge_metrics(&self) -> Vec<(&'static str, f64, Vec<Label>)> {
        let t = self.telemetry();
        let ckpt = self.checkpoint_block();
        vec![
            ("evmdb_l0_bytes", t.l0_bytes as f64, vec![]),
            ("evmdb_active_slabs", t.active_slabs as f64, vec![]),
            ("evmdb_index_bytes", t.index_bytes as f64, vec![]),
            ("evmdb_checkpoint_block", ckpt as f64, vec![]),
            ("evmdb_write_coalescing_ratio", t.write_coalescing_ratio(), vec![]),
        ]
    }

    fn counter_metrics(&self) -> Vec<(&'static str, u64, Vec<Label>)> {
        let t = self.telemetry();
        vec![
            ("evmdb_cold_reads_total", t.cold_reads, vec![]),
            ("evmdb_cold_read_bytes_total", t.cold_read_bytes, vec![]),
            ("evmdb_l0_hits_total", t.l0_hits, vec![]),
            ("evmdb_total_writes", t.total_writes, vec![]),
            ("evmdb_coalesced_writes", t.coalesced_writes, vec![]),
            ("evmdb_flush_bytes_written", t.flush_bytes_written, vec![]),
            ("evmdb_compaction_bytes_written", t.compaction_bytes_written, vec![]),
            ("evmdb_trie_writes_skipped", self.trie_writes_skipped(), vec![]),
        ]
    }
}

// ================================ Store-backed low-level helpers ================================

type RawPairResult = Result<Option<(Vec<u8>, Vec<u8>)>, DatabaseError>;

fn base_normal_get(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    key: &[u8],
) -> Result<Option<Vec<u8>>, DatabaseError> {
    store.get(disk_tid, key).map_err(map_disk_err)
}

fn base_normal_first_from(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    start: Bound<&[u8]>,
) -> RawPairResult {
    let start_key = match start {
        Bound::Unbounded => Vec::new(),
        Bound::Included(k) => k.to_vec(),
        Bound::Excluded(k) => next_byte_key(k),
    };
    let mut iter = store.scan_range(disk_tid, &start_key, None).map_err(map_disk_err)?;
    match iter.next() {
        Some(res) => res.map(Some).map_err(map_disk_err),
        None => Ok(None),
    }
}

fn base_normal_last_before(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    end: Bound<&[u8]>,
) -> RawPairResult {
    let end_key = match end {
        Bound::Unbounded => None,
        Bound::Excluded(k) => Some(k.to_vec()),
        Bound::Included(k) => Some(next_byte_key(k)),
    };
    let iter = store.scan_range(disk_tid, &[], end_key.as_deref()).map_err(map_disk_err)?;
    let mut last = None;
    for item in iter {
        last = Some(item.map_err(map_disk_err)?);
    }
    Ok(last)
}

fn base_dupsort_contains(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    key: &[u8],
    val: &[u8],
) -> Result<bool, DatabaseError> {
    let composite = encode_dupsort_key(key, val);
    Ok(store.get(disk_tid, &composite).map_err(map_disk_err)?.is_some())
}

fn base_dupsort_first_val(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    key: &[u8],
    start: Bound<&[u8]>,
) -> Result<Option<Vec<u8>>, DatabaseError> {
    let prefix = encode_dupsort_key_prefix(key);
    let end = prefix_exclusive_end(&prefix);
    let start_key = match start {
        Bound::Unbounded => prefix,
        Bound::Included(v) => encode_dupsort_key(key, v),
        Bound::Excluded(v) => next_byte_key(&encode_dupsort_key(key, v)),
    };
    let mut iter =
        store.scan_range(disk_tid, &start_key, end.as_deref()).map_err(map_disk_err)?;
    if let Some(res) = iter.next() {
        let (comp, _) = res.map_err(map_disk_err)?;
        if let Some((dk, dv)) = decode_dupsort_key(&comp)
            && dk.as_slice() == key
        {
            return Ok(Some(dv));
        }
    }
    Ok(None)
}

fn base_dupsort_last_val(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    key: &[u8],
    end: Bound<&[u8]>,
) -> Result<Option<Vec<u8>>, DatabaseError> {
    let prefix = encode_dupsort_key_prefix(key);
    let prefix_end = prefix_exclusive_end(&prefix);
    let scan_end = match end {
        Bound::Unbounded => prefix_end,
        Bound::Excluded(v) => Some(encode_dupsort_key(key, v)),
        Bound::Included(v) => Some(next_byte_key(&encode_dupsort_key(key, v))),
    };
    let iter = store.scan_range(disk_tid, &prefix, scan_end.as_deref()).map_err(map_disk_err)?;
    let mut last = None;
    for item in iter {
        let (comp, _) = item.map_err(map_disk_err)?;
        if let Some((dk, dv)) = decode_dupsort_key(&comp)
            && dk.as_slice() == key
        {
            last = Some(dv);
        }
    }
    Ok(last)
}

fn base_dupsort_first_from_key(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    start: Bound<&[u8]>,
) -> RawPairResult {
    let start_key = match start {
        Bound::Unbounded => Vec::new(),
        Bound::Included(k) => encode_dupsort_key_prefix(k),
        Bound::Excluded(k) => {
            let p = encode_dupsort_key_prefix(k);
            match prefix_exclusive_end(&p) {
                Some(e) => e,
                None => return Ok(None),
            }
        }
    };
    let mut iter = store.scan_range(disk_tid, &start_key, None).map_err(map_disk_err)?;
    if let Some(res) = iter.next() {
        let (comp, _) = res.map_err(map_disk_err)?;
        return Ok(decode_dupsort_key(&comp));
    }
    Ok(None)
}

fn base_dupsort_last_before_key(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    end: Bound<&[u8]>,
) -> RawPairResult {
    let end_key = match end {
        Bound::Unbounded => None,
        Bound::Excluded(k) => Some(encode_dupsort_key_prefix(k)),
        Bound::Included(k) => {
            let p = encode_dupsort_key_prefix(k);
            prefix_exclusive_end(&p)
        }
    };
    let iter = store.scan_range(disk_tid, &[], end_key.as_deref()).map_err(map_disk_err)?;
    let mut last = None;
    for item in iter {
        let (comp, _) = item.map_err(map_disk_err)?;
        if let Some(pair) = decode_dupsort_key(&comp) {
            last = Some(pair);
        }
    }
    Ok(last)
}

fn base_dupsort_next_after(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    key: &[u8],
    val: &[u8],
) -> RawPairResult {
    let start = next_byte_key(&encode_dupsort_key(key, val));
    let mut iter = store.scan_range(disk_tid, &start, None).map_err(map_disk_err)?;
    if let Some(res) = iter.next() {
        let (comp, _) = res.map_err(map_disk_err)?;
        return Ok(decode_dupsort_key(&comp));
    }
    Ok(None)
}

fn base_dupsort_prev_before(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    key: &[u8],
    val: &[u8],
) -> RawPairResult {
    let end = encode_dupsort_key(key, val);
    let iter = store.scan_range(disk_tid, &[], Some(&end)).map_err(map_disk_err)?;
    let mut last = None;
    for item in iter {
        let (comp, _) = item.map_err(map_disk_err)?;
        if let Some(pair) = decode_dupsort_key(&comp) {
            last = Some(pair);
        }
    }
    Ok(last)
}

// ================================ Merged (store + delta) helpers ================================

fn normal_merged_get(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&NormalDelta>,
    key: &[u8],
) -> Result<Option<Vec<u8>>, DatabaseError> {
    if let Some(d) = delta {
        if let Some(ov) = d.writes.get(key) {
            return Ok(ov.clone());
        }
        if d.cleared {
            return Ok(None);
        }
    }
    base_normal_get(store, disk_tid, key)
}

fn normal_merged_first_from(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&NormalDelta>,
    start: Bound<&[u8]>,
) -> RawPairResult {
    let Some(d) = delta else {
        return base_normal_first_from(store, disk_tid, start);
    };
    let delta_cand = d.first_live_from(start);
    if d.cleared {
        return Ok(delta_cand);
    }
    let start_key = match start {
        Bound::Unbounded => Vec::new(),
        Bound::Included(k) => k.to_vec(),
        Bound::Excluded(k) => next_byte_key(k),
    };
    let mut base_cand = None;
    for item in store.scan_range(disk_tid, &start_key, None).map_err(map_disk_err)? {
        let (k, v) = item.map_err(map_disk_err)?;
        if !d.writes.contains_key(&k) {
            base_cand = Some((k, v));
            break;
        }
    }
    Ok(min_pair(base_cand, delta_cand))
}

fn normal_merged_last_before(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&NormalDelta>,
    end: Bound<&[u8]>,
) -> RawPairResult {
    let Some(d) = delta else {
        return base_normal_last_before(store, disk_tid, end);
    };
    let delta_cand = d.last_live_before(end);
    if d.cleared {
        return Ok(delta_cand);
    }
    let end_key = match end {
        Bound::Unbounded => None,
        Bound::Excluded(k) => Some(k.to_vec()),
        Bound::Included(k) => Some(next_byte_key(k)),
    };
    let mut base_cand = None;
    for item in store.scan_range(disk_tid, &[], end_key.as_deref()).map_err(map_disk_err)? {
        let (k, v) = item.map_err(map_disk_err)?;
        if !d.writes.contains_key(&k) {
            base_cand = Some((k, v));
        }
    }
    Ok(max_pair(base_cand, delta_cand))
}

fn dupsort_merged_contains(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&DupSortDelta>,
    key: &[u8],
    val: &[u8],
) -> Result<bool, DatabaseError> {
    if let Some(d) = delta {
        if let Some(m) = d.writes.get(key)
            && let Some(&live) = m.get(val)
        {
            return Ok(live);
        }
        if d.base_key_hidden(key) {
            return Ok(false);
        }
    }
    base_dupsort_contains(store, disk_tid, key, val)
}

fn dupsort_merged_first_val(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&DupSortDelta>,
    key: &[u8],
    start: Bound<&[u8]>,
) -> Result<Option<Vec<u8>>, DatabaseError> {
    let Some(d) = delta else {
        return base_dupsort_first_val(store, disk_tid, key, start);
    };
    let delta_v = d.first_live_val(key, start);
    if d.base_key_hidden(key) {
        return Ok(delta_v);
    }
    let prefix = encode_dupsort_key_prefix(key);
    let end = prefix_exclusive_end(&prefix);
    let start_key = match start {
        Bound::Unbounded => prefix,
        Bound::Included(v) => encode_dupsort_key(key, v),
        Bound::Excluded(v) => next_byte_key(&encode_dupsort_key(key, v)),
    };
    let mut base_v = None;
    for item in store.scan_range(disk_tid, &start_key, end.as_deref()).map_err(map_disk_err)? {
        let (comp, _) = item.map_err(map_disk_err)?;
        if let Some((dk, dv)) = decode_dupsort_key(&comp)
            && dk.as_slice() == key
            && !d.is_overridden(key, &dv)
        {
            base_v = Some(dv);
            break;
        }
    }
    Ok(min_val(base_v, delta_v))
}

fn dupsort_merged_last_val(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&DupSortDelta>,
    key: &[u8],
    end: Bound<&[u8]>,
) -> Result<Option<Vec<u8>>, DatabaseError> {
    let Some(d) = delta else {
        return base_dupsort_last_val(store, disk_tid, key, end);
    };
    let delta_v = d.last_live_val(key, end);
    if d.base_key_hidden(key) {
        return Ok(delta_v);
    }
    let prefix = encode_dupsort_key_prefix(key);
    let prefix_end = prefix_exclusive_end(&prefix);
    let scan_end = match end {
        Bound::Unbounded => prefix_end,
        Bound::Excluded(v) => Some(encode_dupsort_key(key, v)),
        Bound::Included(v) => Some(next_byte_key(&encode_dupsort_key(key, v))),
    };
    let mut base_v = None;
    for item in store.scan_range(disk_tid, &prefix, scan_end.as_deref()).map_err(map_disk_err)? {
        let (comp, _) = item.map_err(map_disk_err)?;
        if let Some((dk, dv)) = decode_dupsort_key(&comp)
            && dk.as_slice() == key
            && !d.is_overridden(key, &dv)
        {
            base_v = Some(dv);
        }
    }
    Ok(max_val(base_v, delta_v))
}

fn dupsort_merged_first_from_key(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&DupSortDelta>,
    start: Bound<&[u8]>,
) -> RawPairResult {
    let Some(d) = delta else {
        return base_dupsort_first_from_key(store, disk_tid, start);
    };
    let delta_cand = d.first_live_from_key(start);
    if d.cleared {
        return Ok(delta_cand);
    }
    let start_key = match start {
        Bound::Unbounded => Vec::new(),
        Bound::Included(k) => encode_dupsort_key_prefix(k),
        Bound::Excluded(k) => {
            let p = encode_dupsort_key_prefix(k);
            match prefix_exclusive_end(&p) {
                Some(e) => e,
                None => return Ok(delta_cand),
            }
        }
    };
    let mut base_cand = None;
    for item in store.scan_range(disk_tid, &start_key, None).map_err(map_disk_err)? {
        let (comp, _) = item.map_err(map_disk_err)?;
        if let Some((dk, dv)) = decode_dupsort_key(&comp)
            && !d.is_overridden(&dk, &dv)
        {
            base_cand = Some((dk, dv));
            break;
        }
    }
    Ok(min_pair(base_cand, delta_cand))
}

fn dupsort_merged_last_before_key(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&DupSortDelta>,
    end: Bound<&[u8]>,
) -> RawPairResult {
    let Some(d) = delta else {
        return base_dupsort_last_before_key(store, disk_tid, end);
    };
    let delta_cand = d.last_live_before_key(end);
    if d.cleared {
        return Ok(delta_cand);
    }
    let end_key = match end {
        Bound::Unbounded => None,
        Bound::Excluded(k) => Some(encode_dupsort_key_prefix(k)),
        Bound::Included(k) => {
            let p = encode_dupsort_key_prefix(k);
            prefix_exclusive_end(&p)
        }
    };
    let mut base_cand = None;
    for item in store.scan_range(disk_tid, &[], end_key.as_deref()).map_err(map_disk_err)? {
        let (comp, _) = item.map_err(map_disk_err)?;
        if let Some((dk, dv)) = decode_dupsort_key(&comp)
            && !d.is_overridden(&dk, &dv)
        {
            base_cand = Some((dk, dv));
        }
    }
    Ok(max_pair(base_cand, delta_cand))
}

fn dupsort_merged_next_after(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&DupSortDelta>,
    key: &[u8],
    val: &[u8],
) -> RawPairResult {
    if let Some(next_v) = dupsort_merged_first_val(store, disk_tid, delta, key, Bound::Excluded(val))? {
        return Ok(Some((key.to_vec(), next_v)));
    }
    dupsort_merged_first_from_key(store, disk_tid, delta, Bound::Excluded(key))
}

fn dupsort_merged_prev_before(
    store: &EvmdbDiskStore,
    disk_tid: u8,
    delta: Option<&DupSortDelta>,
    key: &[u8],
    val: &[u8],
) -> RawPairResult {
    if let Some(prev_v) = dupsort_merged_last_val(store, disk_tid, delta, key, Bound::Excluded(val))? {
        return Ok(Some((key.to_vec(), prev_v)));
    }
    dupsort_merged_last_before_key(store, disk_tid, delta, Bound::Excluded(key))
}

// ================================ Transactions ================================

/// Read-only transaction over [`EvmdbEnv`].
pub struct EvmdbTx {
    env: EvmdbEnv,
    txnid: u64,
}

impl std::fmt::Debug for EvmdbTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmdbTx").field("txnid", &self.txnid).finish()
    }
}

impl Drop for EvmdbTx {
    fn drop(&mut self) {
        self.env.unregister_reader(self.txnid);
    }
}

impl EvmdbTx {
    fn get_decompressed<T: Table>(&self, key: &[u8]) -> Result<Option<T::Value>, DatabaseError> {
        let tid = TableId::for_table::<T>();
        let disk_tid = tid.disk_table_id();
        let raw = if T::DUPSORT {
            base_dupsort_first_val(self.env.store(), disk_tid, key, Bound::Unbounded)?
        } else {
            base_normal_get(self.env.store(), disk_tid, key)?
        };
        if let Some(bytes) = raw {
            return Ok(Some(T::Value::decompress(&bytes)?));
        }
        // Fallback to attached `EvmdbRadixStore` for unified state/bytecode tables so
        // legacy `DbTx::get` callers remain compatible without duplicating data in `evmdb-disk`.
        if let Some(radix) = self.env.radix() && key.len() == 32 {
            let mut k32 = [0u8; 32];
            k32.copy_from_slice(key);
            let h = H256::new(k32);
            if tid == TableId::Standard(Tables::Bytecodes as usize) {
                if let Some(code) = radix.get_code(&h).map_err(map_disk_err)? {
                    let bc = Bytecode::new_raw(Bytes::from(code));
                    let mut buf = Vec::new();
                    bc.compress_to_buf(&mut buf);
                    return Ok(Some(T::Value::decompress(&buf)?));
                }
            } else if tid == TableId::Standard(Tables::HashedAccounts as usize) &&
                let Some(acc) = radix.get_account_hashed(&h).map_err(map_disk_err)?
            {
                let reth_acc = evmdb_account_to_reth(acc);
                let mut buf = Vec::new();
                reth_acc.compress_to_buf(&mut buf);
                return Ok(Some(T::Value::decompress(&buf)?));
            }
        }
        Ok(None)
    }
}

impl DbTx for EvmdbTx {
    type Cursor<T: Table> = EvmdbCursorRO<T>;
    type DupCursor<T: DupSort> = EvmdbCursorRO<T>;

    fn get<T: Table>(&self, key: T::Key) -> Result<Option<T::Value>, DatabaseError> {
        let encoded = key.encode();
        self.get_by_encoded_key::<T>(&encoded)
    }

    fn get_by_encoded_key<T: Table>(
        &self,
        key: &<T::Key as Encode>::Encoded,
    ) -> Result<Option<T::Value>, DatabaseError> {
        self.get_decompressed::<T>(key.as_ref())
    }

    fn commit(self) -> Result<(), DatabaseError> {
        Ok(())
    }

    fn abort(self) {}

    fn cursor_read<T: Table>(&self) -> Result<Self::Cursor<T>, DatabaseError> {
        Ok(EvmdbCursorRO::new(self.env.clone()))
    }

    fn cursor_dup_read<T: DupSort>(&self) -> Result<Self::DupCursor<T>, DatabaseError> {
        Ok(EvmdbCursorRO::new(self.env.clone()))
    }

    fn entries<T: Table>(&self) -> Result<usize, DatabaseError> {
        let disk_tid = TableId::for_table::<T>().disk_table_id();
        let iter = self.env.store().scan_table(disk_tid).map_err(map_disk_err)?;
        let mut count = 0usize;
        for item in iter {
            let _ = item.map_err(map_disk_err)?;
            count += 1;
        }
        Ok(count)
    }

    fn disable_long_read_transaction_safety(&mut self) {}
}

/// Read-write transaction over [`EvmdbEnv`].
pub struct EvmdbTxMut {
    env: EvmdbEnv,
    overlay: Arc<RwLock<TxWriteOverlay>>,
    _permit: WriterPermit,
}

impl std::fmt::Debug for EvmdbTxMut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmdbTxMut").field("path", &self.env.inner.path).finish()
    }
}

impl EvmdbTxMut {
    #[inline]
    fn should_skip_write(&self, id: &TableId) -> bool {
        if self.env.skips_trie_tables() && id.is_trie_table() {
            self.env.inner.trie_writes_skipped.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    fn get_decompressed<T: Table>(&self, key: &[u8]) -> Result<Option<T::Value>, DatabaseError> {
        let id = TableId::for_table::<T>();
        let disk_tid = id.disk_table_id();
        let ov = self.overlay.read();
        let raw = if T::DUPSORT {
            let d = match ov.deltas.get(&id) {
                Some(TableDelta::DupSort(d)) => Some(d),
                _ => None,
            };
            dupsort_merged_first_val(self.env.store(), disk_tid, d, key, Bound::Unbounded)?
        } else {
            let d = match ov.deltas.get(&id) {
                Some(TableDelta::Normal(d)) => Some(d),
                _ => None,
            };
            normal_merged_get(self.env.store(), disk_tid, d, key)?
        };
        drop(ov);
        match raw {
            Some(bytes) => Ok(Some(T::Value::decompress(&bytes)?)),
            None => Ok(None),
        }
    }

    fn apply_overlay_to_store(&self, deltas: BTreeMap<TableId, TableDelta>) -> Result<(), DatabaseError> {
        let store = self.env.store();
        let mut batch: Vec<(u8, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        let mut new_settings: Option<StorageSettings> = None;

        for (id, delta) in deltas {
            let disk_tid = id.disk_table_id();
            match delta {
                TableDelta::Normal(d) => {
                    if d.cleared {
                        for item in store.scan_table(disk_tid).map_err(map_disk_err)? {
                            let (k, _) = item.map_err(map_disk_err)?;
                            if !d.writes.contains_key(&k) {
                                batch.push((disk_tid, k, None));
                            }
                        }
                    }
                    for (k, v) in d.writes {
                        if id.is_metadata_table()
                            && k.as_slice() == metadata_keys::STORAGE_SETTINGS.as_bytes()
                            && let Some(ref bytes) = v
                            && let Ok(parsed) = serde_json::from_slice::<StorageSettings>(bytes)
                        {
                            new_settings = Some(parsed);
                        }
                        batch.push((disk_tid, k, v));
                    }
                }
                TableDelta::DupSort(d) => {
                    if d.cleared {
                        for item in store.scan_table(disk_tid).map_err(map_disk_err)? {
                            let (comp, _) = item.map_err(map_disk_err)?;
                            batch.push((disk_tid, comp, None));
                        }
                    } else {
                        for cleared_key in &d.key_clears {
                            let prefix = encode_dupsort_key_prefix(cleared_key);
                            for item in
                                store.scan_prefix(disk_tid, &prefix).map_err(map_disk_err)?
                            {
                                let (comp, _) = item.map_err(map_disk_err)?;
                                batch.push((disk_tid, comp, None));
                            }
                        }
                    }
                    for (k, vals) in d.writes {
                        for (v, live) in vals {
                            let comp = encode_dupsort_key(&k, &v);
                            if live {
                                batch.push((disk_tid, comp, Some(Vec::new())));
                            } else {
                                batch.push((disk_tid, comp, None));
                            }
                        }
                    }
                }
            }
        }

        if !batch.is_empty() {
            store.put_batch(batch).map_err(map_disk_err)?;
        }
        if let Some(settings) = new_settings {
            self.env.set_storage_settings(settings);
        }
        Ok(())
    }
}

impl DbTx for EvmdbTxMut {
    type Cursor<T: Table> = EvmdbCursorRW<T>;
    type DupCursor<T: DupSort> = EvmdbCursorRW<T>;

    fn get<T: Table>(&self, key: T::Key) -> Result<Option<T::Value>, DatabaseError> {
        let encoded = key.encode();
        self.get_by_encoded_key::<T>(&encoded)
    }

    fn get_by_encoded_key<T: Table>(
        &self,
        key: &<T::Key as Encode>::Encoded,
    ) -> Result<Option<T::Value>, DatabaseError> {
        self.get_decompressed::<T>(key.as_ref())
    }

    fn commit(self) -> Result<(), DatabaseError> {
        let mut ov = self.overlay.write();
        if !ov.dirty || ov.deltas.is_empty() {
            return Ok(());
        }
        let deltas = std::mem::take(&mut ov.deltas);
        drop(ov);

        self.apply_overlay_to_store(deltas)?;
        self.env.inner.last_txnid.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn commit_durable(self) -> Result<(), DatabaseError> {
        let env = self.env.clone();
        self.commit()?;
        env.store().wait_background().map_err(map_disk_err)?;
        Ok(())
    }

    fn abort(self) {}

    fn cursor_read<T: Table>(&self) -> Result<Self::Cursor<T>, DatabaseError> {
        Ok(EvmdbCursorRW::new(self.env.clone(), Arc::clone(&self.overlay)))
    }

    fn cursor_dup_read<T: DupSort>(&self) -> Result<Self::DupCursor<T>, DatabaseError> {
        Ok(EvmdbCursorRW::new(self.env.clone(), Arc::clone(&self.overlay)))
    }

    fn entries<T: Table>(&self) -> Result<usize, DatabaseError> {
        let id = TableId::for_table::<T>();
        let disk_tid = id.disk_table_id();
        let ov = self.overlay.read();
        let store = self.env.store();
        let Some(delta) = ov.deltas.get(&id) else {
            let mut count = 0usize;
            for item in store.scan_table(disk_tid).map_err(map_disk_err)? {
                let _ = item.map_err(map_disk_err)?;
                count += 1;
            }
            return Ok(count);
        };
        let mut count = 0usize;
        match delta {
            TableDelta::Normal(d) => {
                if !d.cleared {
                    for item in store.scan_table(disk_tid).map_err(map_disk_err)? {
                        let (k, _) = item.map_err(map_disk_err)?;
                        if !d.writes.contains_key(&k) {
                            count += 1;
                        }
                    }
                }
                count += d.writes.values().filter(|v| v.is_some()).count();
            }
            TableDelta::DupSort(d) => {
                if !d.cleared {
                    for item in store.scan_table(disk_tid).map_err(map_disk_err)? {
                        let (comp, _) = item.map_err(map_disk_err)?;
                        if let Some((dk, dv)) = decode_dupsort_key(&comp)
                            && !d.is_overridden(&dk, &dv)
                        {
                            count += 1;
                        }
                    }
                }
                for m in d.writes.values() {
                    count += m.values().filter(|&&live| live).count();
                }
            }
        }
        Ok(count)
    }

    fn disable_long_read_transaction_safety(&mut self) {}
}

impl DbTxMut for EvmdbTxMut {
    type CursorMut<T: Table> = EvmdbCursorRW<T>;
    type DupCursorMut<T: DupSort> = EvmdbCursorRW<T>;

    fn put<T: Table>(&self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        let id = TableId::for_table::<T>();
        if self.should_skip_write(&id) {
            return Ok(());
        }
        let k = key.encode().into_vec();
        let mut v = Vec::new();
        value.compress_to_buf(&mut v);
        let mut ov = self.overlay.write();
        match ov.delta_mut(&id, T::DUPSORT) {
            TableDelta::Normal(d) => d.put(k, v),
            TableDelta::DupSort(d) => d.insert(k, v),
        }
        Ok(())
    }

    fn delete<T: Table>(
        &self,
        key: T::Key,
        value: Option<T::Value>,
    ) -> Result<bool, DatabaseError> {
        let id = TableId::for_table::<T>();
        if self.should_skip_write(&id) {
            return Ok(false);
        }
        let disk_tid = id.disk_table_id();
        let k = key.encode().into_vec();
        let mut ov = self.overlay.write();
        let delta = ov.delta_mut(&id, T::DUPSORT);
        match delta {
            TableDelta::Normal(d) => {
                let base_exists =
                    !d.cleared && base_normal_get(self.env.store(), disk_tid, &k)?.is_some();
                Ok(d.delete(base_exists, k))
            }
            TableDelta::DupSort(d) => {
                if let Some(val) = value {
                    let mut v = Vec::new();
                    val.compress_to_buf(&mut v);
                    let existed = dupsort_merged_contains(self.env.store(), disk_tid, Some(d), &k, &v)?;
                    if existed {
                        d.remove_val(&k, &v);
                    }
                    Ok(existed)
                } else {
                    let existed = dupsort_merged_first_val(
                        self.env.store(),
                        disk_tid,
                        Some(d),
                        &k,
                        Bound::Unbounded,
                    )?
                    .is_some();
                    if existed {
                        d.remove_key(&k);
                    }
                    Ok(existed)
                }
            }
        }
    }

    fn clear<T: Table>(&self) -> Result<(), DatabaseError> {
        let id = TableId::for_table::<T>();
        if self.should_skip_write(&id) {
            return Ok(());
        }
        let mut ov = self.overlay.write();
        match ov.delta_mut(&id, T::DUPSORT) {
            TableDelta::Normal(d) => d.clear(),
            TableDelta::DupSort(d) => d.clear(),
        }
        Ok(())
    }

    fn cursor_write<T: Table>(&self) -> Result<Self::CursorMut<T>, DatabaseError> {
        Ok(EvmdbCursorRW::new(self.env.clone(), Arc::clone(&self.overlay)))
    }

    fn cursor_dup_write<T: DupSort>(&self) -> Result<Self::DupCursorMut<T>, DatabaseError> {
        Ok(EvmdbCursorRW::new(self.env.clone(), Arc::clone(&self.overlay)))
    }
}

impl TableImporter for EvmdbTxMut {}

// ================================ Cursors ================================

#[derive(Debug, Clone)]
enum CursorPos {
    Unpositioned,
    At(Vec<u8>, Vec<u8>),
    AfterDelete(Vec<u8>, Vec<u8>),
}

/// Read-only cursor over an `evmdb` table (supports both normal and `DupSort` tables).
pub struct EvmdbCursorRO<T: Table> {
    env: EvmdbEnv,
    disk_tid: u8,
    pos: CursorPos,
    _marker: PhantomData<T>,
}

impl<T: Table> std::fmt::Debug for EvmdbCursorRO<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmdbCursorRO").field("table", &T::NAME).finish()
    }
}

impl<T: Table> EvmdbCursorRO<T> {
    fn new(env: EvmdbEnv) -> Self {
        let disk_tid = TableId::for_table::<T>().disk_table_id();
        Self { env, disk_tid, pos: CursorPos::Unpositioned, _marker: PhantomData }
    }

    #[inline]
    fn set_pos(&mut self, found: Option<(Vec<u8>, Vec<u8>)>) -> PairResult<T> {
        match found {
            Some((k, v)) => {
                let decoded = decode_pair::<T>(&k, &v)?;
                self.pos = CursorPos::At(k, v);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }
}

impl<T: Table> DbCursorRO<T> for EvmdbCursorRO<T> {
    fn first(&mut self) -> PairResult<T> {
        let found = if T::DUPSORT {
            base_dupsort_first_from_key(self.env.store(), self.disk_tid, Bound::Unbounded)?
        } else {
            base_normal_first_from(self.env.store(), self.disk_tid, Bound::Unbounded)?
        };
        self.set_pos(found)
    }

    fn seek_exact(&mut self, key: T::Key) -> PairResult<T> {
        let ek = key.encode();
        let found = if T::DUPSORT {
            base_dupsort_first_val(self.env.store(), self.disk_tid, ek.as_ref(), Bound::Unbounded)?
                .map(|v| (ek.as_ref().to_vec(), v))
        } else {
            base_normal_get(self.env.store(), self.disk_tid, ek.as_ref())?
                .map(|v| (ek.as_ref().to_vec(), v))
        };
        self.set_pos(found)
    }

    fn seek(&mut self, key: T::Key) -> PairResult<T> {
        let ek = key.encode();
        let found = if T::DUPSORT {
            base_dupsort_first_from_key(
                self.env.store(),
                self.disk_tid,
                Bound::Included(ek.as_ref()),
            )?
        } else {
            base_normal_first_from(self.env.store(), self.disk_tid, Bound::Included(ek.as_ref()))?
        };
        self.set_pos(found)
    }

    fn next(&mut self) -> PairResult<T> {
        let found = match &self.pos {
            CursorPos::Unpositioned => {
                if T::DUPSORT {
                    base_dupsort_first_from_key(self.env.store(), self.disk_tid, Bound::Unbounded)?
                } else {
                    base_normal_first_from(self.env.store(), self.disk_tid, Bound::Unbounded)?
                }
            }
            CursorPos::At(k, v) | CursorPos::AfterDelete(k, v) => {
                if T::DUPSORT {
                    base_dupsort_next_after(self.env.store(), self.disk_tid, k, v)?
                } else {
                    base_normal_first_from(self.env.store(), self.disk_tid, Bound::Excluded(k))?
                }
            }
        };
        self.set_pos(found)
    }

    fn prev(&mut self) -> PairResult<T> {
        let found = match &self.pos {
            CursorPos::Unpositioned => {
                if T::DUPSORT {
                    base_dupsort_last_before_key(
                        self.env.store(),
                        self.disk_tid,
                        Bound::Unbounded,
                    )?
                } else {
                    base_normal_last_before(self.env.store(), self.disk_tid, Bound::Unbounded)?
                }
            }
            CursorPos::At(k, v) | CursorPos::AfterDelete(k, v) => {
                if T::DUPSORT {
                    base_dupsort_prev_before(self.env.store(), self.disk_tid, k, v)?
                } else {
                    base_normal_last_before(self.env.store(), self.disk_tid, Bound::Excluded(k))?
                }
            }
        };
        self.set_pos(found)
    }

    fn last(&mut self) -> PairResult<T> {
        let found = if T::DUPSORT {
            base_dupsort_last_before_key(self.env.store(), self.disk_tid, Bound::Unbounded)?
        } else {
            base_normal_last_before(self.env.store(), self.disk_tid, Bound::Unbounded)?
        };
        self.set_pos(found)
    }

    fn current(&mut self) -> PairResult<T> {
        let CursorPos::At(k, v) = &self.pos else {
            return Ok(None);
        };
        let found = if T::DUPSORT {
            base_dupsort_contains(self.env.store(), self.disk_tid, k, v)?
                .then(|| (k.clone(), v.clone()))
        } else {
            base_normal_get(self.env.store(), self.disk_tid, k)?.map(|val| (k.clone(), val))
        };
        match found {
            Some((k, v)) => Ok(Some(decode_pair::<T>(&k, &v)?)),
            None => Ok(None),
        }
    }

    fn walk(&mut self, start_key: Option<T::Key>) -> Result<Walker<'_, T, Self>, DatabaseError> {
        let start = match start_key {
            Some(k) => self.seek(k).transpose(),
            None => self.first().transpose(),
        };
        Ok(Walker::new(self, start))
    }

    fn walk_range(
        &mut self,
        range: impl RangeBounds<T::Key>,
    ) -> Result<RangeWalker<'_, T, Self>, DatabaseError> {
        let start = match range.start_bound().cloned() {
            Bound::Included(key) => self.seek(key),
            Bound::Excluded(_) => unreachable!("Bound::Excluded not supported for start"),
            Bound::Unbounded => self.first(),
        }
        .transpose();
        Ok(RangeWalker::new(self, start, range.end_bound().cloned()))
    }

    fn walk_back(
        &mut self,
        start_key: Option<T::Key>,
    ) -> Result<ReverseWalker<'_, T, Self>, DatabaseError> {
        let start = match start_key {
            Some(k) => self.seek(k),
            None => self.last(),
        }
        .transpose();
        Ok(ReverseWalker::new(self, start))
    }
}

impl<T: DupSort> DbDupCursorRO<T> for EvmdbCursorRO<T> {
    fn prev_dup(&mut self) -> PairResult<T> {
        let (CursorPos::At(k, v) | CursorPos::AfterDelete(k, v)) = &self.pos else {
            return Ok(None);
        };
        let found = base_dupsort_last_val(self.env.store(), self.disk_tid, k, Bound::Excluded(v))?
            .map(|pv| (k.clone(), pv));
        self.set_pos(found)
    }

    fn next_dup(&mut self) -> PairResult<T> {
        let (CursorPos::At(k, v) | CursorPos::AfterDelete(k, v)) = &self.pos else {
            return Ok(None);
        };
        let found = base_dupsort_first_val(self.env.store(), self.disk_tid, k, Bound::Excluded(v))?
            .map(|nv| (k.clone(), nv));
        self.set_pos(found)
    }

    fn last_dup(&mut self) -> ValueOnlyResult<T> {
        let (CursorPos::At(k, _) | CursorPos::AfterDelete(k, _)) = &self.pos else {
            return Ok(None);
        };
        let found = base_dupsort_last_val(self.env.store(), self.disk_tid, k, Bound::Unbounded)?;
        match found {
            Some(v) => {
                let decoded = T::Value::decompress(&v)?;
                self.pos = CursorPos::At(k.clone(), v);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }

    fn next_no_dup(&mut self) -> PairResult<T> {
        let found = match &self.pos {
            CursorPos::Unpositioned => {
                base_dupsort_first_from_key(self.env.store(), self.disk_tid, Bound::Unbounded)?
            }
            CursorPos::At(k, _) | CursorPos::AfterDelete(k, _) => {
                base_dupsort_first_from_key(self.env.store(), self.disk_tid, Bound::Excluded(k))?
            }
        };
        self.set_pos(found)
    }

    fn next_dup_val(&mut self) -> ValueOnlyResult<T> {
        let (CursorPos::At(k, v) | CursorPos::AfterDelete(k, v)) = &self.pos else {
            return Ok(None);
        };
        let found = base_dupsort_first_val(self.env.store(), self.disk_tid, k, Bound::Excluded(v))?;
        match found {
            Some(nv) => {
                let decoded = T::Value::decompress(&nv)?;
                self.pos = CursorPos::At(k.clone(), nv);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }

    fn seek_by_key_subkey(&mut self, key: T::Key, subkey: T::SubKey) -> ValueOnlyResult<T> {
        let ek = key.encode();
        let es = subkey.encode();
        let found = base_dupsort_first_val(
            self.env.store(),
            self.disk_tid,
            ek.as_ref(),
            Bound::Included(es.as_ref()),
        )?;
        match found {
            Some(v) => {
                let decoded = T::Value::decompress(&v)?;
                self.pos = CursorPos::At(ek.as_ref().to_vec(), v);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }

    fn walk_dup(
        &mut self,
        key: Option<T::Key>,
        subkey: Option<T::SubKey>,
    ) -> Result<DupWalker<'_, T, Self>, DatabaseError> {
        let start = match (key, subkey) {
            (Some(k), Some(sk)) => {
                let val = self.seek_by_key_subkey(k.clone(), sk)?;
                val.map(|v| Ok((k, v)))
            }
            (Some(k), None) => self.seek_exact(k).transpose(),
            (None, Some(sk)) => {
                if let Some((first_k, _)) = self.first()? {
                    let val = self.seek_by_key_subkey(first_k.clone(), sk)?;
                    val.map(|v| Ok((first_k, v)))
                } else {
                    None
                }
            }
            (None, None) => self.first().transpose(),
        };
        Ok(DupWalker { cursor: self, start })
    }
}

/// Read-write cursor over an `evmdb` table merging committed store state with uncommitted
/// transaction deltas.
pub struct EvmdbCursorRW<T: Table> {
    env: EvmdbEnv,
    overlay: Arc<RwLock<TxWriteOverlay>>,
    table_id: TableId,
    disk_tid: u8,
    pos: CursorPos,
    _marker: PhantomData<T>,
}

impl<T: Table> std::fmt::Debug for EvmdbCursorRW<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmdbCursorRW").field("table", &T::NAME).finish()
    }
}

impl<T: Table> EvmdbCursorRW<T> {
    fn new(env: EvmdbEnv, overlay: Arc<RwLock<TxWriteOverlay>>) -> Self {
        let table_id = TableId::for_table::<T>();
        let disk_tid = table_id.disk_table_id();
        Self { env, overlay, table_id, disk_tid, pos: CursorPos::Unpositioned, _marker: PhantomData }
    }

    #[inline]
    fn should_skip_write(&self) -> bool {
        if self.env.skips_trie_tables() && self.table_id.is_trie_table() {
            self.env.inner.trie_writes_skipped.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    #[inline]
    fn set_pos(&mut self, found: Option<(Vec<u8>, Vec<u8>)>) -> PairResult<T> {
        match found {
            Some((k, v)) => {
                let decoded = decode_pair::<T>(&k, &v)?;
                self.pos = CursorPos::At(k, v);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }
}

impl<T: Table> DbCursorRO<T> for EvmdbCursorRW<T> {
    fn first(&mut self) -> PairResult<T> {
        let ov = self.overlay.read();
        let found = if T::DUPSORT {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::DupSort(d)) => Some(d),
                _ => None,
            };
            dupsort_merged_first_from_key(self.env.store(), self.disk_tid, d, Bound::Unbounded)?
        } else {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::Normal(d)) => Some(d),
                _ => None,
            };
            normal_merged_first_from(self.env.store(), self.disk_tid, d, Bound::Unbounded)?
        };
        drop(ov);
        self.set_pos(found)
    }

    fn seek_exact(&mut self, key: T::Key) -> PairResult<T> {
        let ek = key.encode();
        let ov = self.overlay.read();
        let found = if T::DUPSORT {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::DupSort(d)) => Some(d),
                _ => None,
            };
            dupsort_merged_first_val(
                self.env.store(),
                self.disk_tid,
                d,
                ek.as_ref(),
                Bound::Unbounded,
            )?
            .map(|v| (ek.as_ref().to_vec(), v))
        } else {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::Normal(d)) => Some(d),
                _ => None,
            };
            normal_merged_get(self.env.store(), self.disk_tid, d, ek.as_ref())?
                .map(|v| (ek.as_ref().to_vec(), v))
        };
        drop(ov);
        self.set_pos(found)
    }

    fn seek(&mut self, key: T::Key) -> PairResult<T> {
        let ek = key.encode();
        let ov = self.overlay.read();
        let found = if T::DUPSORT {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::DupSort(d)) => Some(d),
                _ => None,
            };
            dupsort_merged_first_from_key(
                self.env.store(),
                self.disk_tid,
                d,
                Bound::Included(ek.as_ref()),
            )?
        } else {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::Normal(d)) => Some(d),
                _ => None,
            };
            normal_merged_first_from(
                self.env.store(),
                self.disk_tid,
                d,
                Bound::Included(ek.as_ref()),
            )?
        };
        drop(ov);
        self.set_pos(found)
    }

    fn next(&mut self) -> PairResult<T> {
        let pos = self.pos.clone();
        let ov = self.overlay.read();
        let found = match &pos {
            CursorPos::Unpositioned => {
                if T::DUPSORT {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::DupSort(d)) => Some(d),
                        _ => None,
                    };
                    dupsort_merged_first_from_key(
                        self.env.store(),
                        self.disk_tid,
                        d,
                        Bound::Unbounded,
                    )?
                } else {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::Normal(d)) => Some(d),
                        _ => None,
                    };
                    normal_merged_first_from(self.env.store(), self.disk_tid, d, Bound::Unbounded)?
                }
            }
            CursorPos::At(k, v) | CursorPos::AfterDelete(k, v) => {
                if T::DUPSORT {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::DupSort(d)) => Some(d),
                        _ => None,
                    };
                    dupsort_merged_next_after(self.env.store(), self.disk_tid, d, k, v)?
                } else {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::Normal(d)) => Some(d),
                        _ => None,
                    };
                    normal_merged_first_from(
                        self.env.store(),
                        self.disk_tid,
                        d,
                        Bound::Excluded(k),
                    )?
                }
            }
        };
        drop(ov);
        self.set_pos(found)
    }

    fn prev(&mut self) -> PairResult<T> {
        let pos = self.pos.clone();
        let ov = self.overlay.read();
        let found = match &pos {
            CursorPos::Unpositioned => {
                if T::DUPSORT {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::DupSort(d)) => Some(d),
                        _ => None,
                    };
                    dupsort_merged_last_before_key(
                        self.env.store(),
                        self.disk_tid,
                        d,
                        Bound::Unbounded,
                    )?
                } else {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::Normal(d)) => Some(d),
                        _ => None,
                    };
                    normal_merged_last_before(self.env.store(), self.disk_tid, d, Bound::Unbounded)?
                }
            }
            CursorPos::At(k, v) | CursorPos::AfterDelete(k, v) => {
                if T::DUPSORT {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::DupSort(d)) => Some(d),
                        _ => None,
                    };
                    dupsort_merged_prev_before(self.env.store(), self.disk_tid, d, k, v)?
                } else {
                    let d = match ov.deltas.get(&self.table_id) {
                        Some(TableDelta::Normal(d)) => Some(d),
                        _ => None,
                    };
                    normal_merged_last_before(
                        self.env.store(),
                        self.disk_tid,
                        d,
                        Bound::Excluded(k),
                    )?
                }
            }
        };
        drop(ov);
        self.set_pos(found)
    }

    fn last(&mut self) -> PairResult<T> {
        let ov = self.overlay.read();
        let found = if T::DUPSORT {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::DupSort(d)) => Some(d),
                _ => None,
            };
            dupsort_merged_last_before_key(self.env.store(), self.disk_tid, d, Bound::Unbounded)?
        } else {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::Normal(d)) => Some(d),
                _ => None,
            };
            normal_merged_last_before(self.env.store(), self.disk_tid, d, Bound::Unbounded)?
        };
        drop(ov);
        self.set_pos(found)
    }

    fn current(&mut self) -> PairResult<T> {
        let CursorPos::At(k, v) = &self.pos else {
            return Ok(None);
        };
        let ov = self.overlay.read();
        let found = if T::DUPSORT {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::DupSort(d)) => Some(d),
                _ => None,
            };
            dupsort_merged_contains(self.env.store(), self.disk_tid, d, k, v)?
                .then(|| (k.clone(), v.clone()))
        } else {
            let d = match ov.deltas.get(&self.table_id) {
                Some(TableDelta::Normal(d)) => Some(d),
                _ => None,
            };
            normal_merged_get(self.env.store(), self.disk_tid, d, k)?.map(|val| (k.clone(), val))
        };
        drop(ov);
        match found {
            Some((k, v)) => Ok(Some(decode_pair::<T>(&k, &v)?)),
            None => Ok(None),
        }
    }

    fn walk(&mut self, start_key: Option<T::Key>) -> Result<Walker<'_, T, Self>, DatabaseError> {
        let start = match start_key {
            Some(k) => self.seek(k).transpose(),
            None => self.first().transpose(),
        };
        Ok(Walker::new(self, start))
    }

    fn walk_range(
        &mut self,
        range: impl RangeBounds<T::Key>,
    ) -> Result<RangeWalker<'_, T, Self>, DatabaseError> {
        let start = match range.start_bound().cloned() {
            Bound::Included(key) => self.seek(key),
            Bound::Excluded(_) => unreachable!("Bound::Excluded not supported for start"),
            Bound::Unbounded => self.first(),
        }
        .transpose();
        Ok(RangeWalker::new(self, start, range.end_bound().cloned()))
    }

    fn walk_back(
        &mut self,
        start_key: Option<T::Key>,
    ) -> Result<ReverseWalker<'_, T, Self>, DatabaseError> {
        let start = match start_key {
            Some(k) => self.seek(k),
            None => self.last(),
        }
        .transpose();
        Ok(ReverseWalker::new(self, start))
    }
}

impl<T: DupSort> DbDupCursorRO<T> for EvmdbCursorRW<T> {
    fn prev_dup(&mut self) -> PairResult<T> {
        let (CursorPos::At(k, v) | CursorPos::AfterDelete(k, v)) = self.pos.clone() else {
            return Ok(None);
        };
        let ov = self.overlay.read();
        let d = match ov.deltas.get(&self.table_id) {
            Some(TableDelta::DupSort(d)) => Some(d),
            _ => None,
        };
        let found =
            dupsort_merged_last_val(self.env.store(), self.disk_tid, d, &k, Bound::Excluded(&v))?
                .map(|pv| (k, pv));
        drop(ov);
        self.set_pos(found)
    }

    fn next_dup(&mut self) -> PairResult<T> {
        let (CursorPos::At(k, v) | CursorPos::AfterDelete(k, v)) = self.pos.clone() else {
            return Ok(None);
        };
        let ov = self.overlay.read();
        let d = match ov.deltas.get(&self.table_id) {
            Some(TableDelta::DupSort(d)) => Some(d),
            _ => None,
        };
        let found =
            dupsort_merged_first_val(self.env.store(), self.disk_tid, d, &k, Bound::Excluded(&v))?
                .map(|nv| (k, nv));
        drop(ov);
        self.set_pos(found)
    }

    fn last_dup(&mut self) -> ValueOnlyResult<T> {
        let (CursorPos::At(k, _) | CursorPos::AfterDelete(k, _)) = self.pos.clone() else {
            return Ok(None);
        };
        let ov = self.overlay.read();
        let d = match ov.deltas.get(&self.table_id) {
            Some(TableDelta::DupSort(d)) => Some(d),
            _ => None,
        };
        let found =
            dupsort_merged_last_val(self.env.store(), self.disk_tid, d, &k, Bound::Unbounded)?;
        drop(ov);
        match found {
            Some(v) => {
                let decoded = T::Value::decompress(&v)?;
                self.pos = CursorPos::At(k, v);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }

    fn next_no_dup(&mut self) -> PairResult<T> {
        let pos = self.pos.clone();
        let ov = self.overlay.read();
        let d = match ov.deltas.get(&self.table_id) {
            Some(TableDelta::DupSort(d)) => Some(d),
            _ => None,
        };
        let found = match &pos {
            CursorPos::Unpositioned => {
                dupsort_merged_first_from_key(self.env.store(), self.disk_tid, d, Bound::Unbounded)?
            }
            CursorPos::At(k, _) | CursorPos::AfterDelete(k, _) => {
                dupsort_merged_first_from_key(self.env.store(), self.disk_tid, d, Bound::Excluded(k))?
            }
        };
        drop(ov);
        self.set_pos(found)
    }

    fn next_dup_val(&mut self) -> ValueOnlyResult<T> {
        let (CursorPos::At(k, v) | CursorPos::AfterDelete(k, v)) = self.pos.clone() else {
            return Ok(None);
        };
        let ov = self.overlay.read();
        let d = match ov.deltas.get(&self.table_id) {
            Some(TableDelta::DupSort(d)) => Some(d),
            _ => None,
        };
        let found =
            dupsort_merged_first_val(self.env.store(), self.disk_tid, d, &k, Bound::Excluded(&v))?;
        drop(ov);
        match found {
            Some(nv) => {
                let decoded = T::Value::decompress(&nv)?;
                self.pos = CursorPos::At(k, nv);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }

    fn seek_by_key_subkey(&mut self, key: T::Key, subkey: T::SubKey) -> ValueOnlyResult<T> {
        let ek = key.encode();
        let es = subkey.encode();
        let ov = self.overlay.read();
        let d = match ov.deltas.get(&self.table_id) {
            Some(TableDelta::DupSort(d)) => Some(d),
            _ => None,
        };
        let found = dupsort_merged_first_val(
            self.env.store(),
            self.disk_tid,
            d,
            ek.as_ref(),
            Bound::Included(es.as_ref()),
        )?;
        drop(ov);
        match found {
            Some(v) => {
                let decoded = T::Value::decompress(&v)?;
                self.pos = CursorPos::At(ek.as_ref().to_vec(), v);
                Ok(Some(decoded))
            }
            None => Ok(None),
        }
    }

    fn walk_dup(
        &mut self,
        key: Option<T::Key>,
        subkey: Option<T::SubKey>,
    ) -> Result<DupWalker<'_, T, Self>, DatabaseError> {
        let start = match (key, subkey) {
            (Some(k), Some(sk)) => {
                let val = self.seek_by_key_subkey(k.clone(), sk)?;
                val.map(|v| Ok((k, v)))
            }
            (Some(k), None) => self.seek_exact(k).transpose(),
            (None, Some(sk)) => {
                if let Some((first_k, _)) = self.first()? {
                    let val = self.seek_by_key_subkey(first_k.clone(), sk)?;
                    val.map(|v| Ok((first_k, v)))
                } else {
                    None
                }
            }
            (None, None) => self.first().transpose(),
        };
        Ok(DupWalker { cursor: self, start })
    }
}

impl<T: Table> DbCursorRW<T> for EvmdbCursorRW<T> {
    fn upsert(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        if self.should_skip_write() {
            return Ok(());
        }
        let k = key.encode().into_vec();
        let mut v = Vec::new();
        value.compress_to_buf(&mut v);
        let mut ov = self.overlay.write();
        match ov.delta_mut(&self.table_id, T::DUPSORT) {
            TableDelta::Normal(d) => d.put(k.clone(), v.clone()),
            TableDelta::DupSort(d) => d.insert(k.clone(), v.clone()),
        }
        drop(ov);
        self.pos = CursorPos::At(k, v);
        Ok(())
    }

    fn insert(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        if self.should_skip_write() {
            return Ok(());
        }
        let k = key.encode().into_vec();
        let mut v = Vec::new();
        value.compress_to_buf(&mut v);
        let mut ov = self.overlay.write();
        let delta = ov.delta_mut(&self.table_id, T::DUPSORT);
        match delta {
            TableDelta::Normal(d) => {
                if normal_merged_get(self.env.store(), self.disk_tid, Some(d), &k)?.is_some() {
                    return Err(DatabaseError::Other(format!(
                        "key already exists in table {}",
                        T::NAME
                    )));
                }
                d.put(k.clone(), v.clone());
            }
            TableDelta::DupSort(d) => {
                if dupsort_merged_contains(self.env.store(), self.disk_tid, Some(d), &k, &v)? {
                    return Err(DatabaseError::Other(format!(
                        "duplicate entry already exists in table {}",
                        T::NAME
                    )));
                }
                d.insert(k.clone(), v.clone());
            }
        }
        drop(ov);
        self.pos = CursorPos::At(k, v);
        Ok(())
    }

    fn append(&mut self, key: T::Key, value: &T::Value) -> Result<(), DatabaseError> {
        if self.should_skip_write() {
            return Ok(());
        }
        let k = key.encode().into_vec();
        let mut v = Vec::new();
        value.compress_to_buf(&mut v);
        let mut ov = self.overlay.write();
        let delta = ov.delta_mut(&self.table_id, T::DUPSORT);
        match delta {
            TableDelta::Normal(d) => {
                if let Some((last_k, _)) =
                    normal_merged_last_before(self.env.store(), self.disk_tid, Some(d), Bound::Unbounded)?
                    && k <= last_k
                {
                    return Err(DatabaseError::Other(format!(
                        "append key out of order in table {}",
                        T::NAME
                    )));
                }
                d.put(k.clone(), v.clone());
            }
            TableDelta::DupSort(d) => {
                if let Some((last_k, last_v)) = dupsort_merged_last_before_key(
                    self.env.store(),
                    self.disk_tid,
                    Some(d),
                    Bound::Unbounded,
                )? && (k.as_slice(), v.as_slice()) <= (last_k.as_slice(), last_v.as_slice())
                {
                    return Err(DatabaseError::Other(format!(
                        "append dup entry out of order in table {}",
                        T::NAME
                    )));
                }
                d.insert(k.clone(), v.clone());
            }
        }
        drop(ov);
        self.pos = CursorPos::At(k, v);
        Ok(())
    }

    fn delete_current(&mut self) -> Result<(), DatabaseError> {
        if self.should_skip_write() {
            return Ok(());
        }
        let CursorPos::At(k, v) = self.pos.clone() else {
            return Ok(());
        };
        let mut ov = self.overlay.write();
        let delta = ov.delta_mut(&self.table_id, T::DUPSORT);
        match delta {
            TableDelta::Normal(d) => {
                let base_exists =
                    !d.cleared && base_normal_get(self.env.store(), self.disk_tid, &k)?.is_some();
                d.delete(base_exists, k.clone());
            }
            TableDelta::DupSort(d) => {
                d.remove_val(&k, &v);
            }
        }
        drop(ov);
        self.pos = CursorPos::AfterDelete(k, v);
        Ok(())
    }
}

impl<T: DupSort> DbDupCursorRW<T> for EvmdbCursorRW<T> {
    fn delete_current_duplicates(&mut self) -> Result<(), DatabaseError> {
        if self.should_skip_write() {
            return Ok(());
        }
        let CursorPos::At(k, v) = self.pos.clone() else {
            return Ok(());
        };
        let mut ov = self.overlay.write();
        if let TableDelta::DupSort(d) = ov.delta_mut(&self.table_id, true) {
            d.remove_key(&k);
        }
        drop(ov);
        self.pos = CursorPos::AfterDelete(k, v);
        Ok(())
    }

    fn append_dup(&mut self, key: T::Key, value: T::Value) -> Result<(), DatabaseError> {
        if self.should_skip_write() {
            return Ok(());
        }
        let k = key.encode().into_vec();
        let mut v = Vec::new();
        value.compress_to_buf(&mut v);
        let mut ov = self.overlay.write();
        if let TableDelta::DupSort(d) = ov.delta_mut(&self.table_id, true) {
            if let Some((last_k, last_v)) = dupsort_merged_last_before_key(
                self.env.store(),
                self.disk_tid,
                Some(d),
                Bound::Unbounded,
            )? && (k.as_slice(), v.as_slice()) <= (last_k.as_slice(), last_v.as_slice())
            {
                return Err(DatabaseError::Other(format!(
                    "append_dup entry out of order in table {}",
                    T::NAME
                )));
            }
            d.insert(k.clone(), v.clone());
        }
        drop(ov);
        self.pos = CursorPos::At(k, v);
        Ok(())
    }
}
