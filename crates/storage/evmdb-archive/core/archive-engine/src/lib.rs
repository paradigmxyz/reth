//! Single-writer archive. The selected catalog references the unsealed tx hash
//! suffix; static rows supply the other index replay inputs.
//! Only a successfully synced superblock publishes a generation. If a write
//! fails, discard the staging writer and reopen the underlying IO engine.
use archive_index::HistoryIndex;
pub use archive_index::{
    AccountKey, HistoryConfig, HistoryInfo, IndexFaults, StorageKey, TxHashIndex, TxIndexMode,
    TxReadPlan,
};
use archive_io::{IoEngine, IoStats};
use archive_manifest::ManifestStore;
pub use archive_manifest::{Manifest, ManifestFaults};
use archive_primitives::SegmentKind;
pub use archive_primitives::{Address, B256, BlockNumber, Error, Result, TxNumber};
use archive_static::StaticStore;
pub use archive_static::{AccountChangeEntry, StaticConfig, StaticFaults, StorageChangeEntry};
use std::ops::RangeInclusive;

mod catalog;
mod gather;
mod read;
mod wal;
use catalog::{ACCOUNT, BAL, Catalog, STORAGE, TX};

#[derive(Debug, Clone, Copy)]
pub struct EngineConfig {
    pub static_cfg: StaticConfig,
    pub tx_epoch_capacity: usize,
    /// Applies to new transaction and BAL epochs. ShannonHashFree lookups
    /// are candidates only; callers must verify them against canonical data.
    pub tx_index_mode: TxIndexMode,
    /// Derive a canonical transaction hash from its envelope for block replay.
    /// Required for replay of sealed transactions, not for index recovery.
    /// When set, admission checks that the supplied hashes match.
    pub replay_tx_hash: Option<fn(&[u8]) -> B256>,
    pub bal_epoch_capacity: usize,
    pub acct_history_cfg: HistoryConfig,
    pub stor_history_cfg: HistoryConfig,
    pub auto_flush_indices_on_commit: bool,
}
impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            static_cfg: StaticConfig::default(),
            tx_index_mode: TxIndexMode::CompactTag64,
            replay_tx_hash: None,
            tx_epoch_capacity: 1 << 20,
            bal_epoch_capacity: 1 << 16,
            acct_history_cfg: HistoryConfig::default(),
            stor_history_cfg: HistoryConfig::default(),
            auto_flush_indices_on_commit: false,
        }
    }
}
impl EngineConfig {
    pub fn small_epochs() -> Self {
        let hist = HistoryConfig {
            epoch_capacity: 16,
            max_blocks: 4,
            max_l1_epochs: 3,
            merge_fanin: 2,
        };
        Self {
            static_cfg: StaticConfig {
                blocks_per_epoch: 4,
                rows_per_epoch: 16,
                frame_target_bytes: 1024,
                compression: true,
            },
            tx_index_mode: TxIndexMode::CompactTag64,
            replay_tx_hash: None,
            tx_epoch_capacity: 16,
            bal_epoch_capacity: 4,
            acct_history_cfg: hist,
            stor_history_cfg: hist,
            auto_flush_indices_on_commit: false,
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineFaults {
    pub manifest: ManifestFaults,
    pub static_faults: StaticFaults,
    pub index: IndexFaults,
    pub skip_data_sync_before_manifest: bool,
    pub skip_index_replay_on_recovery: bool,
}
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct TxRecord {
    pub hash: B256,
    pub sender: Address,
    pub tx_bytes: Vec<u8>,
    pub receipt_bytes: Vec<u8>,
}
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct BlockData {
    pub block_number: BlockNumber,
    pub header_bytes: Vec<u8>,
    pub header_hash: B256,
    pub bal_bytes: Option<Vec<u8>>,
    pub bal_hash: Option<B256>,
    pub txs: Vec<TxRecord>,
    pub account_changes: Vec<AccountChangeEntry>,
    pub storage_changes: Vec<StorageChangeEntry>,
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrunePlan {
    /// All floors are exclusive cuts: keep the floor itself.
    pub static_below_block: Option<BlockNumber>,
    pub tx_index_below_tx: Option<TxNumber>,
    pub history_below_block: Option<BlockNumber>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStats {
    /// Selected logical files only; excludes inactive slot catalog and retired epochs.
    pub disk_bytes: u64,
    pub static_disk_bytes: u64,
    pub index_disk_bytes: u64,
    pub locator_ram_bytes: usize,
    pub io_stats: IoStats,
    pub l0_entries: usize,
}
/// Key, requested block, optional pruning floor and visible tip. These
/// tuples are wire-compatible with archive_index::HistoryQuery<20/52>.
pub type HistoryQuery<K> = (K, BlockNumber, Option<BlockNumber>, BlockNumber);
pub type FullTx = (TxNumber, Vec<u8>, Vec<u8>);

#[derive(Debug)]
pub struct HybridArchiveEngine<E: IoEngine> {
    io: E,
    cfg: EngineConfig,
    faults: EngineFaults,
    store: ManifestStore,
    manifest: Manifest,
    statics: StaticStore,
    tx: TxHashIndex,
    bal: TxHashIndex,
    acct: HistoryIndex<20>,
    stor: HistoryIndex<52>,
    catalog: Catalog,
    pending: Vec<String>,
    reclaim_static: bool,
    staging: bool,
}

impl<E: IoEngine> HybridArchiveEngine<E> {
    pub fn open(io: E, cfg: EngineConfig) -> Result<Self> {
        Self::open_with_faults(io, cfg, EngineFaults::default())
    }
    pub fn open_with_faults(mut io: E, cfg: EngineConfig, faults: EngineFaults) -> Result<Self> {
        if cfg.tx_epoch_capacity == 0 || cfg.bal_epoch_capacity == 0 {
            return Err(Error::InvalidConfig("zero hash epoch capacity"));
        }
        let store = ManifestStore::open_or_create(&mut io)?;
        let manifest = store.load_latest(&mut io, faults.manifest)?;
        let mut statics = StaticStore::open(&mut io, &manifest, cfg.static_cfg)?;
        statics.set_faults(faults.static_faults);
        let mut catalog = Catalog::load(&mut io, &manifest)?;
        let prefixes = catalog::PREFIXES;
        let mut tx = TxHashIndex::with_mode(prefixes[TX], cfg.tx_epoch_capacity, cfg.tx_index_mode);
        let mut bal =
            TxHashIndex::with_mode(prefixes[BAL], cfg.bal_epoch_capacity, cfg.tx_index_mode);
        let mut acct = HistoryIndex::with_config(prefixes[ACCOUNT], cfg.acct_history_cfg);
        let mut stor = HistoryIndex::with_config(prefixes[STORAGE], cfg.stor_history_cfg);
        macro_rules! recover {
            ($index:ident,$id:expr) => {
                $index.defer_reclamation = true;
                $index.faults = faults.index;
                let ids = catalog.tables[$id].ids();
                $index.open_and_recover(&mut catalog.view(&mut io), &ids, 1)?;
            };
        }
        recover!(tx, TX);
        recover!(bal, BAL);
        recover!(acct, ACCOUNT);
        recover!(stor, STORAGE);
        let pending = catalog.orphans(&mut io, &store, manifest.generation)?;
        let mut engine = Self {
            io,
            cfg,
            faults,
            store,
            manifest,
            statics,
            tx,
            bal,
            acct,
            stor,
            catalog,
            pending,
            reclaim_static: manifest.generation != 0,
            staging: false,
        };
        if !faults.skip_index_replay_on_recovery {
            engine.replay_indices()?;
        }
        Ok(engine)
    }
    pub fn io(&self) -> &E {
        &self.io
    }
    pub fn io_mut(&mut self) -> &mut E {
        &mut self.io
    }
    pub fn into_io(mut self) -> E {
        let _ = self.tx.close(&mut self.io);
        let _ = self.bal.close(&mut self.io);
        let _ = self.acct.close(&mut self.io);
        let _ = self.stor.close(&mut self.io);
        let _ = self.store.close(&mut self.io);
        self.io
    }
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    pub fn stats_summary(&self) -> EngineStats {
        let m = &self.manifest;
        let static_disk_bytes = m.static_directory_bytes
            + m.header_hashes.committed_bytes
            + m.segments.iter().map(|s| s.committed_bytes).sum::<u64>();
        let index_disk_bytes = self.tx.disk_bytes()
            + self.bal.disk_bytes()
            + self.acct.disk_bytes()
            + self.stor.disk_bytes();
        EngineStats {
            disk_bytes: static_disk_bytes
                + index_disk_bytes
                + self.catalog.disk_bytes()
                + 2 * archive_manifest::SLOT_SIZE as u64,
            static_disk_bytes,
            index_disk_bytes,
            locator_ram_bytes: self.tx.locator_ram_bytes()
                + self.bal.locator_ram_bytes()
                + self.acct.locator_ram_bytes()
                + self.stor.locator_ram_bytes(),
            io_stats: self.io.stats(),
            l0_entries: self.tx.l0_len()
                + self.bal.l0_len()
                + self.acct.l0_len()
                + self.stor.l0_len(),
        }
    }
    fn ready(&self) -> Result<()> {
        if self.staging {
            return Err(Error::InvalidInput("failed archive write; reopen required"));
        }
        Ok(())
    }
    fn begin(&mut self) -> Result<Manifest> {
        self.ready()?;
        self.staging = true;
        Ok(self.manifest)
    }
    fn publish(&mut self, mut m: Manifest, cut: bool) -> Result<()> {
        self.statics.flush(&mut self.io, &mut m)?;
        // epoch_ids includes TXV3 cuts as well as their shared data files.
        let mut retired = self.catalog.select([
            self.tx.epoch_ids(),
            self.bal.epoch_ids(),
            self.acct.epoch_ids(),
            self.stor.epoch_ids(),
        ])?;
        self.catalog.stamp(&mut m);
        m.validate()?;
        let next = m
            .generation
            .checked_add(1)
            .ok_or(Error::InvalidInput("manifest generation exhausted"))?;
        retired.extend(self.catalog.save(
            &mut self.io,
            next,
            self.faults.skip_data_sync_before_manifest,
        )?);
        self.store
            .commit(&mut self.io, &mut m, self.faults.manifest)?;
        self.manifest = m;
        self.staging = false;
        // GC is not a commit barrier. A failed unlink is safe to retry at
        // the next switch or on recovery; don't report a published write as lost.
        if !self.faults.manifest.skip_manifest_sync {
            self.pending
                .retain(|name| self.io.remove_file(name).is_err());
            if self.reclaim_static {
                self.reclaim_static = self.statics.reclaim(&mut self.io, &self.store).is_err();
            }
        }
        self.pending.extend(retired);
        self.reclaim_static |= cut;
        Ok(())
    }
    pub fn commit_blocks(&mut self, blocks: &[BlockData]) -> Result<()> {
        self.ready()?;
        let Some(first) = blocks.first() else {
            return Ok(());
        };
        let mut next = if self.manifest.has_blocks {
            self.manifest.static_tip_block + 1
        } else {
            first.block_number
        };
        for b in blocks {
            if let Some(hash) = self.cfg.replay_tx_hash
                && b.txs.iter().any(|tx| hash(&tx.tx_bytes) != tx.hash)
            {
                return Err(Error::InvalidInput("transaction envelope/hash mismatch"));
            }
            if b.block_number != next {
                return Err(Error::InvalidInput("non-contiguous archive batch"));
            }
            next = next
                .checked_add(1)
                .ok_or(Error::InvalidInput("block number exhausted"))?;
        }
        let mut m = self.begin()?;
        for b in blocks {
            self.append(b)?;
            m.static_tip_block = b.block_number;
            m.has_blocks = true;
        }
        if self.cfg.auto_flush_indices_on_commit {
            self.seal(next)?;
        }
        self.compact()?;
        self.publish(m, false)
    }
    fn compact(&mut self) -> Result<()> {
        let mut io = self.catalog.view(&mut self.io);
        self.acct.compact_if_needed(&mut io)?;
        self.stor.compact_if_needed(&mut io)?;
        Ok(())
    }
    fn seal(&mut self, after: u64) -> Result<()> {
        let mut io = self.catalog.view(&mut self.io);
        self.tx.flush_epoch(&mut io)?;
        self.bal.flush_epoch(&mut io)?;
        self.acct.flush_epoch(&mut io)?;
        self.stor.flush_epoch(&mut io)?;
        self.catalog.tables[TX].sealed = self.catalog.next_tx;
        self.catalog.tx_wal = Vec::new();
        for t in &mut self.catalog.tables[1..] {
            t.sealed = after;
        }
        Ok(())
    }
    pub fn flush_all_indices(&mut self) -> Result<()> {
        let m = self.begin()?;
        self.seal(if m.has_blocks {
            m.static_tip_block + 1
        } else {
            0
        })?;
        self.compact()?;
        self.publish(m, false)
    }
    pub fn set_evmdb_checkpoint(&mut self, checkpoint_block: BlockNumber) -> Result<()> {
        if !self.manifest.has_blocks
            || checkpoint_block > self.manifest.static_tip_block
            || checkpoint_block.saturating_add(1) < self.manifest.segments[0].min_block
        {
            return Err(Error::InvalidInput(
                "checkpoint outside retained static prefix",
            ));
        }
        let mut m = self.begin()?;
        m.evmdb_checkpoint_block = checkpoint_block;
        m.has_evmdb_checkpoint = true;
        self.publish(m, false)
    }
    /// No checkpoint means replay from genesis. Never silently advance the
    /// start past missing (e.g. pruned) blocks: read_replay_blocks fails
    /// closed until a compatible checkpoint is supplied.
    pub fn evmdb_replay_range(&self) -> Option<RangeInclusive<BlockNumber>> {
        self.manifest.replay_range()
    }
    pub fn unwind_to(&mut self, keep_block: BlockNumber) -> Result<()> {
        self.ready()?;
        if !self.manifest.has_blocks
            || keep_block > self.manifest.static_tip_block
            || keep_block < self.manifest.segments[0].min_block
        {
            return Err(Error::InvalidInput("unwind outside retained prefix"));
        }
        if keep_block == self.manifest.static_tip_block {
            return Ok(());
        }
        // keep_block is strictly below the tip, even for empty blocks.
        let next_tx = self.body(keep_block + 1)?.first;
        let mut m = self.begin()?;
        self.statics.unwind_to_block(&mut self.io, keep_block)?;
        let mut io = self.catalog.view(&mut self.io);
        if next_tx == 0 {
            self.tx.prune_below_value(&mut io, u64::MAX)?;
        } else {
            self.tx.unwind_above_value(&mut io, next_tx - 1)?;
        }
        self.bal.unwind_above_value(&mut io, keep_block)?;
        self.acct.unwind_above_block(&mut io, keep_block)?;
        self.stor.unwind_above_block(&mut io, keep_block)?;
        self.catalog.next_tx = next_tx;
        self.seal(keep_block + 1)?;
        m.static_tip_block = keep_block;
        m.evmdb_checkpoint_block = m.evmdb_checkpoint_block.min(keep_block);
        self.publish(m, true)
    }
    pub fn prune_to(&mut self, plan: PrunePlan) -> Result<()> {
        self.ready()?;
        let m = self.manifest;
        if !m.has_blocks
            || plan.static_below_block.is_some_and(|f| {
                f > m.static_tip_block
                    || (m.has_evmdb_checkpoint && f > m.evmdb_checkpoint_block.saturating_add(1))
            })
            || plan
                .history_below_block
                .is_some_and(|f| f > m.static_tip_block + 1)
            || plan
                .tx_index_below_tx
                .is_some_and(|f| f > self.catalog.next_tx)
        {
            return Err(Error::InvalidInput("prune crosses tip or replay range"));
        }
        self.begin()?;
        // The L0 may depend on static rows being removed. Seal the retained
        // portion before publishing the new floor, even for independent cuts.
        if let Some(f) = plan.static_below_block {
            self.statics.prune_below_block(&mut self.io, f)?;
            self.bal
                .prune_below_value(&mut self.catalog.view(&mut self.io), f)?;
        }
        let mut io = self.catalog.view(&mut self.io);
        if let Some(f) = plan.tx_index_below_tx {
            self.tx.prune_below_value(&mut io, f)?;
        }
        // HistoryIndex takes an inclusive last-pruned block.
        if let Some(last) = plan.history_below_block.and_then(|f| f.checked_sub(1)) {
            self.acct.prune_below_block(&mut io, last)?;
            self.stor.prune_below_block(&mut io, last)?;
        }
        self.seal(m.static_tip_block + 1)?;
        self.publish(m, plan.static_below_block.is_some())
    }
}
fn storage_key(address: Address, slot: B256) -> StorageKey {
    let mut key = [0; 52];
    key[..20].copy_from_slice(&address.0);
    key[20..].copy_from_slice(&slot.0);
    key
}
