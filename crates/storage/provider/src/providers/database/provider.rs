use super::SaveBlocksInput;
use crate::{
    changeset_walker::changeset_block_range,
    changesets_utils::StorageRevertsIter,
    providers::{
        database::{chain::ChainStorage, metrics, DatabaseProviderMetrics},
        rocksdb::{
            OwnedRocksReadSnapshot, PendingRocksDBBatches, RocksDBProvider, RocksDBWriteCtx,
            RocksReadSnapshot,
        },
        static_file::{StaticFileWriteCtx, StaticFileWriter},
        NodeTypesForProvider, StaticFileProvider,
    },
    to_range,
    traits::{
        AccountExtReader, BlockSource, ChangeSetReader, ReceiptProvider, StageCheckpointWriter,
    },
    AccountReader, BlockBodyWriter, BlockExecutionWriter, BlockHashReader, BlockNumReader,
    BlockReader, BlockWriter, BundleStateInit, ChainStateBlockReader, ChainStateBlockWriter,
    DBProvider, DbTxProvider, EitherReader, EitherWriter, EitherWriterDestination, HashingWriter,
    HeaderProvider, HeaderSyncGapProvider, HistoryWriter, LatestStateProviderRef,
    OriginalValuesKnown, PersistenceFrontiers, ProviderError, PruneCheckpointReader,
    PruneCheckpointWriter, RawRocksDBBatch, RevertsInit, RocksBatchArg, RocksDBProviderFactory,
    StageCheckpointReader, StateWriter, StaticFileProviderFactory, StatsReader, StorageReader,
    StorageTrieWriter, TransactionVariant, TransactionsProvider, TransactionsProviderExt,
    TrieWriter,
};
use alloy_consensus::{
    transaction::{SignerRecoverable, TransactionMeta, TxHashRef},
    BlockHeader, TxReceipt,
};
use alloy_eips::BlockHashOrNumber;
use alloy_primitives::{
    keccak256,
    map::{hash_map, AddressMap, AddressSet, B256Map, HashMap},
    Address, BlockHash, BlockNumber, StorageKey, StorageValue, TxHash, TxNumber, B256, U256,
};
use itertools::Itertools;
use parking_lot::RwLock;
use reth_chain_state::ExecutedBlock;
use reth_chainspec::{ChainInfo, ChainSpecProvider, EthChainSpec};
use reth_concurrency::sync::rayon::prelude::ParallelSliceMut;
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW},
    database::{Database, ReaderTxnTracker},
    models::{
        sharded_key, storage_sharded_key::StorageShardedKey, AccountBeforeTx, BlockNumberAddress,
        BlockNumberAddressRange, ShardedKey, StorageBeforeTx, StorageSettings,
        StoredBlockBodyIndices,
    },
    table::{Compress, Decompress, Encode, Table},
    tables,
    transaction::{DbTx, DbTxMut},
    BlockNumberList,
};
use reth_execution_types::{
    BlockExecutionOutput, BlockExecutionResult, Chain, ExecutionOutcome,
    RecoveredBlockAndExecutionOutput,
};
use reth_node_types::{BlockTy, BodyTy, HeaderTy, NodeTypes, ReceiptTy, TxTy};
use reth_primitives_traits::{
    Account, Block as _, BlockBody as _, Bytecode, FastInstant as Instant, RecoveredBlock,
    SealedHeader, StorageEntry,
};
use reth_prune_types::{
    PruneCheckpoint, PruneMode, PruneModes, PruneSegment, MINIMUM_UNWIND_SAFE_DISTANCE,
};
use reth_stages_types::{FinishCheckpoint, StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_storage_api::{
    metadata::keys, BlockBodyIndicesProvider, BlockBodyReader, HistoryInfo, HistoryReader,
    MetadataProvider, MetadataWriter, NodePrimitivesProvider, StateProvider, StateWriteConfig,
    StorageChangeSetReader, StoragePath, StorageSettingsCache, WriteStateInput,
};
use reth_storage_errors::provider::{ProviderResult, StaticFileWriterError};
use reth_storage_overlay::OverlayManager;
use reth_trie::{
    bundle_state::{PlainStateReverts, PlainStorageChangeset, PlainStorageRevert, StateChangeset},
    updates::{StorageTrieUpdatesSorted, TrieUpdatesSorted},
    BranchNodeCompact, HashedPostStateSorted, Nibbles, SortedTrieData,
};
use reth_trie_db::{DatabaseStorageTrieCursor, TrieTableAdapter};
use smallvec::SmallVec;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt::Debug,
    ops::{Deref, DerefMut, Range, RangeBounds, RangeInclusive},
    path::PathBuf,
    sync::{Arc, OnceLock},
};
use tracing::{debug, instrument, trace};

/// Hashed storage slices (one per block) for a single address.
type HashedSlices<'a> = SmallVec<[&'a [(B256, U256)]; 4]>;
/// Storage trie update slices (one per block) for a single hashed address.
type TrieSlices<'a> = SmallVec<[&'a [(Nibbles, Option<BranchNodeCompact>)]; 4]>;
/// Changed account and storage history keys captured while writing reverts.
type V1DirectHistory = (Vec<(Address, BlockNumber)>, Vec<((Address, B256), BlockNumber)>);

/// Threshold above which parallel sorting is worth rayon dispatch overhead.
const PAR_SORT_THRESHOLD: usize = 4096;

#[inline]
fn sort_unstable_by_key_adaptive<T: Send, K: Ord>(slice: &mut [T], f: impl Fn(&T) -> K + Sync) {
    if slice.len() >= PAR_SORT_THRESHOLD {
        slice.par_sort_unstable_by_key(f);
    } else {
        slice.sort_unstable_by_key(f);
    }
}

#[inline]
fn sort_by_key_adaptive<T: Send, K: Ord>(slice: &mut [T], f: impl Fn(&T) -> K + Sync) {
    if slice.len() >= PAR_SORT_THRESHOLD {
        slice.par_sort_by_key(f);
    } else {
        slice.sort_by_key(f);
    }
}

/// Downcasts a generic database transaction to the concrete MDBX RW transaction at zero runtime
/// cost (resolved at monomorphization time via `TypeId`).
#[inline]
fn as_mdbx_rw<TX: 'static>(tx: &TX) -> Option<&reth_db::mdbx::tx::Tx<reth_db::mdbx::RW>> {
    (tx as &dyn std::any::Any).downcast_ref::<reth_db::mdbx::tx::Tx<reth_db::mdbx::RW>>()
}

/// Streams (key, &value) in sorted key order from priority-ordered slices (index 0 = highest
/// priority) without cloning K or V.
fn kway_merge_sorted_refs<'a, K, V>(
    slices: impl IntoIterator<Item = &'a [(K, V)]>,
) -> impl Iterator<Item = (&'a K, &'a V)>
where
    K: Ord + 'a,
    V: 'a,
{
    slices
        .into_iter()
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, s)| s.iter().map(move |(k, v)| (i, k, v)))
        .kmerge_by(|(i1, k1, _), (i2, k2, _)| (k1, i1) < (k2, i2))
        .dedup_by(|(_, k1, _), (_, k2, _)| *k1 == *k2)
        .map(|(_, k, v)| (k, v))
}

/// Streams `(key, &value)` in sorted key order from priority-ordered `left_slices`, excluding keys
/// present in `right_slices` unless at least one right value equals the winning left value.
fn kway_merge_disjoint_sorted_refs<'a, K, V>(
    left_slices: impl IntoIterator<Item = &'a [(K, V)]>,
    right_slices: impl IntoIterator<Item = &'a [(K, V)]>,
) -> impl Iterator<Item = (&'a K, &'a V)>
where
    K: Ord + 'a,
    V: PartialEq + 'a,
{
    let mut right_entries = right_slices
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.iter())
        .kmerge_by(|(left_key, _), (right_key, _)| left_key < right_key)
        .peekable();

    left_slices
        .into_iter()
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, s)| s.iter().map(move |(k, v)| (i, k, v)))
        .kmerge_by(|(i1, k1, _), (i2, k2, _)| (k1, i1) < (k2, i2))
        .dedup_by(|(_, k1, _), (_, k2, _)| *k1 == *k2)
        .filter_map(move |(_, key, value)| {
            while let Some((right_key, _)) = right_entries.peek().copied() {
                if right_key >= key {
                    break
                }
                right_entries.next();
            }

            let mut has_mask = false;
            let mut has_equal_mask = false;
            while let Some((right_key, right_value)) = right_entries.peek().copied() {
                if right_key != key {
                    break
                }
                has_mask = true;
                if !has_equal_mask {
                    has_equal_mask = right_value == value;
                }
                right_entries.next();
            }

            if has_mask && !has_equal_mask {
                return None
            }

            Some((key, value))
        })
}

/// Yields `(key, block_numbers_iter)` runs from a sorted `[(K, BlockNumber)]` slice.
struct GroupedHistoryRuns<'a, K> {
    items: &'a [(K, BlockNumber)],
    pos: usize,
}

impl<'a, K: Copy + Eq> GroupedHistoryRuns<'a, K> {
    const fn new(items: &'a [(K, BlockNumber)]) -> Self {
        Self { items, pos: 0 }
    }
}

impl<'a, K: Copy + Eq> Iterator for GroupedHistoryRuns<'a, K> {
    type Item =
        (K, std::iter::Map<std::slice::Iter<'a, (K, BlockNumber)>, fn(&(K, BlockNumber)) -> u64>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.items.len() {
            return None;
        }
        let start = self.pos;
        let key = self.items[start].0;
        let mut end = start + 1;
        while end < self.items.len() && self.items[end].0 == key {
            end += 1;
        }
        self.pos = end;
        const fn get_block<K>(item: &(K, BlockNumber)) -> u64 {
            item.1
        }
        Some((key, self.items[start..end].iter().map(get_block as fn(&(K, BlockNumber)) -> u64)))
    }
}

/// Determines the commit order for database operations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CommitOrder {
    /// Normal commit order: static files first, then `RocksDB`, then MDBX.
    #[default]
    Normal,
    /// Unwind commit order: MDBX first, then `RocksDB`, then static files.
    /// Used for unwind operations to allow recovery by truncating static files on restart.
    Unwind,
}

impl CommitOrder {
    /// Returns true if this is unwind commit order.
    pub const fn is_unwind(&self) -> bool {
        matches!(self, Self::Unwind)
    }
}

/// A [`DatabaseProvider`] that holds a read-only database transaction.
pub type DatabaseProviderRO<DB, N> = DatabaseProvider<<DB as Database>::TX, N>;

/// A [`DatabaseProvider`] that holds a read-write database transaction.
///
/// Ideally this would be an alias type. However, there's some weird compiler error (<https://github.com/rust-lang/rust/issues/102211>), that forces us to wrap this in a struct instead.
/// Once that issue is solved, we can probably revert back to being an alias type.
#[derive(Debug)]
pub struct DatabaseProviderRW<DB: Database, N: NodeTypes>(
    pub DatabaseProvider<<DB as Database>::TXMut, N>,
);

impl<DB: Database, N: NodeTypes> Deref for DatabaseProviderRW<DB, N> {
    type Target = DatabaseProvider<<DB as Database>::TXMut, N>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<DB: Database, N: NodeTypes> DerefMut for DatabaseProviderRW<DB, N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<DB: Database, N: NodeTypes> AsRef<DatabaseProvider<<DB as Database>::TXMut, N>>
    for DatabaseProviderRW<DB, N>
{
    fn as_ref(&self) -> &DatabaseProvider<<DB as Database>::TXMut, N> {
        &self.0
    }
}

impl<DB: Database, N: NodeTypes> DatabaseProviderRW<DB, N> {
    /// Commit database transaction and static file if it exists.
    pub fn commit(self) -> ProviderResult<()> {
        self.0.commit()
    }

    /// Consume `DbTx` or `DbTxMut`.
    pub fn into_tx(self) -> <DB as Database>::TXMut {
        self.0.into_tx()
    }

    /// Override the minimum pruning distance for testing purposes.
    #[cfg(any(test, feature = "test-utils"))]
    pub const fn with_minimum_pruning_distance(mut self, distance: u64) -> Self {
        self.0.minimum_pruning_distance = distance;
        self
    }
}

impl<DB: Database, N: NodeTypes> From<DatabaseProviderRW<DB, N>>
    for DatabaseProvider<<DB as Database>::TXMut, N>
{
    fn from(provider: DatabaseProviderRW<DB, N>) -> Self {
        provider.0
    }
}

/// Mode for [`DatabaseProvider::save_blocks_inner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveBlocksMode {
    /// Full mode: write block structure + receipts + state + trie.
    /// Used by engine/production code.
    Full,
    /// Blocks only: write block structure (headers, txs, senders, indices).
    /// Receipts/state/trie are skipped - they may come later via separate calls.
    /// Used by `insert_block`.
    BlocksOnly,
}

impl SaveBlocksMode {
    /// Returns `true` if this is [`SaveBlocksMode::Full`].
    const fn with_state(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// A provider struct that fetches data from the database.
/// Wrapper around [`DbTx`] and [`DbTxMut`]. Example: [`HeaderProvider`] [`BlockHashReader`]
pub struct DatabaseProvider<TX, N: NodeTypes> {
    /// Database transaction.
    tx: TX,
    /// Chain spec
    chain_spec: Arc<N::ChainSpec>,
    /// Static File provider
    static_file_provider: StaticFileProvider<N::Primitives>,
    /// Pruning configuration
    prune_modes: PruneModes,
    /// Node storage handler.
    storage: Arc<N::Storage>,
    /// Storage configuration settings for this node
    storage_settings: Arc<RwLock<StorageSettings>>,
    /// `RocksDB` provider
    rocksdb_provider: RocksDBProvider,
    /// `RocksDB` snapshot shared by all history lookups made through this provider.
    ///
    /// It lives as long as the provider, next to the MDBX read transaction, and pins the
    /// `RocksDB` versions its cached iterators were created on for that long; see
    /// [`Self::history_rocksdb_snapshot`].
    rocksdb_history_snapshot: OnceLock<Option<OwnedRocksReadSnapshot>>,
    /// Manager for state trie overlays and cached changesets.
    overlay_manager: OverlayManager<N::Primitives>,
    /// Task runtime for spawning parallel I/O work.
    runtime: reth_tasks::Runtime,
    /// Path to the database directory.
    db_path: PathBuf,
    /// Pending `RocksDB` batches to be committed at provider commit time.
    pending_rocksdb_batches: PendingRocksDBBatches,
    /// Commit order for database operations.
    commit_order: CommitOrder,
    /// Minimum distance from tip required for pruning
    minimum_pruning_distance: u64,
    /// Database provider metrics
    metrics: Arc<DatabaseProviderMetrics>,
    /// Database handle used to inspect active MDBX readers during unwind commits.
    reader_txn_tracker: Option<Arc<dyn ReaderTxnTracker>>,
}

impl<TX: Debug, N: NodeTypes> Debug for DatabaseProvider<TX, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("DatabaseProvider");
        s.field("tx", &self.tx)
            .field("chain_spec", &self.chain_spec)
            .field("static_file_provider", &self.static_file_provider)
            .field("prune_modes", &self.prune_modes)
            .field("storage", &self.storage)
            .field("storage_settings", &self.storage_settings)
            .field("rocksdb_provider", &self.rocksdb_provider)
            .field("overlay_manager", &self.overlay_manager)
            .field("runtime", &self.runtime)
            .field("pending_rocksdb_batches", &"<pending batches>")
            .field("commit_order", &self.commit_order)
            .field("minimum_pruning_distance", &self.minimum_pruning_distance)
            .field("reader_txn_tracker", &"<reader txn tracker>")
            .finish()
    }
}

impl<TX, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Returns reference to prune modes.
    pub const fn prune_modes_ref(&self) -> &PruneModes {
        &self.prune_modes
    }

    /// Sets the minimum pruning distance.
    pub const fn with_minimum_pruning_distance(mut self, distance: u64) -> Self {
        self.minimum_pruning_distance = distance;
        self
    }

    /// Attaches reader tracking so unwind commits can wait on active readers.
    pub(crate) fn with_reader_txn_tracker<T>(mut self, reader_txn_tracker: T) -> Self
    where
        T: ReaderTxnTracker + 'static,
    {
        self.reader_txn_tracker = Some(Arc::new(reader_txn_tracker));
        self
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Commits unwind writes in MDBX -> `RocksDB` -> static-file order.
    ///
    /// This keeps MDBX as the first durable step so an interrupted unwind can be recovered by
    /// truncating static files from checkpoints on the next startup. The MDBX commit is synced in
    /// every sync mode, so power loss can't roll it back above the truncated static files.
    ///
    /// This waits after the MDBX commit so readers holding older MDBX-visible views cannot overlap
    /// later cross-store unwind steps. If the wait fails because MDBX stopped answering queries,
    /// the later steps are skipped and the same startup recovery applies.
    ///
    /// Historical `storage_v2` reads ignore `RocksDB` history entries above their MDBX-visible tip,
    /// so no additional post-`RocksDB` wait is needed before static-file commit.
    fn commit_unwind(self) -> ProviderResult<()> {
        let storage_v2 = self.cached_storage_settings().storage_v2;
        let reader_txn_tracker = self.reader_txn_tracker.clone();
        self.tx.commit_durable()?;

        if let Some(reader_txn_tracker) = reader_txn_tracker.as_ref() {
            reader_txn_tracker.wait_for_pre_commit_readers()?;
        }

        if storage_v2 {
            let batches = std::mem::take(&mut *self.pending_rocksdb_batches.lock());
            for batch in batches {
                self.rocksdb_provider.commit_batch(batch)?;
            }
        }

        self.static_file_provider.commit()?;
        Ok(())
    }

    /// State provider for latest state
    pub fn latest<'a>(&'a self) -> Box<dyn StateProvider + 'a> {
        trace!(target: "providers::db", "Returning latest state provider");
        Box::new(LatestStateProviderRef::new(self))
    }

    #[cfg(feature = "test-utils")]
    /// Sets the prune modes for provider.
    pub fn set_prune_modes(&mut self, prune_modes: PruneModes) {
        self.prune_modes = prune_modes;
    }
}

impl<TX, N: NodeTypes> NodePrimitivesProvider for DatabaseProvider<TX, N> {
    type Primitives = N::Primitives;
}

impl<TX, N: NodeTypes> StaticFileProviderFactory for DatabaseProvider<TX, N> {
    /// Returns a static file provider
    fn static_file_provider(&self) -> StaticFileProvider<Self::Primitives> {
        self.static_file_provider.clone()
    }

    fn get_static_file_writer(
        &self,
        block: BlockNumber,
        segment: StaticFileSegment,
    ) -> ProviderResult<crate::providers::StaticFileProviderRWRefMut<'_, Self::Primitives>> {
        self.static_file_provider.get_writer(block, segment)
    }
}

impl<TX, N: NodeTypes> RocksDBProviderFactory for DatabaseProvider<TX, N> {
    /// Returns the `RocksDB` provider.
    fn rocksdb_provider(&self) -> RocksDBProvider {
        self.rocksdb_provider.clone()
    }

    fn set_pending_rocksdb_batch(&self, batch: rocksdb::WriteBatchWithTransaction<true>) {
        self.pending_rocksdb_batches.lock().push(batch);
    }

    fn commit_pending_rocksdb_batches(&self) -> ProviderResult<()> {
        let batches = std::mem::take(&mut *self.pending_rocksdb_batches.lock());
        for batch in batches {
            self.rocksdb_provider.commit_batch(batch)?;
        }
        Ok(())
    }
}

impl<TX: Debug + Send, N: NodeTypes<ChainSpec: EthChainSpec + 'static>> ChainSpecProvider
    for DatabaseProvider<TX, N>
{
    type ChainSpec = N::ChainSpec;

    fn chain_spec(&self) -> Arc<Self::ChainSpec> {
        self.chain_spec.clone()
    }
}

impl<TX: DbTxMut, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Creates a provider with an inner read-write transaction.
    #[expect(clippy::too_many_arguments)]
    fn new_rw_inner(
        tx: TX,
        chain_spec: Arc<N::ChainSpec>,
        static_file_provider: StaticFileProvider<N::Primitives>,
        prune_modes: PruneModes,
        storage: Arc<N::Storage>,
        storage_settings: Arc<RwLock<StorageSettings>>,
        rocksdb_provider: RocksDBProvider,
        overlay_manager: OverlayManager<N::Primitives>,
        runtime: reth_tasks::Runtime,
        db_path: PathBuf,
        commit_order: CommitOrder,
        metrics: Arc<DatabaseProviderMetrics>,
    ) -> Self {
        Self {
            tx,
            chain_spec,
            static_file_provider,
            prune_modes,
            storage,
            storage_settings,
            rocksdb_provider,
            overlay_manager,
            runtime,
            db_path,
            rocksdb_history_snapshot: OnceLock::new(),
            pending_rocksdb_batches: Default::default(),
            commit_order,
            minimum_pruning_distance: MINIMUM_UNWIND_SAFE_DISTANCE,
            metrics,
            reader_txn_tracker: None,
        }
    }

    /// Creates a provider with an inner read-write transaction using normal commit order.
    #[expect(clippy::too_many_arguments)]
    pub fn new_rw(
        tx: TX,
        chain_spec: Arc<N::ChainSpec>,
        static_file_provider: StaticFileProvider<N::Primitives>,
        prune_modes: PruneModes,
        storage: Arc<N::Storage>,
        storage_settings: Arc<RwLock<StorageSettings>>,
        rocksdb_provider: RocksDBProvider,
        overlay_manager: OverlayManager<N::Primitives>,
        runtime: reth_tasks::Runtime,
        db_path: PathBuf,
        metrics: Arc<DatabaseProviderMetrics>,
    ) -> Self {
        Self::new_rw_inner(
            tx,
            chain_spec,
            static_file_provider,
            prune_modes,
            storage,
            storage_settings,
            rocksdb_provider,
            overlay_manager,
            runtime,
            db_path,
            CommitOrder::Normal,
            metrics,
        )
    }

    /// Creates a provider with an inner read-write transaction using unwind commit order.
    #[expect(clippy::too_many_arguments)]
    pub fn new_unwind_rw(
        tx: TX,
        chain_spec: Arc<N::ChainSpec>,
        static_file_provider: StaticFileProvider<N::Primitives>,
        prune_modes: PruneModes,
        storage: Arc<N::Storage>,
        storage_settings: Arc<RwLock<StorageSettings>>,
        rocksdb_provider: RocksDBProvider,
        overlay_manager: OverlayManager<N::Primitives>,
        runtime: reth_tasks::Runtime,
        db_path: PathBuf,
        metrics: Arc<DatabaseProviderMetrics>,
    ) -> Self {
        Self::new_rw_inner(
            tx,
            chain_spec,
            static_file_provider,
            prune_modes,
            storage,
            storage_settings,
            rocksdb_provider,
            overlay_manager,
            runtime,
            db_path,
            CommitOrder::Unwind,
            metrics,
        )
    }
}

impl<TX, N: NodeTypes> AsRef<Self> for DatabaseProvider<TX, N> {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl<TX: DbTx + DbTxMut + 'static, N: NodeTypesForProvider> DatabaseProvider<TX, N> {
    /// Executes a closure with a `RocksDB` batch, automatically registering it for commit.
    ///
    /// This helper encapsulates all the cfg-gated `RocksDB` batch handling.
    pub fn with_rocksdb_batch<F, R>(&self, f: F) -> ProviderResult<R>
    where
        F: FnOnce(RocksBatchArg<'_>) -> ProviderResult<(R, Option<RawRocksDBBatch>)>,
    {
        let rocksdb = self.rocksdb_provider();
        let rocksdb_batch = rocksdb.batch();

        let (result, raw_batch) = f(rocksdb_batch)?;

        if let Some(batch) = raw_batch {
            self.set_pending_rocksdb_batch(batch);
        }
        let _ = raw_batch; // silence unused warning when rocksdb feature is disabled

        Ok(result)
    }

    /// Creates the context for static file writes.
    fn static_file_write_ctx(
        &self,
        save_mode: SaveBlocksMode,
        first_block: BlockNumber,
        last_block: BlockNumber,
    ) -> ProviderResult<StaticFileWriteCtx> {
        let tip = self.last_block_number()?.max(last_block);
        Ok(StaticFileWriteCtx {
            write_senders: EitherWriterDestination::senders(self).is_static_file() &&
                self.prune_modes.sender_recovery.is_none_or(|m| !m.is_full()),
            write_receipts: save_mode.with_state() &&
                EitherWriter::receipts_destination(self).is_static_file(),
            write_account_changesets: save_mode.with_state() &&
                EitherWriterDestination::account_changesets(self).is_static_file(),
            write_storage_changesets: save_mode.with_state() &&
                EitherWriterDestination::storage_changesets(self).is_static_file(),
            tip,
            receipts_prune_mode: self.prune_modes.receipts,
            // Receipts are prunable if no receipts exist in SF yet and within pruning distance
            receipts_prunable: self
                .static_file_provider
                .get_highest_static_file_tx(StaticFileSegment::Receipts)
                .is_none() &&
                PruneMode::Distance(self.minimum_pruning_distance)
                    .should_prune(first_block, tip),
        })
    }

    /// Creates the context for `RocksDB` writes.
    fn rocksdb_write_ctx(&self, first_block: BlockNumber) -> RocksDBWriteCtx {
        RocksDBWriteCtx {
            first_block_number: first_block,
            prune_tx_lookup: self.prune_modes.transaction_lookup,
            storage_settings: self.cached_storage_settings(),
            pending_batches: self.pending_rocksdb_batches.clone(),
        }
    }

    /// Advances the independent persistence frontiers described by [`SaveBlocksInput`].
    ///
    /// Ordinary block data and hashed-state/trie updates advance independently according to the
    /// ranges derived by the input.
    #[instrument(level = "debug", target = "providers::db", skip_all, fields(block_count = input.persist_rest_blocks().len()))]
    pub fn save_blocks(&self, input: &SaveBlocksInput<N::Primitives>) -> ProviderResult<()> {
        let (db_tip, partial_state_trie) = self
            .get_stage_checkpoint(StageId::Finish)?
            .map(|checkpoint| {
                let partial_state_trie = checkpoint
                    .finish_stage_checkpoint()
                    .and_then(|finish| finish.partial_state_trie())
                    .unwrap_or(checkpoint.block_number);
                (checkpoint.block_number, partial_state_trie)
            })
            .unwrap_or_default();

        if db_tip != input.prev_db_tip() || partial_state_trie != input.prev_partial_state_trie() {
            return Err(ProviderError::other(std::io::Error::other(format!(
                "persistence frontiers do not match Finish checkpoint: expected database/state-trie tips #{}/{}, got #{}/{}",
                input.prev_db_tip(),
                input.prev_partial_state_trie(),
                db_tip,
                partial_state_trie,
            ))))
        }

        self.save_blocks_inner(
            input.persist_rest_blocks(),
            input.state_trie_blocks(),
            input.state_trie_masking_blocks(),
            (input.new_partial_state_trie() < input.new_db_tip())
                .then_some(input.new_partial_state_trie()),
            SaveBlocksMode::Full,
        )
    }

    fn save_blocks_inner(
        &self,
        blocks: &[ExecutedBlock<N::Primitives>],
        state_trie_blocks: &[ExecutedBlock<N::Primitives>],
        state_trie_masking_blocks: &[ExecutedBlock<N::Primitives>],
        partial_state_trie: Option<BlockNumber>,
        save_mode: SaveBlocksMode,
    ) -> ProviderResult<()> {
        let total_start = Instant::now();
        let block_count = blocks.len() as u64;
        // With no new block data, the masking suffix still ends at the database tip. If the
        // masking suffix is empty, the state/trie range ends there instead.
        let last_block_number = blocks
            .last()
            .or_else(|| state_trie_masking_blocks.last())
            .or_else(|| state_trie_blocks.last())
            .expect("at least one persistence range must be non-empty")
            .recovered_block()
            .number();
        let first_number = blocks.first().map(|block| block.recovered_block().number());

        debug!(target: "providers::db", block_count, "Writing blocks and execution data to storage");

        // Compute tx_nums upfront (both threads need these)
        let mut tx_nums: SmallVec<[TxNumber; 4]> = SmallVec::with_capacity(blocks.len());
        if !blocks.is_empty() {
            let first_tx_num = self
                .tx
                .cursor_read::<tables::TransactionBlocks>()?
                .last()?
                .map(|(n, _)| n + 1)
                .unwrap_or_default();
            let mut current = first_tx_num;
            for block in blocks {
                tx_nums.push(current);
                current += block.recovered_block().body().transaction_count() as u64;
            }
        }

        let mut timings =
            metrics::SaveBlocksTimings { batch_size: block_count, ..Default::default() };

        // avoid capturing &self.tx in scope below.
        let sf_provider = &self.static_file_provider;
        let rocksdb_provider = &self.rocksdb_provider;
        let sf_ctx = first_number
            .map(|first_number| {
                self.static_file_write_ctx(save_mode, first_number, last_block_number)
            })
            .transpose()?;
        let rocksdb_ctx = first_number.map(|first_number| self.rocksdb_write_ctx(first_number));
        let rocksdb_enabled =
            rocksdb_ctx.as_ref().is_some_and(|ctx| ctx.storage_settings.storage_v2);

        let mut sf_result = None;
        let mut rocksdb_result = None;

        // Write to all backends in parallel.
        let runtime = &self.runtime;
        // Propagate tracing context into rayon-spawned threads so that static file
        // and RocksDB write spans appear as children of save_blocks in traces.
        let span = tracing::Span::current();
        runtime.storage_pool().in_place_scope(|s| {
            // SF writes
            if sf_ctx.is_some() {
                s.spawn(|_| {
                    let _guard = span.enter();
                    let start = Instant::now();
                    let sf_ctx =
                        sf_ctx.expect("static file context exists when blocks are persisted");
                    sf_result = Some(
                        sf_provider
                            .write_blocks_data(blocks, &tx_nums, sf_ctx, runtime)
                            .map(|()| start.elapsed()),
                    );
                });
            }

            // RocksDB writes
            if rocksdb_enabled {
                s.spawn(|_| {
                    let _guard = span.enter();
                    let start = Instant::now();
                    let rocksdb_ctx =
                        rocksdb_ctx.clone().expect("RocksDB context exists when enabled");
                    rocksdb_result = Some(
                        rocksdb_provider
                            .write_blocks_data(blocks, &tx_nums, rocksdb_ctx, runtime)
                            .map(|()| start.elapsed()),
                    );
                });
            }

            // MDBX writes
            let mdbx_start = Instant::now();

            // Collect all transaction hashes across all blocks, sort them, and write in batch
            if !blocks.is_empty() &&
                !self.cached_storage_settings().storage_v2 &&
                self.prune_modes.transaction_lookup.is_none_or(|m| !m.is_full())
            {
                let start = Instant::now();
                let total_tx_count: usize =
                    blocks.iter().map(|b| b.recovered_block().body().transaction_count()).sum();
                let mut all_tx_hashes = Vec::with_capacity(total_tx_count);
                for (i, block) in blocks.iter().enumerate() {
                    let recovered_block = block.recovered_block();
                    for (tx_num, transaction) in
                        (tx_nums[i]..).zip(recovered_block.body().transactions_iter())
                    {
                        all_tx_hashes.push((*transaction.tx_hash(), tx_num));
                    }
                }

                // Sort by hash for optimal MDBX insertion performance
                all_tx_hashes.sort_unstable_by_key(|(hash, _)| *hash);

                // Write all transaction hash numbers in a single batch
                self.with_rocksdb_batch(|batch| {
                    let mut tx_hash_writer =
                        EitherWriter::new_transaction_hash_numbers(self, batch)?;
                    tx_hash_writer.put_transaction_hash_numbers_batch(all_tx_hashes, false)?;
                    let raw_batch = tx_hash_writer.into_raw_rocksdb_batch();
                    Ok(((), raw_batch))
                })?;
                self.metrics.record_duration(
                    metrics::Action::InsertTransactionHashNumbers,
                    start.elapsed(),
                );
            }

            // Batch MDBX-only block metadata writes across all blocks to reuse cursors.
            if !blocks.is_empty() {
                let start = Instant::now();
                self.insert_blocks_mdbx_only_batch(blocks, &tx_nums)?;
                timings.insert_block += start.elapsed();
            }

            // Write per-block state and changesets (reusing cursors across blocks).
            // In legacy v1 mode, also capture changed account/storage keys directly while writing
            // reverts so update_history_indices avoids re-reading MDBX changeset tables.
            let mut v1_direct_history: Option<V1DirectHistory> = None;

            if !blocks.is_empty() && save_mode.with_state() {
                let sf_ctx = sf_ctx.expect("static file context exists when blocks are persisted");
                let state_config = StateWriteConfig {
                    write_receipts: !sf_ctx.write_receipts,
                    write_account_changesets: !sf_ctx.write_account_changesets,
                    write_storage_changesets: !sf_ctx.write_storage_changesets,
                };
                let storage_settings = self.cached_storage_settings();

                let start = Instant::now();
                if storage_settings.use_hashed_state() &&
                    !state_config.write_receipts &&
                    !state_config.write_account_changesets &&
                    !state_config.write_storage_changesets
                {
                    // Storage v2 fast path: only new bytecodes need MDBX writes.
                    if blocks.iter().any(|b| !b.execution_outcome().state.contracts.is_empty()) {
                        let mut owned_contracts = Vec::new();
                        for block in blocks {
                            for (h, b) in &block.execution_outcome().state.contracts {
                                owned_contracts.push((*h, Bytecode(b.clone())));
                            }
                        }
                        if owned_contracts.len() > 1 {
                            sort_unstable_by_key_adaptive(&mut owned_contracts, |(h, _)| *h);
                        }
                        self.write_bytecodes(owned_contracts)?;
                    }
                } else if !storage_settings.storage_v2 &&
                    !storage_settings.use_hashed_state() &&
                    state_config.write_account_changesets &&
                    state_config.write_storage_changesets &&
                    !state_config.write_receipts
                {
                    // Legacy v1 fast path: reuse cursors across all blocks and record history keys
                    // directly from the written reverts.
                    v1_direct_history = Some(self.write_v1_blocks_state_batch(blocks)?);
                } else {
                    for block in blocks {
                        self.write_state(
                            WriteStateInput::Single {
                                outcome: block.execution_outcome(),
                                block: block.recovered_block().number(),
                            },
                            OriginalValuesKnown::No,
                            state_config,
                        )?;
                    }
                }
                timings.write_state += start.elapsed();
            }

            // Write all hashed state and trie updates in single batches directly by reference,
            // avoiding intermediate cloned HashedPostStateSorted / TrieUpdatesSorted allocations.
            if save_mode.with_state() && !state_trie_blocks.is_empty() {
                let start = Instant::now();
                self.write_hashed_state_batch(state_trie_blocks, state_trie_masking_blocks)?;
                timings.write_hashed_state += start.elapsed();

                let start = Instant::now();
                self.write_trie_updates_batch(state_trie_blocks, state_trie_masking_blocks)?;
                timings.write_trie_updates += start.elapsed();
            }

            // Full mode: update history indices
            if save_mode.with_state() &&
                let Some(first_number) = first_number
            {
                let start = Instant::now();
                if let Some((mut changed_accounts, mut changed_storages)) = v1_direct_history {
                    if blocks.len() > 1 {
                        sort_unstable_by_key_adaptive(&mut changed_accounts, |(a, b)| (*a, *b));
                        sort_unstable_by_key_adaptive(&mut changed_storages, |((a, k), b)| {
                            (*a, *k, *b)
                        });
                    }
                    self.insert_account_history_index(GroupedHistoryRuns::new(&changed_accounts))?;
                    self.insert_storage_history_index(GroupedHistoryRuns::new(&changed_storages))?;
                } else {
                    self.update_history_indices(first_number..=last_block_number)?;
                }
                timings.update_history_indices = start.elapsed();
            }

            // Update pipeline progress
            let start = Instant::now();
            if !blocks.is_empty() {
                self.update_pipeline_stages(last_block_number, false)?;
            }
            if save_mode.with_state() {
                let checkpoint = match partial_state_trie {
                    Some(partial_state_trie) => StageCheckpoint::new(last_block_number)
                        .with_finish_stage_checkpoint(FinishCheckpoint {
                            partial_state_trie: Some(partial_state_trie),
                        }),
                    None => StageCheckpoint::new(last_block_number),
                };
                self.save_stage_checkpoint(StageId::Finish, checkpoint)?;
            }
            timings.update_pipeline_stages = start.elapsed();

            timings.mdbx = mdbx_start.elapsed();

            Ok::<_, ProviderError>(())
        })?;

        // Collect results from spawned tasks
        if !blocks.is_empty() {
            timings.sf = sf_result.ok_or(StaticFileWriterError::ThreadPanic("static file"))??;
        }

        if rocksdb_enabled {
            timings.rocksdb = rocksdb_result.ok_or_else(|| {
                ProviderError::Database(reth_db_api::DatabaseError::Other(
                    "RocksDB thread panicked".into(),
                ))
            })??;
        }

        timings.total = total_start.elapsed();

        self.metrics.record_save_blocks(&timings);
        if let Some(first_number) = first_number {
            debug!(target: "providers::db", range = ?first_number..=last_block_number, "Appended block data");
        }

        Ok(())
    }

    /// Batched version of `insert_block_mdbx_only` that reuses MDBX cursors across all
    /// blocks in a `save_blocks` call.
    fn insert_blocks_mdbx_only_batch(
        &self,
        blocks: &[ExecutedBlock<N::Primitives>],
        tx_nums: &[TxNumber],
    ) -> ProviderResult<()> {
        // TransactionSenders (when stored in MDBX)
        if self.prune_modes.sender_recovery.is_none_or(|m| !m.is_full()) &&
            EitherWriterDestination::senders(self).is_database()
        {
            let start = Instant::now();
            if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
                let mut cursor = mdbx_tx.cursor_write::<tables::TransactionSenders>()?;
                let mut locked = cursor.lock_write();
                for (i, block) in blocks.iter().enumerate() {
                    for (tx_num, sender) in
                        (tx_nums[i]..).zip(block.recovered_block().senders_iter())
                    {
                        locked.append_encoded(&tx_num.to_be_bytes(), sender)?;
                    }
                }
            } else {
                let mut cursor = self.tx.cursor_write::<tables::TransactionSenders>()?;
                for (i, block) in blocks.iter().enumerate() {
                    let tx_nums_iter = std::iter::successors(Some(tx_nums[i]), |n| Some(n + 1));
                    for (tx_num, sender) in
                        tx_nums_iter.zip(block.recovered_block().senders_iter().copied())
                    {
                        cursor.append(tx_num, &sender)?;
                    }
                }
            }
            self.metrics
                .record_duration(metrics::Action::InsertTransactionSenders, start.elapsed());
        }

        // HeaderNumbers (hash -> block_number)
        {
            let start = Instant::now();
            if blocks.len() == 1 {
                let rb = blocks[0].recovered_block();
                self.tx.put::<tables::HeaderNumbers>(rb.hash(), rb.number())?;
            } else {
                let mut entries: SmallVec<[(B256, BlockNumber); 16]> =
                    SmallVec::with_capacity(blocks.len());
                for block in blocks {
                    let rb = block.recovered_block();
                    entries.push((rb.hash(), rb.number()));
                }
                entries.sort_unstable_by_key(|(h, _)| *h);
                if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
                    let mut cursor = mdbx_tx.cursor_write::<tables::HeaderNumbers>()?;
                    let mut locked = cursor.lock_write();
                    for (hash, num) in entries {
                        locked.upsert_encoded(hash.as_slice(), &num)?;
                    }
                } else {
                    let mut cursor = self.tx.cursor_write::<tables::HeaderNumbers>()?;
                    for (hash, num) in entries {
                        cursor.upsert(hash, &num)?;
                    }
                }
            }
            self.metrics.record_duration(metrics::Action::InsertHeaderNumbers, start.elapsed());
        }

        // BlockBodyIndices
        {
            let start = Instant::now();
            if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
                let mut cursor = mdbx_tx.cursor_write::<tables::BlockBodyIndices>()?;
                let mut locked = cursor.lock_write();
                for (i, block) in blocks.iter().enumerate() {
                    let rb = block.recovered_block();
                    let tx_count = rb.body().transaction_count() as u64;
                    locked.append_encoded(
                        &rb.number().to_be_bytes(),
                        &StoredBlockBodyIndices { first_tx_num: tx_nums[i], tx_count },
                    )?;
                }
            } else {
                let mut cursor = self.tx.cursor_write::<tables::BlockBodyIndices>()?;
                for (i, block) in blocks.iter().enumerate() {
                    let rb = block.recovered_block();
                    let tx_count = rb.body().transaction_count() as u64;
                    cursor.append(
                        rb.number(),
                        &StoredBlockBodyIndices { first_tx_num: tx_nums[i], tx_count },
                    )?;
                }
            }
            self.metrics.record_duration(metrics::Action::InsertBlockBodyIndices, start.elapsed());
        }

        // TransactionBlocks (last tx -> block mapping)
        {
            let start = Instant::now();
            let mut any_tx = false;
            if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
                let mut cursor = mdbx_tx.cursor_write::<tables::TransactionBlocks>()?;
                let mut locked = cursor.lock_write();
                for (i, block) in blocks.iter().enumerate() {
                    let rb = block.recovered_block();
                    let tx_count = rb.body().transaction_count() as u64;
                    if tx_count > 0 {
                        any_tx = true;
                        let last_tx = tx_nums[i] + tx_count - 1;
                        locked.append_encoded(&last_tx.to_be_bytes(), &rb.number())?;
                    }
                }
            } else {
                let mut cursor = self.tx.cursor_write::<tables::TransactionBlocks>()?;
                for (i, block) in blocks.iter().enumerate() {
                    let rb = block.recovered_block();
                    let tx_count = rb.body().transaction_count() as u64;
                    if tx_count > 0 {
                        any_tx = true;
                        cursor.append(tx_nums[i] + tx_count - 1, &rb.number())?;
                    }
                }
            }
            if any_tx {
                self.metrics
                    .record_duration(metrics::Action::InsertTransactionBlocks, start.elapsed());
            }
        }

        // Ommers/Withdrawals in a single batched call
        let mut bodies = Vec::with_capacity(blocks.len());
        for block in blocks {
            let rb = block.recovered_block();
            bodies.push((rb.number(), Some(rb.body())));
        }
        self.storage.writer().write_block_bodies(self, bodies)?;

        Ok(())
    }

    /// Legacy v1 batched state writer: reuses MDBX cursors across all blocks and directly collects
    /// `(Address, BlockNumber)` and `((Address, B256), BlockNumber)` history keys while writing
    /// changesets.
    #[expect(clippy::type_complexity)]
    fn write_v1_blocks_state_batch(
        &self,
        blocks: &[ExecutedBlock<N::Primitives>],
    ) -> ProviderResult<(Vec<(Address, BlockNumber)>, Vec<((Address, B256), BlockNumber)>)> {
        let mut changed_accounts = Vec::new();
        let mut changed_storages = Vec::new();

        if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
            let mut plain_accounts_cursor = mdbx_tx.cursor_write::<tables::PlainAccountState>()?;
            let mut plain_storages_cursor =
                mdbx_tx.cursor_dup_write::<tables::PlainStorageState>()?;
            let mut storage_cs_cursor = mdbx_tx.cursor_dup_write::<tables::StorageChangeSets>()?;
            let mut account_cs_cursor = mdbx_tx.cursor_dup_write::<tables::AccountChangeSets>()?;
            let mut bytecodes_cursor = mdbx_tx.cursor_write::<tables::Bytecodes>()?;

            for block in blocks {
                let block_number = block.recovered_block().number();
                let (mut plain_state, reverts) = block
                    .execution_outcome()
                    .state
                    .to_plain_state_and_reverts(OriginalValuesKnown::No);

                // 1. Storage changesets (must read wiped storage from PlainStorageState BEFORE
                //    applying this block's plain state updates).
                for (block_index, mut storage_changes) in reverts.storage.into_iter().enumerate() {
                    let bn = block_number + block_index as BlockNumber;
                    sort_unstable_by_key_adaptive(&mut storage_changes, |a| a.address);
                    let total_changes: usize =
                        storage_changes.iter().map(|c| c.storage_revert.len()).sum();
                    changed_storages.reserve(total_changes);

                    let mut block_entries: Vec<(Address, StorageEntry)> =
                        Vec::with_capacity(total_changes);
                    for PlainStorageRevert { address, wiped, storage_revert } in storage_changes {
                        let mut storage = storage_revert
                            .into_iter()
                            .map(|(k, v)| (B256::from(k), v))
                            .collect::<Vec<_>>();
                        sort_unstable_by_key_adaptive(&mut storage, |a| a.0);

                        let mut wiped_storage = Vec::new();
                        if wiped &&
                            let Some((_, entry)) = plain_storages_cursor.seek_exact(address)?
                        {
                            wiped_storage.push((entry.key, entry.value));
                            while let Some(entry) = plain_storages_cursor.next_dup_val()? {
                                wiped_storage.push((entry.key, entry.value));
                            }
                        }

                        for (key, value) in StorageRevertsIter::new(storage, wiped_storage) {
                            block_entries.push((address, StorageEntry { key, value }));
                            changed_storages.push(((address, key), bn));
                        }
                    }

                    if !block_entries.is_empty() {
                        let mut locked = storage_cs_cursor.lock_write();
                        let mut key_buf = [0u8; 28];
                        key_buf[..8].copy_from_slice(&bn.to_be_bytes());
                        for (address, entry) in block_entries {
                            key_buf[8..].copy_from_slice(address.as_slice());
                            locked.append_dup_encoded(&key_buf, &entry)?;
                        }
                    }
                }

                // 2. Account changesets
                for (block_index, account_block_reverts) in reverts.accounts.into_iter().enumerate()
                {
                    let bn = block_number + block_index as BlockNumber;
                    let mut changeset: Vec<AccountBeforeTx> = account_block_reverts
                        .into_iter()
                        .map(|(address, info)| AccountBeforeTx {
                            address,
                            info: info.map(Into::into),
                        })
                        .collect();
                    sort_by_key_adaptive(&mut changeset, |a| a.address);
                    changed_accounts.reserve(changeset.len());
                    if !changeset.is_empty() {
                        let bn_bytes = bn.to_be_bytes();
                        let mut locked = account_cs_cursor.lock_write();
                        for change in changeset {
                            changed_accounts.push((change.address, bn));
                            locked.append_dup_encoded(&bn_bytes, &change)?;
                        }
                    }
                }

                // 3. Plain account state
                sort_by_key_adaptive(&mut plain_state.accounts, |a| a.0);
                if !plain_state.accounts.is_empty() {
                    let mut locked = plain_accounts_cursor.lock_write();
                    for (address, account) in plain_state.accounts {
                        if let Some(account) = account {
                            locked.upsert_encoded(address.as_slice(), &account.into())?;
                        } else {
                            locked.delete_if_exists_raw(address.as_slice())?;
                        }
                    }
                }

                // 4. Plain storage state
                sort_by_key_adaptive(&mut plain_state.storage, |a| a.address);
                if !plain_state.storage.is_empty() {
                    let mut locked = plain_storages_cursor.lock_write();
                    for PlainStorageChangeset { address, wipe_storage, storage } in
                        plain_state.storage
                    {
                        if wipe_storage {
                            locked.delete_all_dups_if_exists(address.as_slice())?;
                        }
                        let mut storage = storage
                            .into_iter()
                            .map(|(k, value)| (B256::from(k), value))
                            .collect::<Vec<_>>();
                        sort_unstable_by_key_adaptive(&mut storage, |a| a.0);
                        locked.write_sorted_dups_for_key(
                            address.as_slice(),
                            wipe_storage,
                            storage.into_iter().map(|(key, value)| {
                                (key, (!value.is_zero()).then_some((key, value)))
                            }),
                            |_subkey, (key, value), buf| {
                                StorageEntry { key, value }.compress_to_buf(buf);
                            },
                        )?;
                    }
                }

                // 5. Bytecodes
                if !plain_state.contracts.is_empty() {
                    sort_by_key_adaptive(&mut plain_state.contracts, |a| a.0);
                    let mut locked = bytecodes_cursor.lock_write();
                    for (hash, bytecode) in plain_state.contracts {
                        locked.upsert_encoded(hash.as_slice(), &Bytecode(bytecode))?;
                    }
                }
            }
        } else {
            let state_config = StateWriteConfig {
                write_receipts: false,
                write_account_changesets: true,
                write_storage_changesets: true,
            };
            for block in blocks {
                let bn = block.recovered_block().number();
                self.write_state(
                    WriteStateInput::Single { outcome: block.execution_outcome(), block: bn },
                    OriginalValuesKnown::No,
                    state_config,
                )?;
            }
            let first = blocks.first().unwrap().recovered_block().number();
            let last = blocks.last().unwrap().recovered_block().number();
            for (addr, bns) in self.changed_accounts_and_blocks_with_range(first..=last)? {
                for bn in bns {
                    changed_accounts.push((addr, bn));
                }
            }
            for (key, bns) in self.changed_storages_and_blocks_with_range(first..=last)? {
                for bn in bns {
                    changed_storages.push((key, bn));
                }
            }
        }

        Ok((changed_accounts, changed_storages))
    }

    /// Streams merged (and optionally masked) hashed state directly from `state_trie_blocks` into
    /// MDBX without allocating an intermediate `HashedPostStateSorted`.
    fn write_hashed_state_batch(
        &self,
        state_trie_blocks: &[ExecutedBlock<N::Primitives>],
        state_trie_masking_blocks: &[ExecutedBlock<N::Primitives>],
    ) -> ProviderResult<()> {
        let batch = ExecutedBlock::hashed_state_refs(state_trie_blocks);
        let mask = ExecutedBlock::hashed_state_refs(state_trie_masking_blocks);
        if batch.len() == 1 && mask.is_empty() {
            let hs = batch[0];
            if !hs.is_empty() {
                self.write_hashed_state(hs)?;
            }
            return Ok(());
        }

        // 1. Accounts
        if mask.is_empty() {
            let accounts =
                kway_merge_sorted_refs(batch.iter().rev().map(|hs| hs.accounts().as_slice()));
            self.write_hashed_accounts_iter(accounts)?;
        } else {
            let accounts = kway_merge_disjoint_sorted_refs(
                batch.iter().rev().map(|hs| hs.accounts().as_slice()),
                mask.iter().map(|hs| hs.accounts().as_slice()),
            );
            self.write_hashed_accounts_iter(accounts)?;
        }

        // 2. Storages: group per-block slices by hashed_address in one map, sort once, stream-merge
        let est_storages: usize = batch.iter().map(|hs| hs.account_storages().len()).sum();
        if est_storages == 0 {
            return Ok(());
        }

        let mut grouped: B256Map<HashedSlices<'_>> =
            B256Map::with_capacity_and_hasher(est_storages, Default::default());
        for hs in batch.iter().rev() {
            for (addr, storage) in hs.account_storages() {
                let slots = storage.storage_slots_ref();
                if !slots.is_empty() {
                    grouped.entry(*addr).or_default().push(slots);
                }
            }
        }
        if grouped.is_empty() {
            return Ok(());
        }

        let mut masks: B256Map<HashedSlices<'_>> = if mask.is_empty() {
            B256Map::default()
        } else {
            let cap: usize = mask.iter().map(|hs| hs.account_storages().len()).sum();
            let mut m: B256Map<HashedSlices<'_>> =
                B256Map::with_capacity_and_hasher(cap, Default::default());
            for hs in &mask {
                for (addr, storage) in hs.account_storages() {
                    let slots = storage.storage_slots_ref();
                    if !slots.is_empty() {
                        m.entry(*addr).or_default().push(slots);
                    }
                }
            }
            m
        };

        let mut sorted: Vec<(B256, HashedSlices<'_>)> = grouped.into_iter().collect();
        sort_unstable_by_key_adaptive(&mut sorted, |(addr, _)| *addr);

        if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
            let mut cursor = mdbx_tx.cursor_dup_write::<tables::HashedStorages>()?;
            let mut locked = cursor.lock_write();
            for (hashed_address, slices) in sorted {
                let mask_slices = masks.remove(&hashed_address);
                match mask_slices {
                    None if slices.len() == 1 => {
                        locked.write_sorted_dups_for_key(
                            hashed_address.as_slice(),
                            false,
                            slices[0].iter().map(|&(slot, value)| {
                                (slot, (!value.is_zero()).then_some((slot, value)))
                            }),
                            |_subkey, (key, value), buf| {
                                StorageEntry { key, value }.compress_to_buf(buf);
                            },
                        )?;
                    }
                    None => {
                        locked.write_sorted_dups_for_key(
                            hashed_address.as_slice(),
                            false,
                            kway_merge_sorted_refs(slices.iter().copied()).map(
                                |(&slot, &value)| {
                                    (slot, (!value.is_zero()).then_some((slot, value)))
                                },
                            ),
                            |_subkey, (key, value), buf| {
                                StorageEntry { key, value }.compress_to_buf(buf);
                            },
                        )?;
                    }
                    Some(mask_entry) => {
                        locked.write_sorted_dups_for_key(
                            hashed_address.as_slice(),
                            false,
                            kway_merge_disjoint_sorted_refs(
                                slices.iter().copied(),
                                mask_entry.iter().copied(),
                            )
                            .map(|(&slot, &value)| {
                                (slot, (!value.is_zero()).then_some((slot, value)))
                            }),
                            |_subkey, (key, value), buf| {
                                StorageEntry { key, value }.compress_to_buf(buf);
                            },
                        )?;
                    }
                }
            }
        } else {
            let mut cursor = self.tx_ref().cursor_dup_write::<tables::HashedStorages>()?;
            for (hashed_address, slices) in sorted {
                let mask_slices = masks.remove(&hashed_address);
                let write_slot = |cursor: &mut <TX as DbTxMut>::DupCursorMut<
                    tables::HashedStorages,
                >,
                                  hashed_slot: B256,
                                  value: U256|
                 -> ProviderResult<()> {
                    let entry = StorageEntry { key: hashed_slot, value };
                    if let Some(db_entry) = cursor.seek_by_key_subkey(hashed_address, entry.key)? &&
                        db_entry.key == entry.key
                    {
                        cursor.delete_current()?;
                    }
                    if !entry.value.is_zero() {
                        cursor.upsert(hashed_address, &entry)?;
                    }
                    Ok(())
                };
                match mask_slices {
                    None if slices.len() == 1 => {
                        for &(slot, value) in slices[0] {
                            write_slot(&mut cursor, slot, value)?;
                        }
                    }
                    None => {
                        for (&slot, &value) in kway_merge_sorted_refs(slices.iter().copied()) {
                            write_slot(&mut cursor, slot, value)?;
                        }
                    }
                    Some(mask_entry) => {
                        for (&slot, &value) in kway_merge_disjoint_sorted_refs(
                            slices.iter().copied(),
                            mask_entry.iter().copied(),
                        ) {
                            write_slot(&mut cursor, slot, value)?;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn write_hashed_accounts_iter<'a>(
        &self,
        accounts: impl Iterator<Item = (&'a B256, &'a Option<Account>)>,
    ) -> ProviderResult<()> {
        if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
            let mut cursor = mdbx_tx.cursor_write::<tables::HashedAccounts>()?;
            let mut locked = cursor.lock_write();
            for (hashed_address, account) in accounts {
                if let Some(account) = account {
                    locked.upsert_encoded(hashed_address.as_slice(), account)?;
                } else {
                    locked.delete_if_exists_raw(hashed_address.as_slice())?;
                }
            }
        } else {
            let mut cursor = self.tx_ref().cursor_write::<tables::HashedAccounts>()?;
            for (hashed_address, account) in accounts {
                if let Some(account) = account {
                    cursor.upsert(*hashed_address, account)?;
                } else if cursor.seek_exact(*hashed_address)?.is_some() {
                    cursor.delete_current()?;
                }
            }
        }
        Ok(())
    }

    /// Streams merged (and optionally masked) trie updates directly from `state_trie_blocks` into
    /// MDBX without cloning any `BranchNodeCompact` or allocating an intermediate
    /// `TrieUpdatesSorted`.
    fn write_trie_updates_batch(
        &self,
        state_trie_blocks: &[ExecutedBlock<N::Primitives>],
        state_trie_masking_blocks: &[ExecutedBlock<N::Primitives>],
    ) -> ProviderResult<usize> {
        let batch = ExecutedBlock::trie_updates_refs(state_trie_blocks);
        let mask = ExecutedBlock::trie_updates_refs(state_trie_masking_blocks);
        if batch.len() == 1 && mask.is_empty() {
            let tu = batch[0];
            if !tu.is_empty() {
                return self.write_trie_updates_sorted(tu);
            }
            return Ok(0);
        }

        let mut num_entries = 0;

        // 1. Account trie nodes
        reth_trie_db::with_adapter!(self, |A| {
            if mask.is_empty() {
                let iter =
                    kway_merge_sorted_refs(batch.iter().rev().map(|tu| tu.account_nodes_ref()));
                Self::write_account_trie_updates_iter::<A>(self.tx_ref(), iter, &mut num_entries)?;
            } else {
                let iter = kway_merge_disjoint_sorted_refs(
                    batch.iter().rev().map(|tu| tu.account_nodes_ref()),
                    mask.iter().map(|tu| tu.account_nodes_ref()),
                );
                Self::write_account_trie_updates_iter::<A>(self.tx_ref(), iter, &mut num_entries)?;
            }
        });

        // 2. Storage trie nodes: group slices by hashed_address, sort once, stream-merge
        let est_tries: usize = batch.iter().map(|tu| tu.storage_tries_ref().len()).sum();
        if est_tries == 0 {
            return Ok(num_entries);
        }

        let mut grouped: B256Map<TrieSlices<'_>> =
            B256Map::with_capacity_and_hasher(est_tries, Default::default());
        for tu in batch.iter().rev() {
            for (addr, st) in tu.storage_tries_ref() {
                if !st.storage_nodes.is_empty() {
                    grouped.entry(*addr).or_default().push(st.storage_nodes.as_slice());
                }
            }
        }
        if grouped.is_empty() {
            return Ok(num_entries);
        }

        let mut masks: B256Map<TrieSlices<'_>> = if mask.is_empty() {
            B256Map::default()
        } else {
            let cap: usize = mask.iter().map(|tu| tu.storage_tries_ref().len()).sum();
            let mut m: B256Map<TrieSlices<'_>> =
                B256Map::with_capacity_and_hasher(cap, Default::default());
            for tu in &mask {
                for (addr, st) in tu.storage_tries_ref() {
                    if !st.storage_nodes.is_empty() {
                        m.entry(*addr).or_default().push(st.storage_nodes.as_slice());
                    }
                }
            }
            m
        };

        let mut sorted: Vec<(B256, TrieSlices<'_>)> = grouped.into_iter().collect();
        sort_unstable_by_key_adaptive(&mut sorted, |(addr, _)| *addr);

        reth_trie_db::with_adapter!(self, |A| {
            Self::write_storage_tries_grouped::<A>(
                self.tx_ref(),
                sorted,
                &mut masks,
                &mut num_entries,
            )?;
        });

        Ok(num_entries)
    }

    /// Unwinds trie state starting at and including the given block.
    ///
    /// This includes calculating the resulted state root and comparing it with the parent block
    /// state root.
    pub fn unwind_trie_state_from(&self, from: BlockNumber) -> ProviderResult<()> {
        let finish =
            self.get_stage_checkpoint(reth_stages_types::StageId::Finish)?.ok_or_else(|| {
                ProviderError::InsufficientChangesets { requested: from, available: 0..=0 }
            })?;

        // Calculate changesets before modifying hashed state used to reconstruct historical tries.
        let trie_revert = self
            .overlay_manager
            .get_or_compute_cached_changesets_range(self, from..=finish.block_number)?;

        let changed_accounts = self.account_changesets_range(from..)?;

        // Unwind account hashes.
        self.unwind_account_hashing(changed_accounts.iter())?;

        // Unwind account history indices.
        self.unwind_account_history_indices(changed_accounts.iter())?;

        let changed_storages = self.storage_changesets_range(from..)?;

        // Unwind storage hashes.
        self.unwind_storage_hashing(changed_storages.iter().copied())?;

        // Unwind storage history indices.
        self.unwind_storage_history_indices(changed_storages.iter().copied())?;

        self.write_trie_updates_sorted(&trie_revert)?;

        Ok(())
    }

    /// Removes receipts from all transactions starting with provided number (inclusive).
    fn remove_receipts_from(
        &self,
        from_tx: TxNumber,
        last_block: BlockNumber,
    ) -> ProviderResult<()> {
        // iterate over block body and remove receipts
        self.remove::<tables::Receipts<ReceiptTy<N>>>(from_tx..)?;

        if EitherWriter::receipts_destination(self).is_static_file() {
            let static_file_receipt_num =
                self.static_file_provider.get_highest_static_file_tx(StaticFileSegment::Receipts);

            let to_delete = static_file_receipt_num
                .map(|static_num| (static_num + 1).saturating_sub(from_tx))
                .unwrap_or_default();

            self.static_file_provider
                .latest_writer(StaticFileSegment::Receipts)?
                .prune_receipts(to_delete, last_block)?;
        }

        Ok(())
    }

    /// Writes bytecodes to MDBX.
    fn write_bytecodes(
        &self,
        bytecodes: impl IntoIterator<Item = (B256, Bytecode)>,
    ) -> ProviderResult<()> {
        let mut iter = bytecodes.into_iter().peekable();
        if iter.peek().is_none() {
            return Ok(());
        }
        if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
            let mut bytecodes_cursor = mdbx_tx.cursor_write::<tables::Bytecodes>()?;
            let mut locked = bytecodes_cursor.lock_write();
            for (hash, bytecode) in iter {
                locked.upsert_encoded(hash.as_slice(), &bytecode)?;
            }
        } else {
            let mut bytecodes_cursor = self.tx_ref().cursor_write::<tables::Bytecodes>()?;
            for (hash, bytecode) in iter {
                bytecodes_cursor.upsert(hash, &bytecode)?;
            }
        }
        Ok(())
    }
}

/// For a given key, unwind all history shards that contain block numbers at or above the given
/// block number.
///
/// S - Sharded key subtype.
/// T - Table to walk over.
/// C - Cursor implementation.
///
/// This function walks the entries from the given start key and deletes all shards that belong to
/// the key and contain block numbers at or above the given block number. Shards entirely below
/// the block number are preserved.
///
/// The boundary shard (the shard that spans across the block number) is removed from the database.
/// Any indices that are below the block number are filtered out and returned for reinsertion.
/// The boundary shard is returned for reinsertion (if it's not empty).
fn unwind_history_shards<S, T, C>(
    cursor: &mut C,
    start_key: T::Key,
    block_number: BlockNumber,
    mut shard_belongs_to_key: impl FnMut(&T::Key) -> bool,
) -> ProviderResult<Vec<u64>>
where
    T: Table<Value = BlockNumberList>,
    T::Key: AsRef<ShardedKey<S>>,
    C: DbCursorRO<T> + DbCursorRW<T>,
{
    // Start from the given key and iterate through shards
    let mut item = cursor.seek_exact(start_key)?;
    while let Some((sharded_key, list)) = item {
        // If the shard does not belong to the key, break.
        if !shard_belongs_to_key(&sharded_key) {
            break
        }

        // Always delete the current shard from the database first
        // We'll decide later what (if anything) to reinsert
        cursor.delete_current()?;

        // Get the first (lowest) block number in this shard
        // All block numbers in a shard are sorted in ascending order
        let first = list.iter().next().expect("List can't be empty");

        // Case 1: Entire shard is at or above the unwinding point
        // Keep it deleted (don't return anything for reinsertion)
        if first >= block_number {
            item = cursor.prev()?;
            continue
        }
        // Case 2: This is a boundary shard (spans across the unwinding point)
        // The shard contains some blocks below and some at/above the unwinding point
        else if block_number <= sharded_key.as_ref().highest_block_number {
            // Return only the block numbers that are below the unwinding point
            // These will be reinserted to preserve the historical data
            return Ok(list.iter().take_while(|i| *i < block_number).collect::<Vec<_>>())
        }
        // Case 3: Entire shard is below the unwinding point
        // Return all block numbers for reinsertion (preserve entire shard)
        return Ok(list.iter().collect::<Vec<_>>())
    }

    // No shards found or all processed
    Ok(Vec::new())
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> DatabaseProvider<TX, N> {
    /// Creates a provider with an inner read-only transaction.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        tx: TX,
        chain_spec: Arc<N::ChainSpec>,
        static_file_provider: StaticFileProvider<N::Primitives>,
        prune_modes: PruneModes,
        storage: Arc<N::Storage>,
        storage_settings: Arc<RwLock<StorageSettings>>,
        rocksdb_provider: RocksDBProvider,
        overlay_manager: OverlayManager<N::Primitives>,
        runtime: reth_tasks::Runtime,
        db_path: PathBuf,
        metrics: Arc<DatabaseProviderMetrics>,
    ) -> Self {
        Self {
            tx,
            chain_spec,
            static_file_provider,
            prune_modes,
            storage,
            storage_settings,
            rocksdb_provider,
            overlay_manager,
            runtime,
            db_path,
            rocksdb_history_snapshot: OnceLock::new(),
            pending_rocksdb_batches: Default::default(),
            commit_order: CommitOrder::Normal,
            minimum_pruning_distance: MINIMUM_UNWIND_SAFE_DISTANCE,
            metrics,
            reader_txn_tracker: None,
        }
    }

    /// Consume `DbTx` or `DbTxMut`.
    pub fn into_tx(self) -> TX {
        self.tx
    }

    /// Pass `DbTx` or `DbTxMut` mutable reference.
    pub const fn tx_mut(&mut self) -> &mut TX {
        &mut self.tx
    }

    /// Pass `DbTx` or `DbTxMut` immutable reference.
    pub const fn tx_ref(&self) -> &TX {
        &self.tx
    }

    /// Returns a reference to the chain specification.
    pub fn chain_spec(&self) -> &N::ChainSpec {
        &self.chain_spec
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> DatabaseProvider<TX, N> {
    fn recovered_block<H, HF, B, BF>(
        &self,
        id: BlockHashOrNumber,
        _transaction_kind: TransactionVariant,
        header_by_number: HF,
        construct_block: BF,
    ) -> ProviderResult<Option<B>>
    where
        H: AsRef<HeaderTy<N>>,
        HF: FnOnce(BlockNumber) -> ProviderResult<Option<H>>,
        BF: FnOnce(H, BodyTy<N>, Vec<Address>) -> ProviderResult<Option<B>>,
    {
        let Some(block_number) = self.convert_hash_or_number(id)? else { return Ok(None) };
        self.ensure_body_available(block_number)?;
        let Some(header) = header_by_number(block_number)? else { return Ok(None) };

        // Get the block body
        //
        // If the body indices are not found, this means that the transactions either do not exist
        // in the database yet, or they do exit but are not indexed. If they exist but are not
        // indexed, we don't have enough information to return the block anyways, so we return
        // `None`.
        let Some(body) = self.block_body_indices(block_number)? else { return Ok(None) };

        let tx_range = body.tx_num_range();

        let transactions = if tx_range.is_empty() {
            vec![]
        } else {
            self.transactions_by_tx_range(tx_range.clone())?
        };

        let body = self
            .storage
            .reader()
            .read_block_bodies(self, vec![(header.as_ref(), transactions)])?
            .pop()
            .ok_or(ProviderError::InvalidStorageOutput)?;

        let senders = if tx_range.is_empty() {
            vec![]
        } else {
            let known_senders: HashMap<TxNumber, Address> =
                EitherReader::new_senders(self)?.senders_by_tx_range(tx_range.clone())?;

            let mut senders = Vec::with_capacity(body.transactions().len());
            for (tx_num, tx) in tx_range.zip(body.transactions()) {
                match known_senders.get(&tx_num) {
                    None => {
                        let sender = tx.recover_signer_unchecked()?;
                        senders.push(sender);
                    }
                    Some(sender) => senders.push(*sender),
                }
            }
            senders
        };

        construct_block(header, body, senders)
    }

    /// Returns a range of blocks from the database.
    ///
    /// Uses the provided `headers_range` to get the headers for the range, and `assemble_block` to
    /// construct blocks from the following inputs:
    ///     – Header
    ///     - Range of transaction numbers
    ///     – Ommers
    ///     – Withdrawals
    ///     – Senders
    fn block_range<F, H, HF, R>(
        &self,
        range: RangeInclusive<BlockNumber>,
        headers_range: HF,
        mut assemble_block: F,
    ) -> ProviderResult<Vec<R>>
    where
        H: AsRef<HeaderTy<N>>,
        HF: FnOnce(RangeInclusive<BlockNumber>) -> ProviderResult<Vec<H>>,
        F: FnMut(H, BodyTy<N>, Range<TxNumber>) -> ProviderResult<R>,
    {
        if range.is_empty() {
            return Ok(Vec::new())
        }

        self.ensure_body_available(*range.start())?;

        let len = range.end().saturating_sub(*range.start()) as usize + 1;
        let mut blocks = Vec::with_capacity(len);

        let headers = headers_range(range.clone())?;

        // If the body indices are not found, this means that the transactions either do
        // not exist in the database yet, or they do exit but are
        // not indexed. If they exist but are not indexed, we don't
        // have enough information to return the block anyways, so
        // we skip the block.
        let present_headers = self
            .block_body_indices_range(range)?
            .into_iter()
            .map(|b| b.tx_num_range())
            .zip(headers)
            .collect::<Vec<_>>();

        let mut inputs = Vec::with_capacity(present_headers.len());
        for (tx_range, header) in &present_headers {
            let transactions = if tx_range.is_empty() {
                Vec::new()
            } else {
                self.transactions_by_tx_range(tx_range.clone())?
            };

            inputs.push((header.as_ref(), transactions));
        }

        let bodies = self.storage.reader().read_block_bodies(self, inputs)?;

        for ((tx_range, header), body) in present_headers.into_iter().zip(bodies) {
            blocks.push(assemble_block(header, body, tx_range)?);
        }

        Ok(blocks)
    }

    /// Returns a range of blocks from the database, along with the senders of each
    /// transaction in the blocks.
    ///
    /// Uses the provided `headers_range` to get the headers for the range, and `assemble_block` to
    /// construct blocks from the following inputs:
    ///     – Header
    ///     - Transactions
    ///     – Ommers
    ///     – Withdrawals
    ///     – Senders
    fn block_with_senders_range<H, HF, B, BF>(
        &self,
        range: RangeInclusive<BlockNumber>,
        headers_range: HF,
        assemble_block: BF,
    ) -> ProviderResult<Vec<B>>
    where
        H: AsRef<HeaderTy<N>>,
        HF: Fn(RangeInclusive<BlockNumber>) -> ProviderResult<Vec<H>>,
        BF: Fn(H, BodyTy<N>, Vec<Address>) -> ProviderResult<B>,
    {
        self.block_range(range, headers_range, |header, body, tx_range| {
            let senders = if tx_range.is_empty() {
                Vec::new()
            } else {
                let known_senders: HashMap<TxNumber, Address> =
                    EitherReader::new_senders(self)?.senders_by_tx_range(tx_range.clone())?;

                let mut senders = Vec::with_capacity(body.transactions().len());
                for (tx_num, tx) in tx_range.zip(body.transactions()) {
                    match known_senders.get(&tx_num) {
                        None => {
                            // recover the sender from the transaction if not found
                            let sender = tx.recover_signer_unchecked()?;
                            senders.push(sender);
                        }
                        Some(sender) => senders.push(*sender),
                    }
                }

                senders
            };

            assemble_block(header, body, senders)
        })
    }

    /// Populate a [`BundleStateInit`] and [`RevertsInit`] using cursors over the
    /// [`tables::PlainAccountState`] and [`tables::PlainStorageState`] tables, based on the given
    /// storage and account changesets.
    #[allow(clippy::clone_on_copy)]
    pub(crate) fn populate_bundle_state(
        &self,
        account_changeset: Vec<(u64, AccountBeforeTx)>,
        storage_changeset: Vec<(BlockNumberAddress, StorageEntry)>,
        mut get_account: impl FnMut(Address) -> ProviderResult<Option<Account>>,
        mut get_storage: impl FnMut(Address, StorageKey) -> ProviderResult<Option<StorageValue>>,
    ) -> ProviderResult<(BundleStateInit, RevertsInit)> {
        // iterate previous value and get plain state value to create changeset
        // Double option around Account represent if Account state is know (first option) and
        // account is removed (Second Option)
        let mut state: BundleStateInit = HashMap::default();

        // This is not working for blocks that are not at tip. as plain state is not the last
        // state of end range. We should rename the functions or add support to access
        // History state. Accessing history state can be tricky but we are not gaining
        // anything.

        let mut reverts: RevertsInit = HashMap::default();

        // add account changeset changes
        for (block_number, account_before) in account_changeset.into_iter().rev() {
            let AccountBeforeTx { info: old_info, address } = account_before;
            match state.entry(address) {
                hash_map::Entry::Vacant(entry) => {
                    let new_info = get_account(address)?;
                    entry.insert((old_info.clone(), new_info, HashMap::default()));
                }
                hash_map::Entry::Occupied(mut entry) => {
                    // overwrite old account state.
                    entry.get_mut().0 = old_info.clone();
                }
            }
            // insert old info into reverts.
            reverts.entry(block_number).or_default().entry(address).or_default().0 = Some(old_info);
        }

        // add storage changeset changes
        for (block_and_address, old_storage) in storage_changeset.into_iter().rev() {
            let BlockNumberAddress((block_number, address)) = block_and_address;
            // get account state or insert from plain state.
            let account_state = match state.entry(address) {
                hash_map::Entry::Vacant(entry) => {
                    let present_info = get_account(address)?;
                    entry.insert((present_info.clone(), present_info, HashMap::default()))
                }
                hash_map::Entry::Occupied(entry) => entry.into_mut(),
            };

            // match storage.
            match account_state.2.entry(old_storage.key) {
                hash_map::Entry::Vacant(entry) => {
                    let new_storage = get_storage(address, old_storage.key)?.unwrap_or_default();
                    entry.insert((old_storage.value, new_storage));
                }
                hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().0 = old_storage.value;
                }
            };

            reverts
                .entry(block_number)
                .or_default()
                .entry(address)
                .or_default()
                .1
                .push(old_storage);
        }

        Ok((state, reverts))
    }

    /// Invokes [`populate_bundle_state`](Self::populate_bundle_state) with the given plain state
    /// cursors.
    fn populate_bundle_state_plain(
        &self,
        account_changeset: Vec<(u64, AccountBeforeTx)>,
        storage_changeset: Vec<(BlockNumberAddress, StorageEntry)>,
        plain_accounts_cursor: &mut impl DbCursorRO<tables::PlainAccountState>,
        plain_storage_cursor: &mut impl DbDupCursorRO<tables::PlainStorageState>,
    ) -> ProviderResult<(BundleStateInit, RevertsInit)> {
        self.populate_bundle_state(
            account_changeset,
            storage_changeset,
            |address| Ok(plain_accounts_cursor.seek_exact(address)?.map(|kv| kv.1)),
            |address, storage_key| {
                Ok(plain_storage_cursor
                    .seek_by_key_subkey(address, storage_key)?
                    .filter(|s| s.key == storage_key)
                    .map(|s| s.value))
            },
        )
    }

    /// Like [`populate_bundle_state`](Self::populate_bundle_state), but reads current values from
    /// `HashedAccounts`/`HashedStorages`. Addresses and storage keys are hashed via `keccak256`
    /// for DB lookups. The output `BundleStateInit`/`RevertsInit` structures remain keyed by
    /// plain address and plain storage key.
    fn populate_bundle_state_hashed(
        &self,
        account_changeset: Vec<(u64, AccountBeforeTx)>,
        storage_changeset: Vec<(BlockNumberAddress, StorageEntry)>,
        hashed_accounts_cursor: &mut impl DbCursorRO<tables::HashedAccounts>,
        hashed_storage_cursor: &mut impl DbDupCursorRO<tables::HashedStorages>,
    ) -> ProviderResult<(BundleStateInit, RevertsInit)> {
        self.populate_bundle_state(
            account_changeset,
            storage_changeset,
            |address| Ok(hashed_accounts_cursor.seek_exact(keccak256(address))?.map(|kv| kv.1)),
            |address, storage_key| {
                let hashed_storage_key = keccak256(storage_key);
                Ok(hashed_storage_cursor
                    .seek_by_key_subkey(keccak256(address), hashed_storage_key)?
                    .filter(|s| s.key == hashed_storage_key)
                    .map(|s| s.value))
            },
        )
    }

    /// The snapshot Bodies checkpoint can expire a block whose state and receipts still exist.
    fn ensure_body_available(&self, requested: BlockNumber) -> ProviderResult<()> {
        let checkpoint = self.get_prune_checkpoint(PruneSegment::Bodies)?;
        // Reconciling an older download's checkpoint only lowers it, so later blocks skip that.
        if requested >= self.static_file_provider.earliest_history_height() &&
            checkpoint
                .and_then(|checkpoint| checkpoint.block_number)
                .is_none_or(|pruned| pruned < requested)
        {
            return Ok(())
        }
        let earliest_available = self.earliest_body_block(checkpoint)?;
        if requested < earliest_available {
            return Err(ProviderError::BlockExpired { requested, earliest_available })
        }
        Ok(())
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Insert history index to the database.
    ///
    /// For each updated partial key, this function retrieves the last shard from the database
    /// (if any), appends the new indices to it, chunks the resulting list if needed, and upserts
    /// the shards back into the database.
    ///
    /// This function is used by history indexing stages.
    fn append_history_index<P, T>(
        &self,
        index_updates: impl IntoIterator<Item = (P, impl IntoIterator<Item = u64>)>,
        mut sharded_key_factory: impl FnMut(P, BlockNumber) -> T::Key,
    ) -> ProviderResult<()>
    where
        P: Copy,
        T: Table<Value = BlockNumberList>,
    {
        // This function cannot be used with DUPSORT tables because `upsert` on DUPSORT tables
        // will append duplicate entries instead of updating existing ones, causing data corruption.
        assert!(!T::DUPSORT, "append_history_index cannot be used with DUPSORT tables");

        if let Some(mdbx_tx) = as_mdbx_rw(&self.tx) {
            let mut cursor = mdbx_tx.cursor_write::<T>()?;
            let mut locked = cursor.lock_write();
            // Reused across keys: the new block numbers for the current key and the serialized
            // shard produced by the byte-level append fast path.
            let mut indices_buf: Vec<u64> = Vec::new();
            let mut shard_buf: Vec<u8> = Vec::new();

            for (partial_key, indices) in index_updates {
                let encoded_last_key = sharded_key_factory(partial_key, u64::MAX).encode();
                indices_buf.clear();
                indices_buf.extend(indices);

                // Fast path: append the new indices directly to the serialized last shard. This
                // produces the same bytes as decompress + append + compress without building a
                // RoaringTreemap, and falls back below whenever its preconditions don't hold.
                let (fast, existed, last_shard) = {
                    let raw = locked.get_raw_exact(encoded_last_key.as_ref())?;
                    let existed = raw.is_some();
                    if crate::providers::rocksdb::try_append_roaring_treemap_bytes(
                        raw,
                        &indices_buf,
                        &mut shard_buf,
                    ) {
                        (true, existed, None)
                    } else {
                        let shard = match raw {
                            Some(raw) => BlockNumberList::decompress(raw)?,
                            None => BlockNumberList::empty(),
                        };
                        (false, existed, Some(shard))
                    }
                };
                if fast {
                    if existed {
                        locked.put_current_raw(encoded_last_key.as_ref(), &shard_buf)?;
                    } else {
                        locked.upsert_raw(encoded_last_key.as_ref(), &shard_buf)?;
                    }
                    continue;
                }
                let mut last_shard = last_shard.expect("slow path always decodes the last shard");

                last_shard.append(indices_buf.iter().copied()).map_err(ProviderError::other)?;

                // fast path: all indices fit in one shard
                if last_shard.len() <= sharded_key::NUM_OF_INDICES_IN_SHARD as u64 {
                    if existed {
                        locked.put_current_encoded(encoded_last_key.as_ref(), &last_shard)?;
                    } else {
                        locked.upsert_encoded(encoded_last_key.as_ref(), &last_shard)?;
                    }
                    continue;
                }

                // slow path: rechunk into multiple shards
                let chunks = last_shard.iter().chunks(sharded_key::NUM_OF_INDICES_IN_SHARD);
                let mut chunks_peekable = chunks.into_iter().peekable();

                while let Some(chunk) = chunks_peekable.next() {
                    let shard = BlockNumberList::new_pre_sorted(chunk);
                    let highest_block_number = if chunks_peekable.peek().is_some() {
                        shard.iter().next_back().expect("`chunks` does not return empty list")
                    } else {
                        // Insert last list with `u64::MAX`.
                        u64::MAX
                    };

                    let key = sharded_key_factory(partial_key, highest_block_number).encode();
                    locked.upsert_encoded(key.as_ref(), &shard)?;
                }
            }
        } else {
            let mut cursor = self.tx.cursor_write::<T>()?;

            for (partial_key, indices) in index_updates {
                let last_key = sharded_key_factory(partial_key, u64::MAX);
                let mut last_shard = cursor
                    .seek_exact(last_key.clone())?
                    .map(|(_, list)| list)
                    .unwrap_or_else(BlockNumberList::empty);

                last_shard.append(indices).map_err(ProviderError::other)?;

                // fast path: all indices fit in one shard
                if last_shard.len() <= sharded_key::NUM_OF_INDICES_IN_SHARD as u64 {
                    cursor.upsert(last_key, &last_shard)?;
                    continue;
                }

                // slow path: rechunk into multiple shards
                let chunks = last_shard.iter().chunks(sharded_key::NUM_OF_INDICES_IN_SHARD);
                let mut chunks_peekable = chunks.into_iter().peekable();

                while let Some(chunk) = chunks_peekable.next() {
                    let shard = BlockNumberList::new_pre_sorted(chunk);
                    let highest_block_number = if chunks_peekable.peek().is_some() {
                        shard.iter().next_back().expect("`chunks` does not return empty list")
                    } else {
                        // Insert last list with `u64::MAX`.
                        u64::MAX
                    };

                    cursor
                        .upsert(sharded_key_factory(partial_key, highest_block_number), &shard)?;
                }
            }
        }

        Ok(())
    }

    /// Deletes the transaction, receipt, sender and changeset static files and restarts each
    /// segment after `pivot`, so the next block appended is `pivot + 1`. Headers are kept.
    ///
    /// Each segment gets an empty file anchored at `pivot`. Blocks below it read as expired history
    /// although the pruner never ran, and `pivot` itself reads as missing since nothing is stored
    /// for it.
    ///
    /// CAUTION: destructive. The files are deleted immediately, while the anchor is written on
    /// commit. The caller moves the stage and prune checkpoints to `pivot` in the same commit and
    /// must be able to resume if the process stops between the static file and database commits.
    /// Errors unless storage v2 is enabled.
    pub fn anchor_pruned_static_files(&self, pivot: BlockNumber) -> ProviderResult<()> {
        if !self.cached_storage_settings().storage_v2 {
            return Err(ProviderError::other(StaticFileWriterError::new(
                "pruned anchor requires storage v2",
            )))
        }
        let static_files = self.static_file_provider();
        for segment in StaticFileSegment::iter().filter(|segment| !segment.is_headers()) {
            static_files.delete_segment(segment)?;
            static_files.get_writer(pivot, segment)?.initialize_pruned_anchor(pivot)?;
        }
        // The pivot's own body is never stored, so reads of `pivot` find nothing while blocks
        // below it are reported as expired.
        static_files.set_earliest_history_height(pivot);
        Ok(())
    }
}

impl<TX: DbTx, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Rejects advances of either the Finish block number or its state/trie frontier while a
    /// persisted snap attempt is unverified. A missing partial frontier equals the block
    /// number, so clearing it can advance state even when the block number stays put or rewinds.
    /// Updates that advance neither frontier are allowed.
    fn ensure_finish_may_advance(&self, proposed: &StageCheckpoint) -> ProviderResult<()> {
        let current = self.get_stage_checkpoint(StageId::Finish)?.unwrap_or_default();
        let state_trie_frontier = |checkpoint: &StageCheckpoint| {
            checkpoint
                .finish_stage_checkpoint()
                .and_then(|finish| finish.partial_state_trie())
                .unwrap_or(checkpoint.block_number)
        };
        if proposed.block_number <= current.block_number &&
            state_trie_frontier(proposed) <= state_trie_frontier(&current)
        {
            return Ok(())
        }
        match self.snap_attempt()? {
            Some(attempt) if !attempt.is_verified() => {
                Err(ProviderError::UnverifiedSnapState { attempt: attempt.id().into() })
            }
            _ => Ok(()),
        }
    }

    /// Refuses snap sync on a database without the hashed state layout it downloads into.
    pub fn ensure_snap_sync_layout(&self) -> ProviderResult<()> {
        if self.cached_storage_settings().use_hashed_state() {
            Ok(())
        } else {
            Err(ProviderError::SnapStorageLayoutUnsupported)
        }
    }

    /// Returns whether snap sync bootstraps this database: an attempt is left to finish or
    /// replace, or nothing has executed past genesis.
    ///
    /// Call this after genesis is initialized: until then the cached settings fall back to the
    /// legacy layout and no execution checkpoint exists.
    pub fn snap_bootstraps(&self) -> ProviderResult<bool> {
        if let Some(attempt) = self.snap_attempt()? {
            return Ok(!attempt.is_verified())
        }
        let genesis = self.chain_spec().genesis_header().number();
        Ok(self
            .get_stage_checkpoint(StageId::Execution)?
            .is_none_or(|checkpoint| checkpoint.block_number == genesis))
    }

    /// Refuses a database the selected sync can't continue: snap needs the hashed state layout
    /// when it bootstraps, and only snap can finish or replace an unverified snap attempt.
    ///
    /// Call this after genesis is initialized, see [`Self::snap_bootstraps`].
    pub fn ensure_sync_mode(&self, snap_enabled: bool) -> ProviderResult<()> {
        if snap_enabled {
            return if self.snap_bootstraps()? { self.ensure_snap_sync_layout() } else { Ok(()) }
        }
        match self.snap_attempt()? {
            Some(attempt) if !attempt.is_verified() => {
                Err(ProviderError::SnapStateRequiresSnapSync { attempt: attempt.id().into() })
            }
            _ => Ok(()),
        }
    }
}

impl<TX: DbTx, N: NodeTypes> AccountReader for DatabaseProvider<TX, N> {
    fn basic_account(&self, address: &Address) -> ProviderResult<Option<Account>> {
        if self.cached_storage_settings().use_hashed_state() {
            let hashed_address = keccak256(address);
            Ok(self.tx.get_by_encoded_key::<tables::HashedAccounts>(&hashed_address)?)
        } else {
            Ok(self.tx.get_by_encoded_key::<tables::PlainAccountState>(address)?)
        }
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> AccountExtReader for DatabaseProvider<TX, N> {
    fn changed_accounts_with_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<BTreeSet<Address>> {
        let mut reader = EitherReader::new_account_changesets(self)?;

        reader.changed_accounts_with_range(range)
    }

    fn basic_accounts(
        &self,
        iter: impl IntoIterator<Item = Address>,
    ) -> ProviderResult<Vec<(Address, Option<Account>)>> {
        if self.cached_storage_settings().use_hashed_state() {
            let mut hashed_accounts = self.tx.cursor_read::<tables::HashedAccounts>()?;
            Ok(iter
                .into_iter()
                .map(|address| {
                    let hashed_address = keccak256(address);
                    hashed_accounts.seek_exact(hashed_address).map(|a| (address, a.map(|(_, v)| v)))
                })
                .collect::<Result<Vec<_>, _>>()?)
        } else {
            let mut plain_accounts = self.tx.cursor_read::<tables::PlainAccountState>()?;
            Ok(iter
                .into_iter()
                .map(|address| {
                    plain_accounts.seek_exact(address).map(|a| (address, a.map(|(_, v)| v)))
                })
                .collect::<Result<Vec<_>, _>>()?)
        }
    }

    fn changed_accounts_and_blocks_with_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<BTreeMap<Address, Vec<u64>>> {
        let highest_static_block = self
            .static_file_provider
            .get_highest_static_file_block(StaticFileSegment::AccountChangeSets);

        if let Some(highest) = highest_static_block &&
            self.cached_storage_settings().storage_v2
        {
            let start = *range.start();
            let static_end = (*range.end()).min(highest);

            let mut changed_accounts_and_blocks: BTreeMap<_, Vec<u64>> = BTreeMap::default();
            if start <= static_end {
                for block in start..=static_end {
                    let block_changesets = self.account_block_changeset(block)?;
                    for changeset in block_changesets {
                        changed_accounts_and_blocks
                            .entry(changeset.address)
                            .or_default()
                            .push(block);
                    }
                }
            }

            Ok(changed_accounts_and_blocks)
        } else {
            let mut changeset_cursor = self.tx.cursor_read::<tables::AccountChangeSets>()?;

            let account_transitions = changeset_cursor.walk_range(range)?.try_fold(
                BTreeMap::new(),
                |mut accounts: BTreeMap<Address, Vec<u64>>, entry| -> ProviderResult<_> {
                    let (index, account) = entry?;
                    accounts.entry(account.address).or_default().push(index);
                    Ok(accounts)
                },
            )?;

            Ok(account_transitions)
        }
    }
}

impl<TX: DbTx, N: NodeTypes> StorageChangeSetReader for DatabaseProvider<TX, N> {
    fn storage_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<(BlockNumberAddress, StorageEntry)>> {
        if self.cached_storage_settings().storage_v2 {
            self.static_file_provider.storage_changeset(block_number)
        } else {
            let range = block_number..=block_number;
            let storage_range = BlockNumberAddress::range(range);
            self.tx
                .cursor_dup_read::<tables::StorageChangeSets>()?
                .walk_range(storage_range)?
                .map(|r| {
                    let (bna, entry) = r?;
                    Ok((bna, entry))
                })
                .collect()
        }
    }

    fn get_storage_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
        storage_key: B256,
    ) -> ProviderResult<Option<StorageEntry>> {
        if self.cached_storage_settings().storage_v2 {
            self.static_file_provider.get_storage_before_block(block_number, address, storage_key)
        } else {
            Ok(self
                .tx
                .cursor_dup_read::<tables::StorageChangeSets>()?
                .seek_by_key_subkey(BlockNumberAddress((block_number, address)), storage_key)?
                .filter(|entry| entry.key == storage_key))
        }
    }

    fn storage_changesets_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumberAddress, StorageEntry)>> {
        let mut changesets = Vec::new();
        self.for_each_storage_changeset(range, |block_address, entry| {
            changesets.push((block_address, entry))
        })?;
        Ok(changesets)
    }

    fn for_each_storage_changeset(
        &self,
        range: impl RangeBounds<BlockNumber>,
        mut f: impl FnMut(BlockNumberAddress, StorageEntry),
    ) -> ProviderResult<()> {
        if self.cached_storage_settings().storage_v2 {
            self.static_file_provider.for_each_storage_changeset(range, f)
        } else {
            let mut cursor = self.tx.cursor_dup_read::<tables::StorageChangeSets>()?;
            for entry in cursor.walk_range(BlockNumberAddressRange::from(range))? {
                let (block_address, storage_entry) = entry?;
                f(block_address, storage_entry);
            }
            Ok(())
        }
    }

    fn lowest_storage_changeset_block(&self) -> ProviderResult<Option<BlockNumber>> {
        // Only storage v2 keeps changesets in static files.
        if !self.cached_storage_settings().storage_v2 {
            return Ok(None)
        }
        Ok(self
            .static_file_provider
            .get_lowest_range_start(StaticFileSegment::StorageChangeSets)
            .filter(|&block| block > 0))
    }
}

impl<TX: DbTx, N: NodeTypes> ChangeSetReader for DatabaseProvider<TX, N> {
    fn account_block_changeset(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<Vec<AccountBeforeTx>> {
        if self.cached_storage_settings().storage_v2 {
            let static_changesets =
                self.static_file_provider.account_block_changeset(block_number)?;
            Ok(static_changesets)
        } else {
            let range = block_number..=block_number;
            self.tx
                .cursor_read::<tables::AccountChangeSets>()?
                .walk_range(range)?
                .map(|result| -> ProviderResult<_> {
                    let (_, account_before) = result?;
                    Ok(account_before)
                })
                .collect()
        }
    }

    fn get_account_before_block(
        &self,
        block_number: BlockNumber,
        address: Address,
    ) -> ProviderResult<Option<AccountBeforeTx>> {
        if self.cached_storage_settings().storage_v2 {
            Ok(self.static_file_provider.get_account_before_block(block_number, address)?)
        } else {
            self.tx
                .cursor_dup_read::<tables::AccountChangeSets>()?
                .seek_by_key_subkey(block_number, address)?
                .filter(|acc| acc.address == address)
                .map(Ok)
                .transpose()
        }
    }

    fn account_changesets_range(
        &self,
        range: impl core::ops::RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<(BlockNumber, AccountBeforeTx)>> {
        let mut changesets = Vec::new();
        self.for_each_account_changeset(range, |block_number, changeset| {
            changesets.push((block_number, changeset))
        })?;
        Ok(changesets)
    }

    fn for_each_account_changeset(
        &self,
        range: impl RangeBounds<BlockNumber>,
        mut f: impl FnMut(BlockNumber, AccountBeforeTx),
    ) -> ProviderResult<()> {
        if self.cached_storage_settings().storage_v2 {
            self.static_file_provider.for_each_account_changeset(range, f)
        } else {
            let range = changeset_block_range(range, BlockNumber::MAX);
            if range.is_empty() {
                return Ok(())
            }
            let mut cursor = self.tx.cursor_read::<tables::AccountChangeSets>()?;
            for entry in cursor.walk_range(range)? {
                let (block_number, changeset) = entry?;
                f(block_number, changeset);
            }
            Ok(())
        }
    }

    fn lowest_account_changeset_block(&self) -> ProviderResult<Option<BlockNumber>> {
        // Only storage v2 keeps changesets in static files.
        if !self.cached_storage_settings().storage_v2 {
            return Ok(None)
        }
        Ok(self
            .static_file_provider
            .get_lowest_range_start(StaticFileSegment::AccountChangeSets)
            .filter(|&block| block > 0))
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Returns the `RocksDB` snapshot used for history lookups, creating it on first use.
    ///
    /// A reading provider serves a single request, so one snapshot is created for all of its
    /// history lookups instead of one per lookup. The snapshot also caches the raw iterator of
    /// each history column family, which is what makes repeated lookups cheap. The storage
    /// settings are read once here as well, so a lookup does not take the settings lock.
    ///
    /// The snapshot and its iterators pin the `RocksDB` snapshot and the SST files and memtables
    /// they were created on until the provider is dropped, the same way the provider's MDBX read
    /// transaction pins its pages. Provider lifetimes are request or job scoped, and a provider
    /// whose MDBX transaction hits the read-transaction timeout errors on every later read and is
    /// dropped by its caller, so that timeout bounds the `RocksDB` retention as well.
    fn history_rocksdb_snapshot(&self) -> Option<&RocksReadSnapshot<'_>> {
        self.rocksdb_history_snapshot
            .get_or_init(|| {
                self.cached_storage_settings()
                    .storage_v2
                    .then(|| self.rocksdb_provider.owned_snapshot())
            })
            .as_ref()
            .map(OwnedRocksReadSnapshot::as_snapshot)
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> HistoryReader for DatabaseProvider<TX, N> {
    fn account_history_info(
        &self,
        address: Address,
        block_number: BlockNumber,
        lowest_available_block_number: Option<BlockNumber>,
    ) -> ProviderResult<HistoryInfo> {
        let visible_tip = self.best_block_number()?;
        let mut reader = EitherReader::new_accounts_history(self, self.history_rocksdb_snapshot())?;
        reader
            .account_history_info(address, block_number, lowest_available_block_number, visible_tip)
            .map(Into::into)
    }

    fn storage_history_info(
        &self,
        address: Address,
        storage_key: B256,
        block_number: BlockNumber,
        lowest_available_block_number: Option<BlockNumber>,
    ) -> ProviderResult<HistoryInfo> {
        let visible_tip = self.best_block_number()?;
        let mut reader = EitherReader::new_storages_history(self, self.history_rocksdb_snapshot())?;
        reader
            .storage_history_info(
                address,
                storage_key,
                block_number,
                lowest_available_block_number,
                visible_tip,
            )
            .map(Into::into)
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> HeaderSyncGapProvider
    for DatabaseProvider<TX, N>
{
    type Header = HeaderTy<N>;

    fn local_tip_header(
        &self,
        highest_uninterrupted_block: BlockNumber,
    ) -> ProviderResult<SealedHeader<Self::Header>> {
        let static_file_provider = self.static_file_provider();

        // Make sure Headers static file is at the same height. If it's further, this
        // input execution was interrupted previously and we need to unwind the static file.
        let next_static_file_block_num = static_file_provider
            .get_highest_static_file_block(StaticFileSegment::Headers)
            .map(|id| id + 1)
            .unwrap_or_default();
        let next_block = highest_uninterrupted_block + 1;

        match next_static_file_block_num.cmp(&next_block) {
            // The node shutdown between an executed static file commit and before the database
            // commit, so we need to unwind the static files.
            Ordering::Greater => {
                let mut static_file_producer =
                    static_file_provider.latest_writer(StaticFileSegment::Headers)?;
                static_file_producer.prune_headers(next_static_file_block_num - next_block)?;
                // Since this is a database <-> static file inconsistency, we commit the change
                // straight away.
                static_file_producer.commit()?
            }
            Ordering::Less => {
                // There's either missing or corrupted files.
                return Err(ProviderError::HeaderNotFound(next_static_file_block_num.into()))
            }
            Ordering::Equal => {}
        }

        let local_head = static_file_provider
            .sealed_header(highest_uninterrupted_block)?
            .ok_or_else(|| ProviderError::HeaderNotFound(highest_uninterrupted_block.into()))?;

        Ok(local_head)
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> HeaderProvider for DatabaseProvider<TX, N> {
    type Header = HeaderTy<N>;

    fn header(&self, block_hash: BlockHash) -> ProviderResult<Option<Self::Header>> {
        if let Some(num) = self.block_number(block_hash)? {
            Ok(self.header_by_number(num)?)
        } else {
            Ok(None)
        }
    }

    fn header_by_number(&self, num: BlockNumber) -> ProviderResult<Option<Self::Header>> {
        self.static_file_provider.header_by_number(num)
    }

    fn headers_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Self::Header>> {
        self.static_file_provider.headers_range(range)
    }

    fn sealed_header(
        &self,
        number: BlockNumber,
    ) -> ProviderResult<Option<SealedHeader<Self::Header>>> {
        self.static_file_provider.sealed_header(number)
    }

    fn sealed_headers_while(
        &self,
        range: impl RangeBounds<BlockNumber>,
        predicate: impl FnMut(&SealedHeader<Self::Header>) -> bool,
    ) -> ProviderResult<Vec<SealedHeader<Self::Header>>> {
        self.static_file_provider.sealed_headers_while(range, predicate)
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> reth_storage_api::DurableBlockReader
    for DatabaseProvider<TX, N>
{
}

impl<TX: DbTx + 'static, N: NodeTypes> BlockHashReader for DatabaseProvider<TX, N> {
    fn block_hash(&self, number: u64) -> ProviderResult<Option<B256>> {
        self.static_file_provider.block_hash(number)
    }

    fn canonical_hashes_range(
        &self,
        start: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<Vec<B256>> {
        self.static_file_provider.canonical_hashes_range(start, end)
    }
}

impl<TX: DbTx, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Only a checkpoint the downloader verified against the restored files bounds reads. Older
    /// downloads could record their tip as pruned with its bodies retained, so without that
    /// marker a checkpoint inside the transaction files is reported where the files start.
    /// The original pruning progress is kept for writes.
    fn bodies_checkpoint_for_reads(
        &self,
        mut checkpoint: PruneCheckpoint,
    ) -> ProviderResult<PruneCheckpoint> {
        let first = self.static_file_provider.earliest_history_height();
        // Snap sync has no body indices at its pivot, which stays unavailable.
        if let Some(block) = checkpoint.block_number &&
            block >= first &&
            self.tx.get::<tables::Metadata>(keys::VERIFIED_SNAPSHOT_BODIES.to_owned())?.is_none() &&
            self.tx.get::<tables::BlockBodyIndices>(block)?.is_some()
        {
            checkpoint.block_number = first.checked_sub(1);
            checkpoint.tx_number = self
                .tx
                .get::<tables::BlockBodyIndices>(first)?
                .and_then(|indices| indices.first_tx_num().checked_sub(1));
        }
        Ok(checkpoint)
    }

    /// Returns the first block with an available body, given the stored Bodies checkpoint.
    fn earliest_body_block(
        &self,
        checkpoint: Option<PruneCheckpoint>,
    ) -> ProviderResult<BlockNumber> {
        let first_file_block = self.static_file_provider.earliest_history_height();
        // A download keeps body indices at the pruned tip and anchors its transaction file
        // there for the next append. Snap sync has no body indices at its pivot.
        let earliest = if let Some(checkpoint) = checkpoint &&
            let Some(pruned) = self.bodies_checkpoint_for_reads(checkpoint)?.block_number &&
            pruned >= first_file_block &&
            self.tx.get::<tables::BlockBodyIndices>(pruned)?.is_some()
        {
            pruned.saturating_add(1)
        } else {
            first_file_block
        };
        Ok(earliest)
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> BlockNumReader for DatabaseProvider<TX, N> {
    fn chain_info(&self) -> ProviderResult<ChainInfo> {
        let best_number = self.best_block_number()?;
        let best_hash = self.block_hash(best_number)?.unwrap_or_default();
        Ok(ChainInfo { best_hash, best_number })
    }

    fn best_block_number(&self) -> ProviderResult<BlockNumber> {
        // The best block number is tracked via the finished stage which gets updated in the same tx
        // when new blocks committed
        Ok(self
            .get_stage_checkpoint(StageId::Finish)?
            .map(|checkpoint| checkpoint.block_number)
            .unwrap_or_default())
    }

    fn last_block_number(&self) -> ProviderResult<BlockNumber> {
        self.static_file_provider.last_block_number()
    }

    fn earliest_block_number(&self) -> ProviderResult<BlockNumber> {
        self.earliest_body_block(self.get_prune_checkpoint(PruneSegment::Bodies)?)
    }

    fn block_number(&self, hash: B256) -> ProviderResult<Option<BlockNumber>> {
        Ok(self.tx.get::<tables::HeaderNumbers>(hash)?)
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> BlockReader for DatabaseProvider<TX, N> {
    type Block = BlockTy<N>;

    fn find_block_by_hash(
        &self,
        hash: B256,
        source: BlockSource,
    ) -> ProviderResult<Option<Self::Block>> {
        if source.is_canonical() {
            self.block(hash.into())
        } else {
            Ok(None)
        }
    }

    /// Returns the block with matching number from database.
    ///
    /// If the header for this block is not found, this returns `None`.
    /// If the header is found, but the transactions either do not exist, or are not indexed, this
    /// will return None.
    ///
    /// Returns an error if the requested block is below the earliest available history.
    fn block(&self, id: BlockHashOrNumber) -> ProviderResult<Option<Self::Block>> {
        if let Some(number) = self.convert_hash_or_number(id)? {
            self.ensure_body_available(number)?;

            let Some(header) = self.header_by_number(number)? else { return Ok(None) };

            // If the body indices are not found, this means that the transactions either do not
            // exist in the database yet, or they do exit but are not indexed.
            // If they exist but are not indexed, we don't have enough
            // information to return the block anyways, so we return `None`.
            let Some(transactions) = self.transactions_by_block(number.into())? else {
                return Ok(None)
            };

            let body = self
                .storage
                .reader()
                .read_block_bodies(self, vec![(&header, transactions)])?
                .pop()
                .ok_or(ProviderError::InvalidStorageOutput)?;

            return Ok(Some(Self::Block::new(header, body)))
        }

        Ok(None)
    }

    fn pending_block(&self) -> ProviderResult<Option<Arc<RecoveredBlock<Self::Block>>>> {
        Ok(None)
    }

    fn pending_block_and_receipts(
        &self,
    ) -> ProviderResult<Option<RecoveredBlockAndExecutionOutput<Self::Block, Self::Receipt>>> {
        Ok(None)
    }

    /// Returns the block with senders with matching number or hash from database.
    ///
    /// **NOTE: The transactions have invalid hashes, since they would need to be calculated on the
    /// spot, and we want fast querying.**
    ///
    /// If the header for this block is not found, this returns `None`.
    /// If the header is found, but the transactions either do not exist, or are not indexed, this
    /// will return None.
    fn recovered_block(
        &self,
        id: BlockHashOrNumber,
        transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
        self.recovered_block(
            id,
            transaction_kind,
            |block_number| self.header_by_number(block_number),
            |header, body, senders| {
                Self::Block::new(header, body)
                    // Note: we're using unchecked here because we know the block contains valid txs
                    // wrt to its height and can ignore the s value check so pre
                    // EIP-2 txs are allowed
                    .try_into_recovered_unchecked(senders)
                    .map(Some)
                    .map_err(|_| ProviderError::SenderRecoveryError)
            },
        )
    }

    fn sealed_block_with_senders(
        &self,
        id: BlockHashOrNumber,
        transaction_kind: TransactionVariant,
    ) -> ProviderResult<Option<RecoveredBlock<Self::Block>>> {
        self.recovered_block(
            id,
            transaction_kind,
            |block_number| self.sealed_header(block_number),
            |header, body, senders| {
                Self::Block::new_sealed(header, body)
                    // Note: we're using unchecked here because we know the block contains valid txs
                    // wrt to its height and can ignore the s value check so pre
                    // EIP-2 txs are allowed
                    .try_with_senders_unchecked(senders)
                    .map(Some)
                    .map_err(|_| ProviderError::SenderRecoveryError)
            },
        )
    }

    fn block_range(&self, range: RangeInclusive<BlockNumber>) -> ProviderResult<Vec<Self::Block>> {
        self.block_range(
            range,
            |range| self.headers_range(range),
            |header, body, _| Ok(Self::Block::new(header, body)),
        )
    }

    fn block_with_senders_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
        self.block_with_senders_range(
            range,
            |range| self.headers_range(range),
            |header, body, senders| {
                Self::Block::new(header, body)
                    .try_into_recovered_unchecked(senders)
                    .map_err(|_| ProviderError::SenderRecoveryError)
            },
        )
    }

    fn recovered_block_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<RecoveredBlock<Self::Block>>> {
        self.block_with_senders_range(
            range,
            |range| self.sealed_headers_range(range),
            |header, body, senders| {
                Self::Block::new_sealed(header, body)
                    .try_with_senders(senders)
                    .map_err(|_| ProviderError::SenderRecoveryError)
            },
        )
    }

    fn block_by_transaction_id(&self, id: TxNumber) -> ProviderResult<Option<BlockNumber>> {
        Ok(self
            .tx
            .cursor_read::<tables::TransactionBlocks>()?
            .seek(id)
            .map(|b| b.map(|(_, bn)| bn))?)
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> TransactionsProviderExt
    for DatabaseProvider<TX, N>
{
    /// Recovers transaction hashes by walking through `Transactions` table and
    /// calculating them in a parallel manner. Returned unsorted.
    fn transaction_hashes_by_range(
        &self,
        tx_range: Range<TxNumber>,
    ) -> ProviderResult<Vec<(TxHash, TxNumber)>> {
        self.static_file_provider.transaction_hashes_by_range(tx_range)
    }
}

// Calculates the hash of the given transaction
impl<TX: DbTx + 'static, N: NodeTypesForProvider> TransactionsProvider for DatabaseProvider<TX, N> {
    type Transaction = TxTy<N>;

    fn transaction_id(&self, tx_hash: TxHash) -> ProviderResult<Option<TxNumber>> {
        self.with_rocksdb_snapshot(|rocksdb_ref| {
            let mut reader = EitherReader::new_transaction_hash_numbers(self, rocksdb_ref)?;
            reader.get_transaction_hash_number(tx_hash)
        })
    }

    fn transaction_by_id(&self, id: TxNumber) -> ProviderResult<Option<Self::Transaction>> {
        self.static_file_provider.transaction_by_id(id)
    }

    fn transaction_by_id_unhashed(
        &self,
        id: TxNumber,
    ) -> ProviderResult<Option<Self::Transaction>> {
        self.static_file_provider.transaction_by_id_unhashed(id)
    }

    fn transaction_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Transaction>> {
        if let Some(id) = self.transaction_id(hash)? {
            Ok(self.transaction_by_id_unhashed(id)?)
        } else {
            Ok(None)
        }
    }

    fn transaction_by_hash_with_meta(
        &self,
        tx_hash: TxHash,
    ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta)>> {
        Ok(self
            .transaction_by_hash_with_meta_and_id(tx_hash)?
            .map(|(transaction, meta, _)| (transaction, meta)))
    }

    fn transaction_by_hash_with_meta_and_sender(
        &self,
        tx_hash: TxHash,
    ) -> ProviderResult<Option<(Self::Transaction, TransactionMeta, Option<Address>)>> {
        let Some((transaction, meta, transaction_id)) =
            self.transaction_by_hash_with_meta_and_id(tx_hash)?
        else {
            return Ok(None)
        };
        Ok(Some((transaction, meta, self.transaction_sender(transaction_id)?)))
    }

    fn transactions_by_block(
        &self,
        id: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Transaction>>> {
        if let Some(block_number) = self.convert_hash_or_number(id)? &&
            let Some(body) = self.block_body_indices(block_number)?
        {
            let tx_range = body.tx_num_range();
            return if tx_range.is_empty() {
                Ok(Some(Vec::new()))
            } else {
                self.transactions_by_tx_range(tx_range).map(Some)
            }
        }
        Ok(None)
    }

    fn transactions_by_block_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Transaction>>> {
        let range = to_range(range);

        self.block_body_indices_range(range.start..=range.end.saturating_sub(1))?
            .into_iter()
            .map(|body| {
                let tx_num_range = body.tx_num_range();
                if tx_num_range.is_empty() {
                    Ok(Vec::new())
                } else {
                    self.transactions_by_tx_range(tx_num_range)
                }
            })
            .collect()
    }

    fn transactions_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Transaction>> {
        self.static_file_provider.transactions_by_tx_range(range)
    }

    fn senders_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Address>> {
        if EitherWriterDestination::senders(self).is_static_file() {
            self.static_file_provider.senders_by_tx_range(range)
        } else {
            self.cursor_read_collect::<tables::TransactionSenders>(range)
        }
    }

    fn transaction_sender(&self, id: TxNumber) -> ProviderResult<Option<Address>> {
        if EitherWriterDestination::senders(self).is_static_file() {
            self.static_file_provider.transaction_sender(id)
        } else {
            Ok(self.tx.get::<tables::TransactionSenders>(id)?)
        }
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> DatabaseProvider<TX, N> {
    /// Returns the transaction with the metadata of the block it was mined in, and its id.
    fn transaction_by_hash_with_meta_and_id(
        &self,
        tx_hash: TxHash,
    ) -> ProviderResult<Option<(TxTy<N>, TransactionMeta, TxNumber)>> {
        if let Some(transaction_id) = self.transaction_id(tx_hash)? &&
            let Some(transaction) = self.transaction_by_id_unhashed(transaction_id)? &&
            let Some(block_number) = self.block_by_transaction_id(transaction_id)? &&
            let Some(sealed_header) = self.sealed_header(block_number)?
        {
            let (header, block_hash) = sealed_header.split();
            if let Some(block_body) = self.block_body_indices(block_number)? {
                // the index of the tx in the block is the offset:
                // len([start..tx_id])
                // NOTE: `transaction_id` is always `>=` the block's first
                // index
                let index = transaction_id - block_body.first_tx_num();

                let meta = TransactionMeta {
                    tx_hash,
                    index,
                    block_hash,
                    block_number,
                    base_fee: header.base_fee_per_gas(),
                    excess_blob_gas: header.excess_blob_gas(),
                    timestamp: header.timestamp(),
                };

                return Ok(Some((transaction, meta, transaction_id)))
            }
        }

        Ok(None)
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> ReceiptProvider for DatabaseProvider<TX, N> {
    type Receipt = ReceiptTy<N>;

    fn receipt(&self, id: TxNumber) -> ProviderResult<Option<Self::Receipt>> {
        self.static_file_provider.get_with_static_file_or_database(
            StaticFileSegment::Receipts,
            id,
            |static_file| static_file.receipt(id),
            || Ok(self.tx.get::<tables::Receipts<Self::Receipt>>(id)?),
        )
    }

    fn receipt_by_hash(&self, hash: TxHash) -> ProviderResult<Option<Self::Receipt>> {
        if let Some(id) = self.transaction_id(hash)? {
            self.receipt(id)
        } else {
            Ok(None)
        }
    }

    fn receipts_by_block(
        &self,
        block: BlockHashOrNumber,
    ) -> ProviderResult<Option<Vec<Self::Receipt>>> {
        if let Some(number) = self.convert_hash_or_number(block)? &&
            let Some(body) = self.block_body_indices(number)?
        {
            let tx_range = body.tx_num_range();
            return if tx_range.is_empty() {
                Ok(Some(Vec::new()))
            } else {
                let receipts = self.receipts_by_tx_range(tx_range)?;

                if receipts.len() != body.tx_count as usize {
                    return Ok(None)
                }

                Ok(Some(receipts))
            }
        }
        Ok(None)
    }

    fn receipts_by_tx_range(
        &self,
        range: impl RangeBounds<TxNumber>,
    ) -> ProviderResult<Vec<Self::Receipt>> {
        self.static_file_provider.get_range_with_static_file_or_database(
            StaticFileSegment::Receipts,
            to_range(range),
            |static_file, range, _| static_file.receipts_by_tx_range(range),
            |range, _| self.cursor_read_collect::<tables::Receipts<Self::Receipt>>(range),
            |_| true,
        )
    }

    fn receipts_by_block_range(
        &self,
        block_range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<Vec<Self::Receipt>>> {
        if block_range.is_empty() {
            return Ok(Vec::new());
        }

        // collect block body indices for each block in the range
        let range_len = block_range.end().saturating_sub(*block_range.start()) as usize + 1;
        let mut block_body_indices = Vec::with_capacity(range_len);
        for block_num in block_range {
            if let Some(indices) = self.block_body_indices(block_num)? {
                block_body_indices.push(indices);
            } else {
                // use default indices for missing blocks (empty block)
                block_body_indices.push(StoredBlockBodyIndices::default());
            }
        }

        if block_body_indices.is_empty() {
            return Ok(Vec::new());
        }

        // find blocks with transactions to determine transaction range
        let non_empty_blocks: Vec<_> =
            block_body_indices.iter().filter(|indices| indices.tx_count > 0).collect();

        if non_empty_blocks.is_empty() {
            // all blocks are empty
            return Ok(vec![Vec::new(); block_body_indices.len()]);
        }

        // calculate the overall transaction range
        let first_tx = non_empty_blocks[0].first_tx_num();
        let last_tx = non_empty_blocks[non_empty_blocks.len() - 1].last_tx_num();

        // fetch all receipts in the transaction range
        let all_receipts = self.receipts_by_tx_range(first_tx..=last_tx)?;
        let mut receipts_iter = all_receipts.into_iter();

        // distribute receipts to their respective blocks
        let mut result = Vec::with_capacity(block_body_indices.len());
        for indices in &block_body_indices {
            if indices.tx_count == 0 {
                result.push(Vec::new());
            } else {
                let block_receipts =
                    receipts_iter.by_ref().take(indices.tx_count as usize).collect();
                result.push(block_receipts);
            }
        }

        Ok(result)
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> BlockBodyIndicesProvider
    for DatabaseProvider<TX, N>
{
    fn block_body_indices(&self, num: u64) -> ProviderResult<Option<StoredBlockBodyIndices>> {
        Ok(self.tx.get::<tables::BlockBodyIndices>(num)?)
    }

    fn block_body_indices_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<Vec<StoredBlockBodyIndices>> {
        self.cursor_read_collect::<tables::BlockBodyIndices>(range)
    }
}

impl<TX: DbTx, N: NodeTypes> StageCheckpointReader for DatabaseProvider<TX, N> {
    fn get_stage_checkpoint(&self, id: StageId) -> ProviderResult<Option<StageCheckpoint>> {
        Ok(if let Some(encoded) = id.get_pre_encoded() {
            self.tx.get_by_encoded_key::<tables::StageCheckpoints>(encoded)?
        } else {
            self.tx.get::<tables::StageCheckpoints>(id.to_string())?
        })
    }

    /// Get stage checkpoint progress.
    fn get_stage_checkpoint_progress(&self, id: StageId) -> ProviderResult<Option<Vec<u8>>> {
        Ok(self.tx.get::<tables::StageCheckpointProgresses>(id.to_string())?)
    }

    fn get_all_checkpoints(&self) -> ProviderResult<Vec<(String, StageCheckpoint)>> {
        self.tx
            .cursor_read::<tables::StageCheckpoints>()?
            .walk(None)?
            .collect::<Result<Vec<(String, StageCheckpoint)>, _>>()
            .map_err(ProviderError::Database)
    }
}

impl<TX: DbTxMut + DbTx, N: NodeTypes> StageCheckpointWriter for DatabaseProvider<TX, N> {
    /// Save stage checkpoint.
    fn save_stage_checkpoint(
        &self,
        id: StageId,
        checkpoint: StageCheckpoint,
    ) -> ProviderResult<()> {
        if id.is_finish() {
            self.ensure_finish_may_advance(&checkpoint)?;
        }
        Ok(self.tx.put::<tables::StageCheckpoints>(id.to_string(), checkpoint)?)
    }

    /// Save stage checkpoint progress.
    fn save_stage_checkpoint_progress(
        &self,
        id: StageId,
        checkpoint: Vec<u8>,
    ) -> ProviderResult<()> {
        Ok(self.tx.put::<tables::StageCheckpointProgresses>(id.to_string(), checkpoint)?)
    }

    #[instrument(level = "debug", target = "providers::db", skip_all)]
    fn update_pipeline_stages(
        &self,
        block_number: BlockNumber,
        drop_stage_checkpoint: bool,
    ) -> ProviderResult<()> {
        let current = self.get_stage_checkpoint(StageId::Finish)?.unwrap_or_default();
        let proposed = StageCheckpoint {
            block_number,
            ..if drop_stage_checkpoint { Default::default() } else { current }
        };
        self.ensure_finish_may_advance(&proposed)?;

        // iterate over all existing stages in the table and update its progress.
        let mut cursor = self.tx.cursor_write::<tables::StageCheckpoints>()?;
        for stage_id in StageId::ALL {
            let (_, checkpoint) = cursor.seek_exact(stage_id.to_string())?.unwrap_or_default();
            cursor.upsert(
                stage_id.to_string(),
                &StageCheckpoint {
                    block_number,
                    ..if drop_stage_checkpoint { Default::default() } else { checkpoint }
                },
            )?;
        }

        Ok(())
    }
}

impl<TX: DbTxMut + DbTx, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Updates pipeline checkpoints after an unwind while preserving an explicitly lagging
    /// state/trie frontier.
    fn update_pipeline_stages_after_unwind(
        &self,
        block_number: BlockNumber,
    ) -> ProviderResult<PersistenceFrontiers> {
        let partial_state_trie = self
            .get_stage_checkpoint(StageId::Finish)?
            .map(|checkpoint| {
                checkpoint
                    .finish_stage_checkpoint()
                    .and_then(|finish| finish.partial_state_trie())
                    .unwrap_or(checkpoint.block_number)
            })
            .unwrap_or(block_number)
            .min(block_number);

        self.update_pipeline_stages(block_number, true)?;
        if partial_state_trie < block_number {
            self.save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(block_number).with_finish_stage_checkpoint(FinishCheckpoint {
                    partial_state_trie: Some(partial_state_trie),
                }),
            )?;
        }

        Ok(PersistenceFrontiers { db_tip: block_number, partial_state_trie })
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> StorageReader for DatabaseProvider<TX, N> {
    fn plain_state_storages(
        &self,
        addresses_with_keys: impl IntoIterator<Item = (Address, impl IntoIterator<Item = B256>)>,
    ) -> ProviderResult<Vec<(Address, Vec<StorageEntry>)>> {
        if self.cached_storage_settings().use_hashed_state() {
            let mut hashed_storage = self.tx.cursor_dup_read::<tables::HashedStorages>()?;

            addresses_with_keys
                .into_iter()
                .map(|(address, storage)| {
                    let hashed_address = keccak256(address);
                    storage
                        .into_iter()
                        .map(|key| -> ProviderResult<_> {
                            let hashed_key = keccak256(key);
                            let value = hashed_storage
                                .seek_by_key_subkey(hashed_address, hashed_key)?
                                .filter(|v| v.key == hashed_key)
                                .map(|v| v.value)
                                .unwrap_or_default();
                            Ok(StorageEntry { key, value })
                        })
                        .collect::<ProviderResult<Vec<_>>>()
                        .map(|storage| (address, storage))
                })
                .collect::<ProviderResult<Vec<(_, _)>>>()
        } else {
            let mut plain_storage = self.tx.cursor_dup_read::<tables::PlainStorageState>()?;

            addresses_with_keys
                .into_iter()
                .map(|(address, storage)| {
                    storage
                        .into_iter()
                        .map(|key| -> ProviderResult<_> {
                            Ok(plain_storage
                                .seek_by_key_subkey(address, key)?
                                .filter(|v| v.key == key)
                                .unwrap_or_else(|| StorageEntry { key, value: Default::default() }))
                        })
                        .collect::<ProviderResult<Vec<_>>>()
                        .map(|storage| (address, storage))
                })
                .collect::<ProviderResult<Vec<(_, _)>>>()
        }
    }

    fn changed_storages_with_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<BTreeMap<Address, BTreeSet<B256>>> {
        if self.cached_storage_settings().storage_v2 {
            self.storage_changesets_range(range)?.into_iter().try_fold(
                BTreeMap::new(),
                |mut accounts: BTreeMap<Address, BTreeSet<B256>>, entry| {
                    let (BlockNumberAddress((_, address)), storage_entry) = entry;
                    accounts.entry(address).or_default().insert(storage_entry.key);
                    Ok(accounts)
                },
            )
        } else {
            self.tx
                .cursor_read::<tables::StorageChangeSets>()?
                .walk_range(BlockNumberAddress::range(range))?
                // fold all storages and save its old state so we can remove it from HashedStorage
                // it is needed as it is dup table.
                .try_fold(
                    BTreeMap::new(),
                    |mut accounts: BTreeMap<Address, BTreeSet<B256>>, entry| {
                        let (BlockNumberAddress((_, address)), storage_entry) = entry?;
                        accounts.entry(address).or_default().insert(storage_entry.key);
                        Ok(accounts)
                    },
                )
        }
    }

    fn changed_storages_and_blocks_with_range(
        &self,
        range: RangeInclusive<BlockNumber>,
    ) -> ProviderResult<BTreeMap<(Address, B256), Vec<u64>>> {
        if self.cached_storage_settings().storage_v2 {
            self.storage_changesets_range(range)?.into_iter().try_fold(
                BTreeMap::new(),
                |mut storages: BTreeMap<(Address, B256), Vec<u64>>, (index, storage)| {
                    storages
                        .entry((index.address(), storage.key))
                        .or_default()
                        .push(index.block_number());
                    Ok(storages)
                },
            )
        } else {
            let mut changeset_cursor = self.tx.cursor_read::<tables::StorageChangeSets>()?;

            let storage_changeset_lists =
                changeset_cursor.walk_range(BlockNumberAddress::range(range))?.try_fold(
                    BTreeMap::new(),
                    |mut storages: BTreeMap<(Address, B256), Vec<u64>>,
                     entry|
                     -> ProviderResult<_> {
                        let (index, storage) = entry?;
                        storages
                            .entry((index.address(), storage.key))
                            .or_default()
                            .push(index.block_number());
                        Ok(storages)
                    },
                )?;

            Ok(storage_changeset_lists)
        }
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypesForProvider> StateWriter
    for DatabaseProvider<TX, N>
{
    type Receipt = ReceiptTy<N>;

    #[instrument(level = "debug", target = "providers::db", skip_all)]
    fn write_state<'a>(
        &self,
        execution_outcome: impl Into<WriteStateInput<'a, Self::Receipt>>,
        is_value_known: OriginalValuesKnown,
        config: StateWriteConfig,
    ) -> ProviderResult<()> {
        let execution_outcome = execution_outcome.into();

        if self.cached_storage_settings().use_hashed_state() &&
            !config.write_receipts &&
            !config.write_account_changesets &&
            !config.write_storage_changesets
        {
            // In storage v2 with all outputs directed to static files, plain state and changesets
            // are written elsewhere. Only bytecodes need MDBX writes, so skip the expensive
            // to_plain_state_and_reverts conversion that iterates all accounts and storage.
            self.write_bytecodes(
                execution_outcome.state().contracts.iter().map(|(h, b)| (*h, Bytecode(b.clone()))),
            )?;
            return Ok(());
        }

        let first_block = execution_outcome.first_block();
        let (plain_state, reverts) =
            execution_outcome.state().to_plain_state_and_reverts(is_value_known);

        self.write_state_reverts(reverts, first_block, config)?;
        self.write_state_changes(plain_state)?;

        if !config.write_receipts {
            return Ok(());
        }

        let block_count = execution_outcome.len() as u64;
        let last_block = execution_outcome.last_block();
        let block_range = first_block..=last_block;

        let tip = self.last_block_number()?.max(last_block);

        // Fetch the first transaction number for each block in the range
        let block_indices: Vec<_> = self
            .block_body_indices_range(block_range)?
            .into_iter()
            .map(|b| b.first_tx_num)
            .collect();

        // Ensure all expected blocks are present.
        if block_indices.len() < block_count as usize {
            let missing_blocks = block_count - block_indices.len() as u64;
            return Err(ProviderError::BlockBodyIndicesNotFound(
                last_block.saturating_sub(missing_blocks - 1),
            ));
        }

        let mut receipts_writer = EitherWriter::new_receipts(self, first_block)?;

        let has_contract_log_filter = !self.prune_modes.receipts_log_filter.is_empty();
        let contract_log_pruner = self.prune_modes.receipts_log_filter.group_by_block(tip, None)?;

        // All receipts from the last 128 blocks are required for blockchain tree, even with
        // [`PruneSegment::ContractLogs`].
        //
        // Receipts can only be skipped if we're dealing with legacy nodes that write them to
        // Database, OR if receipts_in_static_files is enabled but no receipts exist in static
        // files yet. Once receipts exist in static files, we must continue writing to maintain
        // continuity and have no gaps.
        let prunable_receipts = (EitherWriter::receipts_destination(self).is_database() ||
            self.static_file_provider()
                .get_highest_static_file_tx(StaticFileSegment::Receipts)
                .is_none()) &&
            PruneMode::Distance(self.minimum_pruning_distance).should_prune(first_block, tip);

        // Prepare set of addresses which logs should not be pruned.
        let mut allowed_addresses: AddressSet = AddressSet::default();
        for (_, addresses) in contract_log_pruner.range(..first_block) {
            allowed_addresses.extend(addresses.iter().copied());
        }

        for (idx, (receipts, first_tx_index)) in
            execution_outcome.receipts().zip(block_indices).enumerate()
        {
            let block_number = first_block + idx as u64;

            // Increment block number for receipts static file writer
            receipts_writer.increment_block(block_number)?;

            // Skip writing receipts if pruning configuration requires us to.
            if prunable_receipts &&
                self.prune_modes
                    .receipts
                    .is_some_and(|mode| mode.should_prune(block_number, tip))
            {
                continue
            }

            // If there are new addresses to retain after this block number, track them
            if let Some(new_addresses) = contract_log_pruner.get(&block_number) {
                allowed_addresses.extend(new_addresses.iter().copied());
            }

            for (idx, receipt) in receipts.iter().enumerate() {
                let receipt_idx = first_tx_index + idx as u64;
                // Skip writing receipt if log filter is active and it does not have any logs to
                // retain
                if prunable_receipts &&
                    has_contract_log_filter &&
                    !receipt.logs().iter().any(|log| allowed_addresses.contains(&log.address))
                {
                    continue
                }

                receipts_writer.append_receipt(receipt_idx, receipt)?;
            }
        }

        Ok(())
    }

    fn write_state_reverts(
        &self,
        reverts: PlainStateReverts,
        first_block: BlockNumber,
        config: StateWriteConfig,
    ) -> ProviderResult<()> {
        // Write storage changes
        if config.write_storage_changesets {
            tracing::trace!("Writing storage changes");
            let mut storages_cursor =
                self.tx_ref().cursor_dup_write::<tables::PlainStorageState>()?;
            for (block_index, mut storage_changes) in reverts.storage.into_iter().enumerate() {
                let block_number = first_block + block_index as BlockNumber;

                tracing::trace!(block_number, "Writing block change");
                // sort changes by address.
                sort_unstable_by_key_adaptive(&mut storage_changes, |a| a.address);
                let total_changes =
                    storage_changes.iter().map(|change| change.storage_revert.len()).sum();
                let mut changeset = Vec::with_capacity(total_changes);
                for PlainStorageRevert { address, wiped, storage_revert } in storage_changes {
                    let mut storage = storage_revert
                        .into_iter()
                        .map(|(k, v)| (B256::from(k), v))
                        .collect::<Vec<_>>();
                    // sort storage slots by key.
                    sort_unstable_by_key_adaptive(&mut storage, |a| a.0);

                    // If we are writing the primary storage wipe transition, the pre-existing
                    // storage state has to be taken from the database and written to storage
                    // history. See [StorageWipe::Primary] for more details.
                    //
                    // TODO(mediocregopher): This could be rewritten in a way which doesn't
                    // require collecting wiped entries into a Vec like this, see
                    // `write_storage_trie_changesets`.
                    let mut wiped_storage = Vec::new();
                    if wiped {
                        tracing::trace!(?address, "Wiping storage");
                        if let Some((_, entry)) = storages_cursor.seek_exact(address)? {
                            wiped_storage.push((entry.key, entry.value));
                            while let Some(entry) = storages_cursor.next_dup_val()? {
                                wiped_storage.push((entry.key, entry.value))
                            }
                        }
                    }

                    tracing::trace!(?address, ?storage, "Writing storage reverts");
                    for (key, value) in StorageRevertsIter::new(storage, wiped_storage) {
                        changeset.push(StorageBeforeTx { address, key, value });
                    }
                }

                let mut storage_changesets_writer =
                    EitherWriter::new_storage_changesets(self, block_number)?;
                storage_changesets_writer.append_storage_changeset(block_number, changeset)?;
            }
        }

        if !config.write_account_changesets {
            return Ok(());
        }

        // Write account changes
        tracing::trace!(?first_block, "Writing account changes");
        for (block_index, account_block_reverts) in reverts.accounts.into_iter().enumerate() {
            let block_number = first_block + block_index as BlockNumber;
            let changeset = account_block_reverts
                .into_iter()
                .map(|(address, info)| AccountBeforeTx { address, info: info.map(Into::into) })
                .collect::<Vec<_>>();
            let mut account_changesets_writer =
                EitherWriter::new_account_changesets(self, block_number)?;

            account_changesets_writer.append_account_changeset(block_number, changeset)?;
        }

        Ok(())
    }

    fn write_state_changes(&self, mut changes: StateChangeset) -> ProviderResult<()> {
        // sort all entries so they can be written to database in more performant way.
        // and take smaller memory footprint.
        sort_by_key_adaptive(&mut changes.accounts, |a| a.0);
        sort_by_key_adaptive(&mut changes.storage, |a| a.address);
        sort_by_key_adaptive(&mut changes.contracts, |a| a.0);

        if !self.cached_storage_settings().use_hashed_state() {
            // Write new account state
            tracing::trace!(len = changes.accounts.len(), "Writing new account state");
            if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
                if !changes.accounts.is_empty() {
                    let mut accounts_cursor =
                        mdbx_tx.cursor_write::<tables::PlainAccountState>()?;
                    let mut locked = accounts_cursor.lock_write();
                    for (address, account) in changes.accounts {
                        if let Some(account) = account {
                            locked.upsert_encoded(address.as_slice(), &account.into())?;
                        } else {
                            locked.delete_if_exists_raw(address.as_slice())?;
                        }
                    }
                }

                // Write new storage state and wipe storage if needed.
                tracing::trace!(len = changes.storage.len(), "Writing new storage state");
                if !changes.storage.is_empty() {
                    let mut storages_cursor =
                        mdbx_tx.cursor_dup_write::<tables::PlainStorageState>()?;
                    let mut locked = storages_cursor.lock_write();
                    for PlainStorageChangeset { address, wipe_storage, storage } in changes.storage
                    {
                        if wipe_storage {
                            locked.delete_all_dups_if_exists(address.as_slice())?;
                        }
                        let mut storage = storage
                            .into_iter()
                            .map(|(k, value)| (B256::from(k), value))
                            .collect::<Vec<_>>();
                        sort_unstable_by_key_adaptive(&mut storage, |a| a.0);
                        locked.write_sorted_dups_for_key(
                            address.as_slice(),
                            wipe_storage,
                            storage.into_iter().map(|(key, value)| {
                                (key, (!value.is_zero()).then_some((key, value)))
                            }),
                            |_subkey, (key, value), buf| {
                                StorageEntry { key, value }.compress_to_buf(buf);
                            },
                        )?;
                    }
                }
            } else {
                let mut accounts_cursor =
                    self.tx_ref().cursor_write::<tables::PlainAccountState>()?;
                for (address, account) in changes.accounts {
                    if let Some(account) = account {
                        tracing::trace!(?address, "Updating plain state account");
                        accounts_cursor.upsert(address, &account.into())?;
                    } else if accounts_cursor.seek_exact(address)?.is_some() {
                        tracing::trace!(?address, "Deleting plain state account");
                        accounts_cursor.delete_current()?;
                    }
                }

                tracing::trace!(len = changes.storage.len(), "Writing new storage state");
                let mut storages_cursor =
                    self.tx_ref().cursor_dup_write::<tables::PlainStorageState>()?;
                for PlainStorageChangeset { address, wipe_storage, storage } in changes.storage {
                    if wipe_storage && storages_cursor.seek_exact(address)?.is_some() {
                        storages_cursor.delete_current_duplicates()?;
                    }
                    let mut storage = storage
                        .into_iter()
                        .map(|(k, value)| StorageEntry { key: k.into(), value })
                        .collect::<Vec<_>>();
                    sort_unstable_by_key_adaptive(&mut storage, |a| a.key);

                    for entry in storage {
                        tracing::trace!(?address, ?entry.key, "Updating plain state storage");
                        if let Some(db_entry) =
                            storages_cursor.seek_by_key_subkey(address, entry.key)? &&
                            db_entry.key == entry.key
                        {
                            storages_cursor.delete_current()?;
                        }

                        if !entry.value.is_zero() {
                            storages_cursor.upsert(address, &entry)?;
                        }
                    }
                }
            }
        }

        // Write bytecode
        tracing::trace!(len = changes.contracts.len(), "Writing bytecodes");
        self.write_bytecodes(
            changes.contracts.into_iter().map(|(hash, bytecode)| (hash, Bytecode(bytecode))),
        )?;

        Ok(())
    }

    #[instrument(level = "debug", target = "providers::db", skip_all)]
    fn write_hashed_state(&self, hashed_state: &HashedPostStateSorted) -> ProviderResult<()> {
        // Write hashed account updates.
        if !hashed_state.accounts().is_empty() {
            self.write_hashed_accounts_iter(hashed_state.accounts().iter().map(|(k, v)| (k, v)))?;
        }

        // Write hashed storage changes.
        if hashed_state.account_storages().is_empty() {
            return Ok(());
        }
        let mut sorted_storages: Vec<_> = hashed_state.account_storages().iter().collect();
        sort_unstable_by_key_adaptive(&mut sorted_storages, |(key, _)| **key);

        if let Some(mdbx_tx) = as_mdbx_rw(self.tx_ref()) {
            let mut hashed_storage_cursor = mdbx_tx.cursor_dup_write::<tables::HashedStorages>()?;
            let mut locked = hashed_storage_cursor.lock_write();
            for (hashed_address, storage) in sorted_storages {
                locked.write_sorted_dups_for_key(
                    hashed_address.as_slice(),
                    false,
                    storage
                        .storage_slots_ref()
                        .iter()
                        .map(|&(slot, value)| (slot, (!value.is_zero()).then_some((slot, value)))),
                    |_subkey, (key, value), buf| {
                        StorageEntry { key, value }.compress_to_buf(buf);
                    },
                )?;
            }
        } else {
            let mut hashed_storage_cursor =
                self.tx_ref().cursor_dup_write::<tables::HashedStorages>()?;
            for (hashed_address, storage) in sorted_storages {
                for (hashed_slot, value) in storage.storage_slots_ref() {
                    let entry = StorageEntry { key: *hashed_slot, value: *value };

                    if let Some(db_entry) =
                        hashed_storage_cursor.seek_by_key_subkey(*hashed_address, entry.key)? &&
                        db_entry.key == entry.key
                    {
                        hashed_storage_cursor.delete_current()?;
                    }

                    if !entry.value.is_zero() {
                        hashed_storage_cursor.upsert(*hashed_address, &entry)?;
                    }
                }
            }
        }

        Ok(())
    }

    /// Remove the last N blocks of state.
    ///
    /// The latest state will be unwound
    ///
    /// 1. Read the retained block's [`BlockBodyIndices`][tables::BlockBodyIndices] entry to get the
    ///    first transaction id to remove.
    /// 2. Iterate over the [`StorageChangeSets`][tables::StorageChangeSets] table and the
    ///    [`AccountChangeSets`][tables::AccountChangeSets] tables in reverse order to reconstruct
    ///    the changesets.
    ///    - In order to have both the old and new values in the changesets, we also access the
    ///      plain state tables.
    /// 3. While iterating over the changeset tables, if we encounter a new account or storage slot,
    ///    we:
    ///     1. Take the old value from the changeset
    ///     2. Take the new value from the plain state
    ///     3. Save the old value to the local state
    /// 4. While iterating over the changeset tables, if we encounter an account/storage slot we
    ///    have seen before we:
    ///     1. Take the old value from the changeset
    ///     2. Take the new value from the local state
    ///     3. Set the local state to the value in the changeset
    fn remove_state_above(&self, block: BlockNumber) -> ProviderResult<()> {
        let range = block + 1..=self.last_block_number()?;

        if range.is_empty() {
            return Ok(());
        }

        // get transaction receipts
        let from_transaction_num = self.next_tx_num_after_block(block)?;

        let storage_range = BlockNumberAddress::range(range.clone());
        let storage_changeset = if self.cached_storage_settings().storage_v2 {
            let changesets = self.storage_changesets_range(range.clone())?;
            let mut changeset_writer =
                self.static_file_provider.latest_writer(StaticFileSegment::StorageChangeSets)?;
            changeset_writer.prune_storage_changesets(block)?;
            changesets
        } else {
            self.take::<tables::StorageChangeSets>(storage_range)?.into_iter().collect()
        };
        let account_changeset = if self.cached_storage_settings().storage_v2 {
            let changesets = self.account_changesets_range(range)?;
            let mut changeset_writer =
                self.static_file_provider.latest_writer(StaticFileSegment::AccountChangeSets)?;
            changeset_writer.prune_account_changesets(block)?;
            changesets
        } else {
            self.take::<tables::AccountChangeSets>(range)?
        };

        if self.cached_storage_settings().use_hashed_state() {
            let mut hashed_accounts_cursor = self.tx.cursor_write::<tables::HashedAccounts>()?;
            let mut hashed_storage_cursor = self.tx.cursor_dup_write::<tables::HashedStorages>()?;

            let (state, _) = self.populate_bundle_state_hashed(
                account_changeset,
                storage_changeset,
                &mut hashed_accounts_cursor,
                &mut hashed_storage_cursor,
            )?;

            for (address, (old_account, new_account, storage)) in &state {
                if old_account != new_account {
                    let hashed_address = keccak256(address);
                    let existing_entry = hashed_accounts_cursor.seek_exact(hashed_address)?;
                    if let Some(account) = old_account {
                        hashed_accounts_cursor.upsert(hashed_address, account)?;
                    } else if existing_entry.is_some() {
                        hashed_accounts_cursor.delete_current()?;
                    }
                }

                for (storage_key, (old_storage_value, _new_storage_value)) in storage {
                    let hashed_address = keccak256(address);
                    let hashed_storage_key = keccak256(storage_key);
                    let storage_entry =
                        StorageEntry { key: hashed_storage_key, value: *old_storage_value };
                    if hashed_storage_cursor
                        .seek_by_key_subkey(hashed_address, hashed_storage_key)?
                        .is_some_and(|s| s.key == hashed_storage_key)
                    {
                        hashed_storage_cursor.delete_current()?
                    }

                    if !old_storage_value.is_zero() {
                        hashed_storage_cursor.upsert(hashed_address, &storage_entry)?;
                    }
                }
            }
        } else {
            // This is not working for blocks that are not at tip. as plain state is not the last
            // state of end range. We should rename the functions or add support to access
            // History state. Accessing history state can be tricky but we are not gaining
            // anything.
            let mut plain_accounts_cursor = self.tx.cursor_write::<tables::PlainAccountState>()?;
            let mut plain_storage_cursor =
                self.tx.cursor_dup_write::<tables::PlainStorageState>()?;

            let (state, _) = self.populate_bundle_state_plain(
                account_changeset,
                storage_changeset,
                &mut plain_accounts_cursor,
                &mut plain_storage_cursor,
            )?;

            for (address, (old_account, new_account, storage)) in &state {
                if old_account != new_account {
                    let existing_entry = plain_accounts_cursor.seek_exact(*address)?;
                    if let Some(account) = old_account {
                        plain_accounts_cursor.upsert(*address, account)?;
                    } else if existing_entry.is_some() {
                        plain_accounts_cursor.delete_current()?;
                    }
                }

                for (storage_key, (old_storage_value, _new_storage_value)) in storage {
                    let storage_entry =
                        StorageEntry { key: *storage_key, value: *old_storage_value };
                    if plain_storage_cursor
                        .seek_by_key_subkey(*address, *storage_key)?
                        .is_some_and(|s| s.key == *storage_key)
                    {
                        plain_storage_cursor.delete_current()?
                    }

                    if !old_storage_value.is_zero() {
                        plain_storage_cursor.upsert(*address, &storage_entry)?;
                    }
                }
            }
        }

        self.remove_receipts_from(from_transaction_num, block)?;

        Ok(())
    }

    /// Take the last N blocks of state, recreating the [`ExecutionOutcome`].
    ///
    /// The latest state will be unwound and returned back with all the blocks
    ///
    /// 1. Iterate over the [`BlockBodyIndices`][tables::BlockBodyIndices] table to get all the
    ///    transaction ids.
    /// 2. Iterate over the [`StorageChangeSets`][tables::StorageChangeSets] table and the
    ///    [`AccountChangeSets`][tables::AccountChangeSets] tables in reverse order to reconstruct
    ///    the changesets.
    ///    - In order to have both the old and new values in the changesets, we also access the
    ///      plain state tables.
    /// 3. While iterating over the changeset tables, if we encounter a new account or storage slot,
    ///    we:
    ///     1. Take the old value from the changeset
    ///     2. Take the new value from the plain state
    ///     3. Save the old value to the local state
    /// 4. While iterating over the changeset tables, if we encounter an account/storage slot we
    ///    have seen before we:
    ///     1. Take the old value from the changeset
    ///     2. Take the new value from the local state
    ///     3. Set the local state to the value in the changeset
    fn take_state_above(
        &self,
        block: BlockNumber,
        end: BlockNumber,
    ) -> ProviderResult<ExecutionOutcome<Self::Receipt>> {
        let range = block + 1..=end;

        if range.is_empty() {
            return Ok(ExecutionOutcome::default())
        }
        let start_block_number = *range.start();

        // We are not removing block meta as it is used to get block changesets.
        let block_bodies = self.block_body_indices_range(range)?;

        // get transaction receipts
        let from_transaction_num =
            block_bodies.first().expect("already checked if there are blocks").first_tx_num();
        let to_transaction_num =
            block_bodies.last().expect("already checked if there are blocks").last_tx_num();

        let storage_changeset = if let Some(highest_block) = self
            .static_file_provider
            .get_highest_static_file_block(StaticFileSegment::StorageChangeSets) &&
            self.cached_storage_settings().storage_v2
        {
            let changesets = self.storage_changesets_range(block + 1..=highest_block)?;
            let mut changeset_writer =
                self.static_file_provider.latest_writer(StaticFileSegment::StorageChangeSets)?;
            changeset_writer.prune_storage_changesets(block)?;
            changesets
        } else {
            // Revert every changeset above `block`, including any above `end`.
            self.take::<tables::StorageChangeSets>(
                BlockNumberAddress((block + 1, Address::ZERO))..,
            )?
            .into_iter()
            .collect()
        };

        // if there are static files for this segment, prune them.
        let highest_changeset_block = self
            .static_file_provider
            .get_highest_static_file_block(StaticFileSegment::AccountChangeSets);
        let account_changeset = if let Some(highest_block) = highest_changeset_block &&
            self.cached_storage_settings().storage_v2
        {
            // TODO: add a `take` method that removes and returns the items instead of doing this
            let changesets = self.account_changesets_range(block + 1..highest_block + 1)?;
            let mut changeset_writer =
                self.static_file_provider.latest_writer(StaticFileSegment::AccountChangeSets)?;
            changeset_writer.prune_account_changesets(block)?;

            changesets
        } else {
            // Have to remove from static files if they exist, otherwise remove using `take` for the
            // changeset tables
            self.take::<tables::AccountChangeSets>(block + 1..)?
        };

        let (state, reverts) = if self.cached_storage_settings().use_hashed_state() {
            let mut hashed_accounts_cursor = self.tx.cursor_write::<tables::HashedAccounts>()?;
            let mut hashed_storage_cursor = self.tx.cursor_dup_write::<tables::HashedStorages>()?;

            let (state, reverts) = self.populate_bundle_state_hashed(
                account_changeset,
                storage_changeset,
                &mut hashed_accounts_cursor,
                &mut hashed_storage_cursor,
            )?;

            for (address, (old_account, new_account, storage)) in &state {
                if old_account != new_account {
                    let hashed_address = keccak256(address);
                    let existing_entry = hashed_accounts_cursor.seek_exact(hashed_address)?;
                    if let Some(account) = old_account {
                        hashed_accounts_cursor.upsert(hashed_address, account)?;
                    } else if existing_entry.is_some() {
                        hashed_accounts_cursor.delete_current()?;
                    }
                }

                for (storage_key, (old_storage_value, _new_storage_value)) in storage {
                    let hashed_address = keccak256(address);
                    let hashed_storage_key = keccak256(storage_key);
                    let storage_entry =
                        StorageEntry { key: hashed_storage_key, value: *old_storage_value };
                    if hashed_storage_cursor
                        .seek_by_key_subkey(hashed_address, hashed_storage_key)?
                        .is_some_and(|s| s.key == hashed_storage_key)
                    {
                        hashed_storage_cursor.delete_current()?
                    }

                    if !old_storage_value.is_zero() {
                        hashed_storage_cursor.upsert(hashed_address, &storage_entry)?;
                    }
                }
            }

            (state, reverts)
        } else {
            // This is not working for blocks that are not at tip. as plain state is not the last
            // state of end range. We should rename the functions or add support to access
            // History state. Accessing history state can be tricky but we are not gaining
            // anything.
            let mut plain_accounts_cursor = self.tx.cursor_write::<tables::PlainAccountState>()?;
            let mut plain_storage_cursor =
                self.tx.cursor_dup_write::<tables::PlainStorageState>()?;

            let (state, reverts) = self.populate_bundle_state_plain(
                account_changeset,
                storage_changeset,
                &mut plain_accounts_cursor,
                &mut plain_storage_cursor,
            )?;

            for (address, (old_account, new_account, storage)) in &state {
                if old_account != new_account {
                    let existing_entry = plain_accounts_cursor.seek_exact(*address)?;
                    if let Some(account) = old_account {
                        plain_accounts_cursor.upsert(*address, account)?;
                    } else if existing_entry.is_some() {
                        plain_accounts_cursor.delete_current()?;
                    }
                }

                for (storage_key, (old_storage_value, _new_storage_value)) in storage {
                    let storage_entry =
                        StorageEntry { key: *storage_key, value: *old_storage_value };
                    if plain_storage_cursor
                        .seek_by_key_subkey(*address, *storage_key)?
                        .is_some_and(|s| s.key == *storage_key)
                    {
                        plain_storage_cursor.delete_current()?
                    }

                    if !old_storage_value.is_zero() {
                        plain_storage_cursor.upsert(*address, &storage_entry)?;
                    }
                }
            }

            (state, reverts)
        };

        // Collect receipts into tuples (tx_num, receipt) to correctly handle pruned receipts
        let mut receipts_iter = self
            .static_file_provider
            .get_range_with_static_file_or_database(
                StaticFileSegment::Receipts,
                from_transaction_num..to_transaction_num + 1,
                |static_file, range, _| {
                    static_file
                        .receipts_by_tx_range(range.clone())
                        .map(|r| range.into_iter().zip(r).collect())
                },
                |range, _| {
                    self.tx
                        .cursor_read::<tables::Receipts<Self::Receipt>>()?
                        .walk_range(range)?
                        .map(|r| r.map_err(Into::into))
                        .collect()
                },
                |_| true,
            )?
            .into_iter()
            .peekable();

        let mut receipts = Vec::with_capacity(block_bodies.len());
        // loop break if we are at the end of the blocks.
        for block_body in block_bodies {
            let mut block_receipts = Vec::with_capacity(block_body.tx_count as usize);
            for num in block_body.tx_num_range() {
                if receipts_iter.peek().is_some_and(|(n, _)| *n == num) {
                    block_receipts.push(receipts_iter.next().unwrap().1);
                }
            }
            receipts.push(block_receipts);
        }

        self.remove_receipts_from(from_transaction_num, block)?;

        Ok(ExecutionOutcome::new_init(
            state,
            reverts,
            Vec::new(),
            receipts,
            start_block_number,
            Vec::new(),
        ))
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypes> DatabaseProvider<TX, N> {
    fn write_account_trie_updates<A: TrieTableAdapter>(
        tx: &TX,
        trie_updates: &TrieUpdatesSorted,
        num_entries: &mut usize,
    ) -> ProviderResult<()>
    where
        TX: DbTxMut,
    {
        Self::write_account_trie_updates_iter::<A>(
            tx,
            trie_updates.account_nodes_ref().iter().map(|(k, v)| (k, v)),
            num_entries,
        )
    }

    fn write_account_trie_updates_iter<'a, A: TrieTableAdapter>(
        tx: &TX,
        account_nodes: impl Iterator<Item = (&'a Nibbles, &'a Option<BranchNodeCompact>)>,
        num_entries: &mut usize,
    ) -> ProviderResult<()>
    where
        TX: DbTxMut,
    {
        if let Some(mdbx_tx) = as_mdbx_rw(tx) {
            let mut account_trie_cursor = mdbx_tx.cursor_write::<A::AccountTrieTable>()?;
            let mut locked = account_trie_cursor.lock_write();
            for (key, updated_node) in account_nodes {
                match updated_node {
                    Some(node) => {
                        if !key.is_empty() {
                            *num_entries += 1;
                            let encoded = A::AccountKey::from(*key).encode();
                            locked.upsert_encoded(encoded.as_ref(), node)?;
                        }
                    }
                    None => {
                        *num_entries += 1;
                        let encoded = A::AccountKey::from(*key).encode();
                        locked.delete_if_exists_raw(encoded.as_ref())?;
                    }
                }
            }
        } else {
            let mut account_trie_cursor = tx.cursor_write::<A::AccountTrieTable>()?;
            for (key, updated_node) in account_nodes {
                let nibbles = A::AccountKey::from(*key);
                match updated_node {
                    Some(node) => {
                        if !key.is_empty() {
                            *num_entries += 1;
                            account_trie_cursor.upsert(nibbles, node)?;
                        }
                    }
                    None => {
                        *num_entries += 1;
                        if account_trie_cursor.seek_exact(nibbles)?.is_some() {
                            account_trie_cursor.delete_current()?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn write_storage_tries<A: TrieTableAdapter>(
        tx: &TX,
        storage_tries: Vec<(&B256, &StorageTrieUpdatesSorted)>,
        num_entries: &mut usize,
    ) -> ProviderResult<()>
    where
        TX: DbTxMut,
    {
        if let Some(mdbx_tx) = as_mdbx_rw(tx) {
            let mut cursor = mdbx_tx.cursor_dup_write::<A::StorageTrieTable>()?;
            let mut locked = cursor.lock_write();
            for (hashed_address, storage_trie_updates) in storage_tries {
                *num_entries += locked.write_sorted_dups_for_key(
                    hashed_address.as_slice(),
                    false,
                    storage_trie_updates.storage_nodes.iter().filter(|(n, _)| !n.is_empty()).map(
                        |(nibbles, maybe_updated)| {
                            (A::StorageSubKey::from(*nibbles).encode(), maybe_updated.as_ref())
                        },
                    ),
                    |subkey, node, buf| {
                        buf.extend_from_slice(subkey);
                        node.compress_to_buf(buf);
                    },
                )?;
            }
        } else {
            let mut cursor = tx.cursor_dup_write::<A::StorageTrieTable>()?;
            for (hashed_address, storage_trie_updates) in storage_tries {
                let mut db_storage_trie_cursor: DatabaseStorageTrieCursor<_, A> =
                    DatabaseStorageTrieCursor::new(cursor, *hashed_address);
                *num_entries += db_storage_trie_cursor
                    .write_storage_trie_updates_sorted(storage_trie_updates)?;
                cursor = db_storage_trie_cursor.cursor;
            }
        }
        Ok(())
    }

    fn write_storage_tries_grouped<A: TrieTableAdapter>(
        tx: &TX,
        storage_tries: Vec<(B256, TrieSlices<'_>)>,
        masks: &mut B256Map<TrieSlices<'_>>,
        num_entries: &mut usize,
    ) -> ProviderResult<()>
    where
        TX: DbTxMut,
    {
        if let Some(mdbx_tx) = as_mdbx_rw(tx) {
            let mut cursor = mdbx_tx.cursor_dup_write::<A::StorageTrieTable>()?;
            let mut locked = cursor.lock_write();
            for (hashed_address, slices) in storage_tries {
                let mask_slices = masks.remove(&hashed_address);
                *num_entries += match mask_slices {
                    None if slices.len() == 1 => locked.write_sorted_dups_for_key(
                        hashed_address.as_slice(),
                        false,
                        slices[0].iter().filter(|(n, _)| !n.is_empty()).map(
                            |(nibbles, maybe_updated)| {
                                (A::StorageSubKey::from(*nibbles).encode(), maybe_updated.as_ref())
                            },
                        ),
                        |subkey, node, buf| {
                            buf.extend_from_slice(subkey);
                            node.compress_to_buf(buf);
                        },
                    )?,
                    None => locked.write_sorted_dups_for_key(
                        hashed_address.as_slice(),
                        false,
                        kway_merge_sorted_refs(slices.iter().copied())
                            .filter(|(n, _)| !n.is_empty())
                            .map(|(nibbles, maybe_updated)| {
                                (A::StorageSubKey::from(*nibbles).encode(), maybe_updated.as_ref())
                            }),
                        |subkey, node, buf| {
                            buf.extend_from_slice(subkey);
                            node.compress_to_buf(buf);
                        },
                    )?,
                    Some(mask_entry) => locked.write_sorted_dups_for_key(
                        hashed_address.as_slice(),
                        false,
                        kway_merge_disjoint_sorted_refs(
                            slices.iter().copied(),
                            mask_entry.iter().copied(),
                        )
                        .filter(|(n, _)| !n.is_empty())
                        .map(|(nibbles, maybe_updated)| {
                            (A::StorageSubKey::from(*nibbles).encode(), maybe_updated.as_ref())
                        }),
                        |subkey, node, buf| {
                            buf.extend_from_slice(subkey);
                            node.compress_to_buf(buf);
                        },
                    )?,
                };
            }
        } else {
            let mut cursor = tx.cursor_dup_write::<A::StorageTrieTable>()?;
            for (hashed_address, slices) in storage_tries {
                let mask_slices = masks.remove(&hashed_address);
                let storage_nodes: Vec<_> = match mask_slices {
                    None if slices.len() == 1 => slices[0].to_vec(),
                    None => kway_merge_sorted_refs(slices.iter().copied())
                        .map(|(k, v)| (*k, v.clone()))
                        .collect(),
                    Some(mask_entry) => kway_merge_disjoint_sorted_refs(
                        slices.iter().copied(),
                        mask_entry.iter().copied(),
                    )
                    .map(|(k, v)| (*k, v.clone()))
                    .collect(),
                };
                let updates = StorageTrieUpdatesSorted { storage_nodes };
                let mut db_storage_trie_cursor: DatabaseStorageTrieCursor<_, A> =
                    DatabaseStorageTrieCursor::new(cursor, hashed_address);
                *num_entries +=
                    db_storage_trie_cursor.write_storage_trie_updates_sorted(&updates)?;
                cursor = db_storage_trie_cursor.cursor;
            }
        }
        Ok(())
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypes> TrieWriter for DatabaseProvider<TX, N> {
    /// Writes trie updates to the database with already sorted updates.
    ///
    /// Returns the number of entries modified.
    #[instrument(level = "debug", target = "providers::db", skip_all)]
    fn write_trie_updates_sorted(&self, trie_updates: &TrieUpdatesSorted) -> ProviderResult<usize> {
        if trie_updates.is_empty() {
            return Ok(0)
        }

        // Track the number of inserted entries.
        let mut num_entries = 0;

        reth_trie_db::with_adapter!(self, |A| {
            Self::write_account_trie_updates::<A>(self.tx_ref(), trie_updates, &mut num_entries)?;
        });

        num_entries +=
            self.write_storage_trie_updates_sorted(trie_updates.storage_tries_ref().iter())?;

        Ok(num_entries)
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypes> StorageTrieWriter for DatabaseProvider<TX, N> {
    /// Writes storage trie updates from the given storage trie map with already sorted updates.
    ///
    /// Expects the storage trie updates to already be sorted by the hashed address key.
    ///
    /// Returns the number of entries modified.
    fn write_storage_trie_updates_sorted<'a>(
        &self,
        storage_tries: impl Iterator<Item = (&'a B256, &'a StorageTrieUpdatesSorted)>,
    ) -> ProviderResult<usize> {
        let mut num_entries = 0;
        let mut storage_tries = storage_tries.collect::<Vec<_>>();
        storage_tries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        reth_trie_db::with_adapter!(self, |A| {
            Self::write_storage_tries::<A>(self.tx_ref(), storage_tries, &mut num_entries)?;
        });
        Ok(num_entries)
    }
}

/// Number of entries from which the [`HashingWriter`] methods hash and sort on the rayon pool.
///
/// Smaller batches, such as the changes of a single block, are cheaper to process on the
/// calling thread.
const PARALLEL_HASHING_THRESHOLD: usize = 4096;

/// Hashes the address of every account change and sorts the changes by hashed address.
fn hash_and_sort_accounts(accounts: AddressMap<Option<Account>>) -> Vec<(B256, Option<Account>)> {
    use reth_concurrency::sync::rayon::prelude::*;

    let hash = |(address, account): (Address, Option<Account>)| (keccak256(address), account);
    // Addresses are unique, so an unstable sort is deterministic.
    if accounts.len() >= PARALLEL_HASHING_THRESHOLD {
        let accounts = accounts.into_iter().collect::<Vec<_>>();
        let mut hashed: Vec<_> = accounts.into_par_iter().map(hash).collect();
        hashed.par_sort_unstable_by_key(|(hashed_address, _)| *hashed_address);
        hashed
    } else {
        let mut hashed: Vec<_> = accounts.into_iter().map(hash).collect();
        hashed.sort_unstable_by_key(|(hashed_address, _)| *hashed_address);
        hashed
    }
}

/// Hashes the slot of every `(hashed address, slot)` storage change in place and sorts the
/// changes by hashed address and hashed slot.
///
/// The sort is stable, so changes to the same slot keep their input order.
fn hash_and_sort_storage_slots(entries: &mut [(B256, StorageEntry)]) {
    use reth_concurrency::sync::rayon::prelude::*;

    let hash_slot = |(_, entry): &mut (B256, StorageEntry)| entry.key = keccak256(entry.key);
    let sort_key = |(hashed_address, entry): &(B256, StorageEntry)| (*hashed_address, entry.key);
    if entries.len() >= PARALLEL_HASHING_THRESHOLD {
        entries.par_iter_mut().for_each(hash_slot);
        entries.par_sort_by_key(sort_key);
    } else {
        entries.iter_mut().for_each(hash_slot);
        entries.sort_by_key(sort_key);
    }
}

/// Removes consecutive duplicates according to `same`, keeping the last element of each run.
///
/// This mirrors repeated map inserts, where the last value for a key wins.
fn dedup_keep_last<T>(entries: &mut Vec<T>, same: impl Fn(&T, &T) -> bool) {
    entries.dedup_by(|later, earlier| {
        let duplicate = same(later, earlier);
        if duplicate {
            // `later` is removed, so move its value into the element that is kept.
            core::mem::swap(later, earlier);
        }
        duplicate
    });
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypes> DatabaseProvider<TX, N> {
    /// Writes account changes, sorted by hashed address and unique, to
    /// [`tables::HashedAccounts`], removing accounts that are `None`.
    fn write_hashed_accounts(
        &self,
        hashed_accounts: Vec<(B256, Option<Account>)>,
    ) -> ProviderResult<BTreeMap<B256, Option<Account>>> {
        let mut hashed_accounts_cursor = self.tx.cursor_write::<tables::HashedAccounts>()?;
        for (hashed_address, account) in &hashed_accounts {
            if let Some(account) = account {
                hashed_accounts_cursor.upsert(*hashed_address, account)?;
            } else if hashed_accounts_cursor.seek_exact(*hashed_address)?.is_some() {
                hashed_accounts_cursor.delete_current()?;
            }
        }
        // Building the map from sorted, unique entries is a linear bulk load.
        Ok(hashed_accounts.into_iter().collect())
    }

    /// Writes storage changes, sorted by `(hashed address, hashed slot)` and unique, to
    /// [`tables::HashedStorages`], removing slots whose new value is zero.
    ///
    /// Returns the changed hashed slots of every hashed address.
    fn write_hashed_storages(
        &self,
        hashed_storages: &[(B256, StorageEntry)],
    ) -> ProviderResult<B256Map<BTreeSet<B256>>> {
        let mut hashed_storage_cursor = self.tx.cursor_dup_write::<tables::HashedStorages>()?;
        for (hashed_address, entry) in hashed_storages {
            if let Some(existing) = hashed_storage_cursor
                .seek_by_key_subkey(*hashed_address, entry.key)?
                .filter(|existing| existing.key == entry.key)
            {
                if existing.value == entry.value && !entry.value.is_zero() {
                    // The slot already holds the new value.
                    continue;
                }
                hashed_storage_cursor.delete_current()?;
            }

            if !entry.value.is_zero() {
                hashed_storage_cursor.upsert(*hashed_address, entry)?;
            }
        }

        let mut hashed_storage_keys = B256Map::default();
        for run in hashed_storages.chunk_by(|a, b| a.0 == b.0) {
            hashed_storage_keys.insert(run[0].0, run.iter().map(|(_, entry)| entry.key).collect());
        }
        Ok(hashed_storage_keys)
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypes> HashingWriter for DatabaseProvider<TX, N> {
    #[allow(clippy::clone_on_copy)]
    fn unwind_account_hashing<'a>(
        &self,
        changesets: impl Iterator<Item = &'a (BlockNumber, AccountBeforeTx)>,
    ) -> ProviderResult<BTreeMap<B256, Option<Account>>> {
        // The earliest changeset entry of an account holds the state to revert to.
        let mut accounts = AddressMap::default();
        for (_, entry) in changesets {
            accounts.entry(entry.address).or_insert_with(|| entry.info.clone());
        }
        self.write_hashed_accounts(hash_and_sort_accounts(accounts))
    }

    fn unwind_account_hashing_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<BTreeMap<B256, Option<Account>>> {
        let changesets = self.account_changesets_range(range)?;
        self.unwind_account_hashing(changesets.iter())
    }

    fn insert_account_for_hashing(
        &self,
        changesets: impl IntoIterator<Item = (Address, Option<Account>)>,
    ) -> ProviderResult<BTreeMap<B256, Option<Account>>> {
        // A repeated address keeps its last account, like repeated map inserts.
        let accounts = changesets.into_iter().collect();
        self.write_hashed_accounts(hash_and_sort_accounts(accounts))
    }

    fn unwind_storage_hashing(
        &self,
        changesets: impl Iterator<Item = (BlockNumberAddress, StorageEntry)>,
    ) -> ProviderResult<B256Map<BTreeSet<B256>>> {
        // Changesets repeat the same few addresses across blocks, so hash each address once.
        let mut hashed_addresses = AddressMap::<B256>::default();
        let mut hashed_storages = changesets
            .map(|(BlockNumberAddress((_, address)), entry)| {
                let hashed_address =
                    *hashed_addresses.entry(address).or_insert_with(|| keccak256(address));
                (hashed_address, entry)
            })
            .collect::<Vec<_>>();
        hash_and_sort_storage_slots(&mut hashed_storages);
        // The earliest changeset entry of a slot holds the value to revert to.
        hashed_storages.dedup_by_key(|(hashed_address, entry)| (*hashed_address, entry.key));
        self.write_hashed_storages(&hashed_storages)
    }

    fn unwind_storage_hashing_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<B256Map<BTreeSet<B256>>> {
        let changesets = self.storage_changesets_range(range)?;
        self.unwind_storage_hashing(changesets.into_iter())
    }

    fn insert_storage_for_hashing(
        &self,
        storages: impl IntoIterator<Item = (Address, impl IntoIterator<Item = StorageEntry>)>,
    ) -> ProviderResult<B256Map<BTreeSet<B256>>> {
        let mut storages = storages
            .into_iter()
            .map(|(address, storage)| (keccak256(address), storage.into_iter().collect::<Vec<_>>()))
            .collect::<Vec<_>>();
        // A repeated address replaces the earlier storage of that address as a whole.
        storages.sort_by_key(|(hashed_address, _)| *hashed_address);
        dedup_keep_last(&mut storages, |a, b| a.0 == b.0);

        let empty_storages = storages
            .iter()
            .filter(|(_, storage)| storage.is_empty())
            .map(|(hashed_address, _)| *hashed_address)
            .collect::<Vec<_>>();
        let mut hashed_storages = storages
            .into_iter()
            .flat_map(|(hashed_address, storage)| {
                storage.into_iter().map(move |entry| (hashed_address, entry))
            })
            .collect::<Vec<_>>();
        hash_and_sort_storage_slots(&mut hashed_storages);
        // A repeated slot of an address keeps its last value.
        dedup_keep_last(&mut hashed_storages, |a, b| a.0 == b.0 && a.1.key == b.1.key);

        let mut hashed_storage_keys = self.write_hashed_storages(&hashed_storages)?;
        // Addresses without storage entries are still reported, with no changed slots.
        for hashed_address in empty_storages {
            hashed_storage_keys.entry(hashed_address).or_default();
        }
        Ok(hashed_storage_keys)
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypes> HistoryWriter for DatabaseProvider<TX, N> {
    fn unwind_account_history_indices<'a>(
        &self,
        changesets: impl Iterator<Item = &'a (BlockNumber, AccountBeforeTx)>,
    ) -> ProviderResult<usize> {
        let mut last_indices = changesets
            .into_iter()
            .map(|(index, account)| (account.address, *index))
            .collect::<Vec<_>>();
        last_indices.sort_unstable_by_key(|(a, _)| *a);

        if self.cached_storage_settings().storage_v2 {
            let batch = self.rocksdb_provider.unwind_account_history_indices(&last_indices)?;
            self.pending_rocksdb_batches.lock().push(batch);
        } else {
            // Unwind the account history index in MDBX.
            let mut cursor = self.tx.cursor_write::<tables::AccountsHistory>()?;
            for &(address, rem_index) in &last_indices {
                let partial_shard = unwind_history_shards::<_, tables::AccountsHistory, _>(
                    &mut cursor,
                    ShardedKey::last(address),
                    rem_index,
                    |sharded_key| sharded_key.key == address,
                )?;

                // Check the last returned partial shard.
                // If it's not empty, the shard needs to be reinserted.
                if !partial_shard.is_empty() {
                    cursor.insert(
                        ShardedKey::last(address),
                        &BlockNumberList::new_pre_sorted(partial_shard),
                    )?;
                }
            }
        }

        let changesets = last_indices.len();
        Ok(changesets)
    }

    fn unwind_account_history_indices_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<usize> {
        let changesets = self.account_changesets_range(range)?;
        self.unwind_account_history_indices(changesets.iter())
    }

    fn insert_account_history_index(
        &self,
        account_transitions: impl IntoIterator<Item = (Address, impl IntoIterator<Item = u64>)>,
    ) -> ProviderResult<()> {
        self.append_history_index::<_, tables::AccountsHistory>(
            account_transitions,
            ShardedKey::new,
        )
    }

    fn unwind_storage_history_indices(
        &self,
        changesets: impl Iterator<Item = (BlockNumberAddress, StorageEntry)>,
    ) -> ProviderResult<usize> {
        let mut storage_changesets = changesets
            .into_iter()
            .map(|(BlockNumberAddress((bn, address)), storage)| (address, storage.key, bn))
            .collect::<Vec<_>>();
        storage_changesets.sort_unstable_by_key(|(address, key, _)| (*address, *key));

        if self.cached_storage_settings().storage_v2 {
            let batch =
                self.rocksdb_provider.unwind_storage_history_indices(&storage_changesets)?;
            self.pending_rocksdb_batches.lock().push(batch);
        } else {
            // Unwind the storage history index in MDBX.
            let mut cursor = self.tx.cursor_write::<tables::StoragesHistory>()?;
            for &(address, storage_key, rem_index) in &storage_changesets {
                let partial_shard = unwind_history_shards::<_, tables::StoragesHistory, _>(
                    &mut cursor,
                    StorageShardedKey::last(address, storage_key),
                    rem_index,
                    |storage_sharded_key| {
                        storage_sharded_key.address == address &&
                            storage_sharded_key.sharded_key.key == storage_key
                    },
                )?;

                // Check the last returned partial shard.
                // If it's not empty, the shard needs to be reinserted.
                if !partial_shard.is_empty() {
                    cursor.insert(
                        StorageShardedKey::last(address, storage_key),
                        &BlockNumberList::new_pre_sorted(partial_shard),
                    )?;
                }
            }
        }

        let changesets = storage_changesets.len();
        Ok(changesets)
    }

    fn unwind_storage_history_indices_range(
        &self,
        range: impl RangeBounds<BlockNumber>,
    ) -> ProviderResult<usize> {
        let changesets = self.storage_changesets_range(range)?;
        self.unwind_storage_history_indices(changesets.into_iter())
    }

    fn insert_storage_history_index(
        &self,
        storage_transitions: impl IntoIterator<Item = ((Address, B256), impl IntoIterator<Item = u64>)>,
    ) -> ProviderResult<()> {
        self.append_history_index::<_, tables::StoragesHistory>(
            storage_transitions,
            |(address, storage_key), highest_block_number| {
                StorageShardedKey::new(address, storage_key, highest_block_number)
            },
        )
    }

    #[instrument(level = "debug", target = "providers::db", skip_all)]
    fn update_history_indices(&self, range: RangeInclusive<BlockNumber>) -> ProviderResult<()> {
        let storage_settings = self.cached_storage_settings();
        if !storage_settings.storage_v2 {
            let indices = self.changed_accounts_and_blocks_with_range(range.clone())?;
            self.insert_account_history_index(indices)?;
        }

        if !storage_settings.storage_v2 {
            let indices = self.changed_storages_and_blocks_with_range(range)?;
            self.insert_storage_history_index(indices)?;
        }

        Ok(())
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypesForProvider> BlockExecutionWriter
    for DatabaseProvider<TX, N>
{
    fn take_block_and_execution_above(
        &self,
        block: BlockNumber,
    ) -> ProviderResult<Chain<Self::Primitives>> {
        let range = block + 1..=self.last_block_number()?;

        self.unwind_trie_state_from(block + 1)?;

        // get execution res
        let execution_state = self.take_state_above(block, *range.end())?;

        let blocks = self.recovered_block_range(range)?;

        // remove block bodies it is needed for both get block range and get block execution results
        // that is why it is deleted afterwards.
        self.remove_blocks_above(block)?;

        // Update pipeline progress
        self.update_pipeline_stages_after_unwind(block)?;

        Ok(Chain::new(blocks, execution_state, BTreeMap::new()))
    }

    fn remove_block_and_execution_above(
        &self,
        block: BlockNumber,
    ) -> ProviderResult<PersistenceFrontiers> {
        self.unwind_trie_state_from(block + 1)?;

        // remove execution res
        self.remove_state_above(block)?;

        // remove block bodies it is needed for both get block range and get block execution results
        // that is why it is deleted afterwards.
        self.remove_blocks_above(block)?;

        // Update pipeline progress
        self.update_pipeline_stages_after_unwind(block)
    }
}

impl<TX: DbTxMut + DbTx + 'static, N: NodeTypesForProvider> BlockWriter
    for DatabaseProvider<TX, N>
{
    type Block = BlockTy<N>;
    type Receipt = ReceiptTy<N>;

    /// Inserts the block into the database, writing to both static files and MDBX.
    ///
    /// This is a convenience method primarily used in tests. For production use,
    /// prefer [`Self::save_blocks`] which handles execution output and trie data.
    fn insert_block(
        &self,
        block: &RecoveredBlock<Self::Block>,
    ) -> ProviderResult<StoredBlockBodyIndices> {
        let block_number = block.number();

        // Wrap block in ExecutedBlock with empty execution output (no receipts/state/trie)
        let executed_block = ExecutedBlock::new(
            Arc::new(block.clone()),
            Arc::new(BlockExecutionOutput {
                result: BlockExecutionResult {
                    receipts: Default::default(),
                    requests: Default::default(),
                    gas_used: 0,
                    blob_gas_used: 0,
                },
                state: Default::default(),
            }),
            SortedTrieData::default(),
        );

        self.save_blocks_inner(
            std::slice::from_ref(&executed_block),
            &[],
            &[],
            None,
            SaveBlocksMode::BlocksOnly,
        )?;

        // Return the body indices
        self.block_body_indices(block_number)?
            .ok_or(ProviderError::BlockBodyIndicesNotFound(block_number))
    }

    fn append_block_bodies(
        &self,
        bodies: Vec<(BlockNumber, Option<&BodyTy<N>>)>,
    ) -> ProviderResult<()> {
        let Some(from_block) = bodies.first().map(|(block, _)| *block) else { return Ok(()) };

        // Initialize writer if we will be writing transactions to staticfiles
        let mut tx_writer =
            self.static_file_provider.get_writer(from_block, StaticFileSegment::Transactions)?;

        let mut block_indices_cursor = self.tx.cursor_write::<tables::BlockBodyIndices>()?;
        let mut tx_block_cursor = self.tx.cursor_write::<tables::TransactionBlocks>()?;

        // Get id for the next tx_num or zero if there are no transactions.
        let mut next_tx_num = tx_block_cursor.last()?.map(|(id, _)| id + 1).unwrap_or_default();

        for (block_number, body) in &bodies {
            // Increment block on static file header.
            tx_writer.increment_block(*block_number)?;

            let tx_count = body.as_ref().map(|b| b.transactions().len() as u64).unwrap_or_default();
            let block_indices = StoredBlockBodyIndices { first_tx_num: next_tx_num, tx_count };

            let mut durations_recorder = metrics::DurationsRecorder::new(&self.metrics);

            // insert block meta
            block_indices_cursor.append(*block_number, &block_indices)?;

            durations_recorder.record_relative(metrics::Action::InsertBlockBodyIndices);

            let Some(body) = body else { continue };

            // write transaction block index
            if !body.transactions().is_empty() {
                tx_block_cursor.append(block_indices.last_tx_num(), block_number)?;
                durations_recorder.record_relative(metrics::Action::InsertTransactionBlocks);
            }

            // write transactions
            for transaction in body.transactions() {
                tx_writer.append_transaction(next_tx_num, transaction)?;

                // Increment transaction id for each transaction.
                next_tx_num += 1;
            }
        }

        self.storage.writer().write_block_bodies(self, bodies)?;

        Ok(())
    }

    fn remove_blocks_above(&self, block: BlockNumber) -> ProviderResult<()> {
        let last_block_number = self.last_block_number()?;
        // Clean up HeaderNumbers for blocks being removed, we must clear all indexes from MDBX.
        for hash in self.canonical_hashes_range(block + 1, last_block_number + 1)? {
            self.tx.delete::<tables::HeaderNumbers>(hash, None)?;
        }

        // Get highest static file block for the total block range
        let highest_static_file_block = self
            .static_file_provider()
            .get_highest_static_file_block(StaticFileSegment::Headers)
            .expect("todo: error handling, headers should exist");

        // IMPORTANT: we use `highest_static_file_block.saturating_sub(block_number)` to make sure
        // we remove only what is ABOVE the block.
        //
        // i.e., if the highest static file block is 8, we want to remove above block 5 only, we
        // will have three blocks to remove, which will be block 8, 7, and 6.
        debug!(target: "providers::db", ?block, "Removing static file blocks above block_number");
        self.static_file_provider()
            .get_writer(block, StaticFileSegment::Headers)?
            .prune_headers(highest_static_file_block.saturating_sub(block))?;

        // First transaction to be removed
        let unwind_tx_from = self.next_tx_num_after_block(block)?;

        // Last transaction to be removed
        let unwind_tx_to = self
            .tx
            .cursor_read::<tables::BlockBodyIndices>()?
            .last()?
            // shouldn't happen because this was OK above
            .ok_or(ProviderError::BlockBodyIndicesNotFound(block))?
            .1
            .last_tx_num();

        if unwind_tx_from <= unwind_tx_to {
            let hashes = self.transaction_hashes_by_range(unwind_tx_from..(unwind_tx_to + 1))?;
            self.with_rocksdb_batch(|batch| {
                let mut writer = EitherWriter::new_transaction_hash_numbers(self, batch)?;
                for (hash, _) in hashes {
                    writer.delete_transaction_hash_number(hash)?;
                }
                Ok(((), writer.into_raw_rocksdb_batch()))
            })?;
        }

        // Skip sender pruning when sender_recovery is fully pruned, since no sender data
        // exists in static files or the database.
        if self.prune_modes.sender_recovery.is_none_or(|m| !m.is_full()) {
            EitherWriter::new_senders(self, last_block_number)?
                .prune_senders(unwind_tx_from, block)?;
        }

        self.remove_bodies_above(block)?;

        Ok(())
    }

    fn remove_bodies_above(&self, block: BlockNumber) -> ProviderResult<()> {
        self.storage.writer().remove_block_bodies_above(self, block)?;

        // First transaction to be removed
        let unwind_tx_from = self.next_tx_num_after_block(block)?;

        self.remove::<tables::BlockBodyIndices>(block + 1..)?;
        self.remove::<tables::TransactionBlocks>(unwind_tx_from..)?;

        let static_file_tx_num =
            self.static_file_provider.get_highest_static_file_tx(StaticFileSegment::Transactions);

        let to_delete = static_file_tx_num
            .map(|static_tx| (static_tx + 1).saturating_sub(unwind_tx_from))
            .unwrap_or_default();

        self.static_file_provider
            .latest_writer(StaticFileSegment::Transactions)?
            .prune_transactions(to_delete, block)?;

        Ok(())
    }

    /// Appends blocks with their execution state to the database.
    ///
    /// **Note:** This function is only used in tests.
    ///
    /// History indices are written to the appropriate backend based on storage settings:
    /// MDBX when `*_history_in_rocksdb` is false, `RocksDB` when true.
    ///
    /// TODO(joshie): this fn should be moved to `UnifiedStorageWriter` eventually
    fn append_blocks_with_state(
        &self,
        blocks: Vec<RecoveredBlock<Self::Block>>,
        execution_outcome: &ExecutionOutcome<Self::Receipt>,
        hashed_state: HashedPostStateSorted,
    ) -> ProviderResult<()> {
        if blocks.is_empty() {
            debug!(target: "providers::db", "Attempted to append empty block range");
            return Ok(())
        }

        // Blocks are not empty, so no need to handle the case of `blocks.first()` being
        // `None`.
        let first_number = blocks[0].number();

        // Blocks are not empty, so no need to handle the case of `blocks.last()` being
        // `None`.
        let last_block_number = blocks[blocks.len() - 1].number();

        let mut durations_recorder = metrics::DurationsRecorder::new(&self.metrics);

        // Extract account and storage transitions from the bundle reverts BEFORE writing state.
        // This is necessary because with edge storage, changesets are written to static files
        // whose index isn't updated until commit, making them invisible to subsequent reads
        // within the same transaction.
        let (account_transitions, storage_transitions) = {
            let mut account_transitions: BTreeMap<Address, Vec<u64>> = BTreeMap::new();
            let mut storage_transitions: BTreeMap<(Address, B256), Vec<u64>> = BTreeMap::new();
            for (block_idx, block_reverts) in execution_outcome.bundle.reverts.iter().enumerate() {
                let block_number = first_number + block_idx as u64;
                for (address, account_revert) in block_reverts {
                    account_transitions.entry(*address).or_default().push(block_number);
                    for storage_key in account_revert.storage.keys() {
                        let key = B256::from(*storage_key);
                        storage_transitions.entry((*address, key)).or_default().push(block_number);
                    }
                }
            }
            (account_transitions, storage_transitions)
        };

        // Insert the blocks
        for block in blocks {
            self.insert_block(&block)?;
            durations_recorder.record_relative(metrics::Action::InsertBlock);
        }

        self.write_state(execution_outcome, OriginalValuesKnown::No, StateWriteConfig::default())?;
        durations_recorder.record_relative(metrics::Action::InsertState);

        // insert hashes and intermediate merkle nodes
        self.write_hashed_state(&hashed_state)?;
        durations_recorder.record_relative(metrics::Action::InsertHashes);

        // Use pre-computed transitions for history indices since static file
        // writes aren't visible until commit.
        // Note: For MDBX we use insert_*_history_index. For RocksDB we use
        // append_*_history_shard which handles read-merge-write internally.
        let storage_settings = self.cached_storage_settings();
        if storage_settings.storage_v2 {
            self.with_rocksdb_batch(|mut batch| {
                for (address, blocks) in account_transitions {
                    batch.append_account_history_shard(address, blocks)?;
                }
                Ok(((), Some(batch.into_inner())))
            })?;
        } else {
            self.insert_account_history_index(account_transitions)?;
        }
        if storage_settings.storage_v2 {
            self.with_rocksdb_batch(|mut batch| {
                for ((address, key), blocks) in storage_transitions {
                    batch.append_storage_history_shard(address, key, blocks)?;
                }
                Ok(((), Some(batch.into_inner())))
            })?;
        } else {
            self.insert_storage_history_index(storage_transitions)?;
        }
        durations_recorder.record_relative(metrics::Action::InsertHistoryIndices);

        // Update pipeline progress
        self.update_pipeline_stages(last_block_number, false)?;
        durations_recorder.record_relative(metrics::Action::UpdatePipelineStages);

        debug!(target: "providers::db", range = ?first_number..=last_block_number, actions = ?durations_recorder.actions, "Appended blocks");

        Ok(())
    }

    fn clear_transaction_lookup(&self) -> ProviderResult<()> {
        if self.cached_storage_settings().storage_v2 {
            self.rocksdb_provider.clear::<tables::TransactionHashNumbers>()
        } else {
            self.tx.clear::<tables::TransactionHashNumbers>().map_err(Into::into)
        }
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> PruneCheckpointReader for DatabaseProvider<TX, N> {
    fn get_prune_checkpoint(
        &self,
        segment: PruneSegment,
    ) -> ProviderResult<Option<PruneCheckpoint>> {
        Ok(self.tx.get::<tables::PruneCheckpoints>(segment)?)
    }

    fn get_prune_checkpoints(&self) -> ProviderResult<Vec<(PruneSegment, PruneCheckpoint)>> {
        Ok(PruneSegment::variants()
            .filter_map(|segment| {
                self.tx
                    .get::<tables::PruneCheckpoints>(segment)
                    .transpose()
                    .map(|chk| chk.map(|chk| (segment, chk)))
            })
            .collect::<Result<_, _>>()?)
    }

    fn get_prune_checkpoints_for_availability(
        &self,
    ) -> ProviderResult<Vec<(PruneSegment, PruneCheckpoint)>> {
        let mut checkpoints = self.get_prune_checkpoints()?;
        if let Some((_, bodies)) =
            checkpoints.iter_mut().find(|(segment, _)| *segment == PruneSegment::Bodies)
        {
            *bodies = self.bodies_checkpoint_for_reads(*bodies)?;
        }
        if !EitherWriter::receipts_destination(self).is_static_file() ||
            !checkpoints.iter().any(|(segment, checkpoint)| {
                matches!(segment, PruneSegment::Receipts | PruneSegment::ContractLogs) &&
                    checkpoint.tx_number.is_some()
            })
        {
            return Ok(checkpoints)
        }

        let Some(lowest_block) =
            self.static_file_provider.get_lowest_range_start(StaticFileSegment::Receipts)
        else {
            return Ok(checkpoints)
        };
        let Some(first_tx_range) = self
            .static_file_provider
            .get_segment_provider_for_block(StaticFileSegment::Receipts, lowest_block, None)?
            .user_header()
            .tx_range()
        else {
            return Ok(checkpoints)
        };

        // Migration can pad the first file with blocks whose receipts were already pruned.
        // TransactionBlocks::seek can also land after expired history, so verify the body range.
        let pruned_tx = first_tx_range.start().checked_sub(1);
        let pruned_block = if let Some(tx) = pruned_tx {
            if let Some((_, block)) =
                self.tx.cursor_read::<tables::TransactionBlocks>()?.seek(tx)? &&
                let Some(indices) = self.tx.get::<tables::BlockBodyIndices>(block)? &&
                indices.tx_num_range().contains(&tx)
            {
                Some(block).max(lowest_block.checked_sub(1))
            } else {
                return Ok(checkpoints)
            }
        } else {
            lowest_block.checked_sub(1)
        };

        // The removed StaticFileReceipts pruner checkpointed moves into static files.
        // Writers enforce continuity within each file, but migration can leave gaps between files.
        // Reuse the verified coverage for both receipts and logs.
        let mut last_tx = first_tx_range.end();
        for (segment, checkpoint) in &mut checkpoints {
            if matches!(segment, PruneSegment::Receipts | PruneSegment::ContractLogs) &&
                let Some(tx) = checkpoint.tx_number &&
                tx >= first_tx_range.start()
            {
                while let Some(next_tx) = last_tx.checked_add(1) &&
                    next_tx <= tx &&
                    let Some(next_file) = self
                        .static_file_provider
                        .get_maybe_segment_provider(StaticFileSegment::Receipts, next_tx)? &&
                    let Some(next_range) = next_file.user_header().tx_range() &&
                    next_range.start() == next_tx
                {
                    last_tx = next_range.end();
                }
                if tx <= last_tx {
                    checkpoint.block_number = pruned_block;
                    checkpoint.tx_number = pruned_tx;
                }
            }
        }

        Ok(checkpoints)
    }
}

impl<TX: DbTxMut, N: NodeTypes> PruneCheckpointWriter for DatabaseProvider<TX, N> {
    fn save_prune_checkpoint(
        &self,
        segment: PruneSegment,
        checkpoint: PruneCheckpoint,
    ) -> ProviderResult<()> {
        Ok(self.tx.put::<tables::PruneCheckpoints>(segment, checkpoint)?)
    }
}

impl<TX: DbTx + 'static, N: NodeTypesForProvider> StatsReader for DatabaseProvider<TX, N> {
    fn count_entries<T: Table>(&self) -> ProviderResult<usize> {
        let db_entries = self.tx.entries::<T>()?;
        let static_file_entries = match self.static_file_provider.count_entries::<T>() {
            Ok(entries) => entries,
            Err(ProviderError::UnsupportedProvider) => 0,
            Err(err) => return Err(err),
        };

        Ok(db_entries + static_file_entries)
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> ChainStateBlockReader for DatabaseProvider<TX, N> {
    fn last_finalized_block_number(&self) -> ProviderResult<Option<BlockNumber>> {
        Ok(self.tx.get::<tables::ChainState>(tables::ChainStateKey::LastFinalizedBlock)?)
    }

    fn last_safe_block_number(&self) -> ProviderResult<Option<BlockNumber>> {
        Ok(self.tx.get::<tables::ChainState>(tables::ChainStateKey::LastSafeBlock)?)
    }
}

impl<TX: DbTxMut, N: NodeTypes> ChainStateBlockWriter for DatabaseProvider<TX, N> {
    fn save_finalized_block_number(&self, block_number: BlockNumber) -> ProviderResult<()> {
        Ok(self
            .tx
            .put::<tables::ChainState>(tables::ChainStateKey::LastFinalizedBlock, block_number)?)
    }

    fn save_safe_block_number(&self, block_number: BlockNumber) -> ProviderResult<()> {
        Ok(self.tx.put::<tables::ChainState>(tables::ChainStateKey::LastSafeBlock, block_number)?)
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> DbTxProvider for DatabaseProvider<TX, N> {
    type Tx = TX;

    fn tx(&self) -> &Self::Tx {
        &self.tx
    }
}

impl<TX: DbTx + 'static, N: NodeTypes> DBProvider for DatabaseProvider<TX, N> {
    fn tx_mut(&mut self) -> &mut Self::Tx {
        &mut self.tx
    }

    fn into_tx(self) -> Self::Tx {
        self.tx
    }

    fn prune_modes_ref(&self) -> &PruneModes {
        self.prune_modes_ref()
    }

    /// Commit database transaction, static files, and pending `RocksDB` batches.
    #[instrument(
        name = "DatabaseProvider::commit",
        level = "debug",
        target = "providers::db",
        skip_all
    )]
    fn commit(self) -> ProviderResult<()> {
        if self.static_file_provider.has_unwind_queued() || self.commit_order.is_unwind() {
            self.commit_unwind()?;
        } else {
            // Normal path: finalize() will call sync_all() if not already synced
            let mut timings = metrics::CommitTimings::default();

            let start = Instant::now();
            self.static_file_provider.finalize()?;
            timings.sf = start.elapsed();

            let start = Instant::now();
            let batches = std::mem::take(&mut *self.pending_rocksdb_batches.lock());
            for batch in batches {
                self.rocksdb_provider.commit_batch(batch)?;
            }
            timings.rocksdb = start.elapsed();

            let start = Instant::now();
            self.tx.commit()?;
            timings.mdbx = start.elapsed();

            self.metrics.record_commit(&timings);
        }

        Ok(())
    }
}

impl<TX: DbTx, N: NodeTypes> MetadataProvider for DatabaseProvider<TX, N> {
    fn get_metadata(&self, key: &str) -> ProviderResult<Option<Vec<u8>>> {
        self.tx.get::<tables::Metadata>(key.to_string()).map_err(Into::into)
    }
}

impl<TX: DbTxMut, N: NodeTypes> MetadataWriter for DatabaseProvider<TX, N> {
    fn write_metadata(&self, key: &str, value: Vec<u8>) -> ProviderResult<()> {
        self.tx.put::<tables::Metadata>(key.to_string(), value).map_err(Into::into)
    }

    fn delete_metadata(&self, key: &str) -> ProviderResult<()> {
        self.tx.delete::<tables::Metadata>(key.to_string(), None)?;
        Ok(())
    }
}

impl<TX: Send, N: NodeTypes> StorageSettingsCache for DatabaseProvider<TX, N> {
    fn cached_storage_settings(&self) -> StorageSettings {
        *self.storage_settings.read()
    }

    fn set_storage_settings_cache(&self, settings: StorageSettings) {
        *self.storage_settings.write() = settings;
    }
}

impl<TX: Send, N: NodeTypes> StoragePath for DatabaseProvider<TX, N> {
    fn storage_path(&self) -> PathBuf {
        self.db_path.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_utils::{
            blocks::BlockchainTestData, create_test_provider_factory,
            create_test_provider_factory_with_chain_spec_and_db_args,
            create_test_provider_factory_with_in_memory_state_writer,
        },
        BlockWriter,
    };
    use alloy_consensus::Header;
    use alloy_eips::BlockNumHash;
    use alloy_primitives::{
        map::{AddressMap, B256Map},
        U256,
    };
    use evm2::evm::AccountInfo;
    use reth_chain_state::{test_utils::TestBlockBuilder, ExecutedBlock};
    use reth_chainspec::MAINNET;
    use reth_db::mdbx::{DatabaseArguments, SyncMode};
    use reth_db_api::models::{SnapAttempt, StorageSettings};
    use reth_ethereum_primitives::Receipt;
    use reth_execution_types::{AccountRevertInit, BlockExecutionOutput, BlockExecutionResult};
    use reth_primitives_traits::{SealedBlock, SealedHeader};
    use reth_storage_api::{DatabaseProviderFactory, DurableBlockReader, MetadataWriter};
    use reth_testing_utils::generators::{self, random_block, BlockParams};
    use reth_trie::{
        bundle_state::BundleState, HashedPostState, KeccakKeyHasher, Nibbles, SortedTrieData,
        StoredNibbles, StoredNibblesSubKey,
    };
    use std::{sync::mpsc, time::Duration};

    /// Seeds block zero through the writer core because [`SaveBlocksInput`] only describes
    /// advancing an existing persistence frontier.
    fn save_genesis<TX, N>(
        provider: &DatabaseProvider<TX, N>,
        genesis: &ExecutedBlock<N::Primitives>,
    ) -> ProviderResult<()>
    where
        TX: DbTx + DbTxMut + 'static,
        N: NodeTypesForProvider,
    {
        assert_eq!(genesis.recovered_block().number(), 0);
        provider.save_blocks_inner(
            std::slice::from_ref(genesis),
            std::slice::from_ref(genesis),
            &[],
            None,
            SaveBlocksMode::Full,
        )
    }

    #[test]
    fn snap_attempt_guards_finish_checkpoint_writers() {
        let factory = create_test_provider_factory();
        let provider = factory.database_provider_rw().unwrap();
        provider.update_pipeline_stages(5, false).unwrap();
        let mut attempt = SnapAttempt::start(
            None,
            BlockNumHash::new(10, B256::repeat_byte(1)),
            B256::repeat_byte(2),
        );
        provider.write_snap_attempt(&attempt).unwrap();
        provider.commit().unwrap();

        let provider = factory.database_provider_rw().unwrap();
        let refused = provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(10));
        assert!(matches!(refused, Err(ProviderError::UnverifiedSnapState { attempt: 0 })));
        let refused = provider.update_pipeline_stages(10, false);
        assert!(matches!(refused, Err(ProviderError::UnverifiedSnapState { attempt: 0 })));
        for stage in [StageId::Finish, StageId::Headers] {
            assert_eq!(provider.get_stage_checkpoint(stage).unwrap().unwrap().block_number, 5);
        }

        // Rewinding claims nothing about the downloaded state, through either writer.
        provider.update_pipeline_stages(4, true).unwrap();
        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(3)).unwrap();
        assert_eq!(
            provider.get_stage_checkpoint(StageId::Finish).unwrap().unwrap().block_number,
            3
        );

        // Abandoned leftovers are still not complete state.
        attempt.abandon();
        provider.write_snap_attempt(&attempt).unwrap();
        let refused = provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(10));
        assert!(matches!(refused, Err(ProviderError::UnverifiedSnapState { attempt: 0 })));

        // Header progress does not claim the downloaded state is complete.
        provider.save_stage_checkpoint(StageId::Headers, StageCheckpoint::new(10)).unwrap();
        attempt.verify();
        provider.write_snap_attempt(&attempt).unwrap();
        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(10)).unwrap();
        provider.update_pipeline_stages(11, false).unwrap();
        provider.commit().unwrap();

        let provider = factory.database_provider_ro().unwrap();
        assert_eq!(
            provider.get_stage_checkpoint(StageId::Finish).unwrap().unwrap().block_number,
            11
        );
    }

    #[test]
    fn last_durable_block_num_hash_follows_finish_checkpoint() {
        let factory = create_test_provider_factory();
        let data = BlockchainTestData::default();
        let genesis_hash = data.genesis.hash();
        let provider = factory.provider_rw().unwrap();
        provider.insert_block(&data.genesis.try_recover().unwrap()).unwrap();
        for (block, _) in &data.blocks {
            provider.insert_block(block).unwrap();
        }
        provider.commit().unwrap();
        let hash = |number: u64| {
            data.blocks.iter().find(|(block, _)| block.number() == number).unwrap().0.hash()
        };

        let provider = factory.provider_rw().unwrap();
        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(0)).unwrap();
        assert_eq!(
            provider.last_durable_block_num_hash().unwrap(),
            BlockNumHash::new(0, genesis_hash)
        );

        provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(2)).unwrap();
        assert_eq!(provider.last_durable_block_num_hash().unwrap(), BlockNumHash::new(2, hash(2)));

        provider
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(3)
                    .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(1) }),
            )
            .unwrap();
        assert_eq!(provider.last_durable_block_num_hash().unwrap(), BlockNumHash::new(1, hash(1)));
        provider.commit().unwrap();

        assert_eq!(factory.last_durable_block_num_hash().unwrap(), BlockNumHash::new(1, hash(1)));
    }

    #[test]
    fn snap_attempt_guards_partial_state_trie_advances() {
        for abandoned in [false, true] {
            let factory = create_test_provider_factory();
            let provider = factory.database_provider_rw().unwrap();
            provider.update_pipeline_stages(100, false).unwrap();
            let checkpoint = StageCheckpoint::new(100)
                .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(50) });
            provider.save_stage_checkpoint(StageId::Finish, checkpoint).unwrap();
            let mut attempt = SnapAttempt::start(None, BlockNumHash::default(), B256::ZERO);
            if abandoned {
                attempt.abandon();
            }
            provider.write_snap_attempt(&attempt).unwrap();

            for block in [100, 90] {
                let result =
                    provider.save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(block));
                assert!(matches!(result, Err(ProviderError::UnverifiedSnapState { .. })));
                let result = provider.update_pipeline_stages(block, true);
                assert!(matches!(result, Err(ProviderError::UnverifiedSnapState { .. })));
                for stage in [StageId::Finish, StageId::Headers] {
                    assert_eq!(
                        provider.get_stage_checkpoint(stage).unwrap().unwrap().block_number,
                        100
                    );
                }
                assert_eq!(
                    provider.get_stage_checkpoint(StageId::Finish).unwrap(),
                    Some(checkpoint)
                );
            }

            let advanced = StageCheckpoint::new(100)
                .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(60) });
            assert!(matches!(
                provider.save_stage_checkpoint(StageId::Finish, advanced),
                Err(ProviderError::UnverifiedSnapState { .. })
            ));

            // Retaining the partial frontier does not claim additional state progress.
            provider.update_pipeline_stages(90, false).unwrap();
            let rewind = StageCheckpoint::new(80)
                .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(40) });
            provider.save_stage_checkpoint(StageId::Finish, rewind).unwrap();
            provider.update_pipeline_stages(30, true).unwrap();

            attempt.verify();
            provider.write_snap_attempt(&attempt).unwrap();
            provider.save_stage_checkpoint(StageId::Finish, advanced).unwrap();
            provider.update_pipeline_stages(100, true).unwrap();
        }
    }

    #[test]
    fn test_receipts_by_block_range_empty_range() {
        let factory = create_test_provider_factory();
        let provider = factory.provider().unwrap();

        // empty range should return empty vec
        let start = 10u64;
        let end = 9u64;
        let result = provider.receipts_by_block_range(start..=end).unwrap();
        assert_eq!(result, Vec::<Vec<reth_ethereum_primitives::Receipt>>::new());
    }

    #[test]
    fn unwind_commit_waits_for_pre_commit_readers() {
        let factory = create_test_provider_factory();

        let reader = factory.provider().unwrap();
        let provider_rw = factory.unwind_provider_rw().unwrap();
        provider_rw.write_metadata("unwind-wait-test", vec![1]).unwrap();
        let (done_tx, done_rx) = mpsc::channel();

        let handle = std::thread::spawn(move || {
            let result = provider_rw.commit();
            done_tx.send(result).unwrap();
        });

        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "unwind commit should wait while an older read transaction is still open"
        );

        drop(reader);

        done_rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn unwind_commit_syncs_non_durable_db() {
        let factory = create_test_provider_factory_with_chain_spec_and_db_args(
            MAINNET.clone(),
            DatabaseArguments::test().with_sync_mode(Some(SyncMode::SafeNoSync)),
        );
        let info = || factory.db_ref().db().info().unwrap();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.write_metadata("unwind-sync-test", vec![1]).unwrap();
        provider_rw.commit().unwrap();
        assert!(
            info().last_steady_txnid() < Some(info().last_txnid() as u64),
            "safe-no-sync commits must not be steady"
        );

        let provider_rw = factory.unwind_provider_rw().unwrap();
        provider_rw.write_metadata("unwind-sync-test", vec![2]).unwrap();
        provider_rw.commit().unwrap();
        assert_eq!(
            info().last_steady_txnid(),
            Some(info().last_txnid() as u64),
            "the unwind commit must be steady"
        );
    }

    #[test]
    fn test_receipts_by_block_range_nonexistent_blocks() {
        let factory = create_test_provider_factory();
        let provider = factory.provider().unwrap();

        // non-existent blocks should return empty vecs for each block
        let result = provider.receipts_by_block_range(10..=12).unwrap();
        assert_eq!(result, vec![vec![], vec![], vec![]]);
    }

    #[test]
    fn test_receipts_by_block_range_single_block() {
        let factory = create_test_provider_factory();
        let data = BlockchainTestData::default();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.insert_block(&data.genesis.try_recover().unwrap()).unwrap();
        provider_rw
            .write_state(
                &ExecutionOutcome { first_block: 0, receipts: vec![vec![]], ..Default::default() },
                crate::OriginalValuesKnown::No,
                StateWriteConfig::default(),
            )
            .unwrap();
        provider_rw.insert_block(&data.blocks[0].0).unwrap();
        provider_rw
            .write_state(
                &data.blocks[0].1,
                crate::OriginalValuesKnown::No,
                StateWriteConfig::default(),
            )
            .unwrap();
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let result = provider.receipts_by_block_range(1..=1).unwrap();

        // should have one vec with one receipt
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].len(), 1);
        assert_eq!(result[0][0], data.blocks[0].1.receipts()[0][0]);
    }

    #[test]
    fn test_receipts_by_block_range_multiple_blocks() {
        let factory = create_test_provider_factory();
        let data = BlockchainTestData::default();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.insert_block(&data.genesis.try_recover().unwrap()).unwrap();
        provider_rw
            .write_state(
                &ExecutionOutcome { first_block: 0, receipts: vec![vec![]], ..Default::default() },
                crate::OriginalValuesKnown::No,
                StateWriteConfig::default(),
            )
            .unwrap();
        for (block, outcome) in data.blocks.iter().take(3) {
            provider_rw.insert_block(block).unwrap();
            provider_rw
                .write_state(outcome, crate::OriginalValuesKnown::No, StateWriteConfig::default())
                .unwrap();
        }
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let result = provider.receipts_by_block_range(1..=3).unwrap();

        // should have 3 vecs, each with one receipt
        assert_eq!(result.len(), 3);
        for (i, block_receipts) in result.iter().enumerate() {
            assert_eq!(block_receipts.len(), 1);
            assert_eq!(block_receipts[0], data.blocks[i].1.receipts()[0][0]);
        }
    }

    #[test]
    fn test_receipts_by_block_range_blocks_with_varying_tx_counts() {
        let factory = create_test_provider_factory();
        let data = BlockchainTestData::default();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.insert_block(&data.genesis.try_recover().unwrap()).unwrap();
        provider_rw
            .write_state(
                &ExecutionOutcome { first_block: 0, receipts: vec![vec![]], ..Default::default() },
                crate::OriginalValuesKnown::No,
                StateWriteConfig::default(),
            )
            .unwrap();

        // insert blocks 1-3 with receipts
        for (block, outcome) in data.blocks.iter().take(3) {
            provider_rw.insert_block(block).unwrap();
            provider_rw
                .write_state(outcome, crate::OriginalValuesKnown::No, StateWriteConfig::default())
                .unwrap();
        }
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let result = provider.receipts_by_block_range(1..=3).unwrap();

        // verify each block has one receipt
        assert_eq!(result.len(), 3);
        for block_receipts in &result {
            assert_eq!(block_receipts.len(), 1);
        }
    }

    #[test]
    fn test_receipts_by_block_range_partial_range() {
        let factory = create_test_provider_factory();
        let data = BlockchainTestData::default();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.insert_block(&data.genesis.try_recover().unwrap()).unwrap();
        provider_rw
            .write_state(
                &ExecutionOutcome { first_block: 0, receipts: vec![vec![]], ..Default::default() },
                crate::OriginalValuesKnown::No,
                StateWriteConfig::default(),
            )
            .unwrap();
        for (block, outcome) in data.blocks.iter().take(3) {
            provider_rw.insert_block(block).unwrap();
            provider_rw
                .write_state(outcome, crate::OriginalValuesKnown::No, StateWriteConfig::default())
                .unwrap();
        }
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();

        // request range that includes both existing and non-existing blocks
        let result = provider.receipts_by_block_range(2..=5).unwrap();
        assert_eq!(result.len(), 4);

        // blocks 2-3 should have receipts, blocks 4-5 should be empty
        assert_eq!(result[0].len(), 1); // block 2
        assert_eq!(result[1].len(), 1); // block 3
        assert_eq!(result[2].len(), 0); // block 4 (doesn't exist)
        assert_eq!(result[3].len(), 0); // block 5 (doesn't exist)

        assert_eq!(result[0][0], data.blocks[1].1.receipts()[0][0]);
        assert_eq!(result[1][0], data.blocks[2].1.receipts()[0][0]);
    }

    #[test]
    fn test_receipts_by_block_range_all_empty_blocks() {
        let factory = create_test_provider_factory();
        let mut rng = generators::rng();

        // create blocks with no transactions
        let mut blocks = Vec::new();
        for i in 0..3 {
            let block =
                random_block(&mut rng, i, BlockParams { tx_count: Some(0), ..Default::default() });
            blocks.push(block);
        }

        let provider_rw = factory.provider_rw().unwrap();
        for block in blocks {
            provider_rw.insert_block(&block.try_recover().unwrap()).unwrap();
        }
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let result = provider.receipts_by_block_range(1..=3).unwrap();

        assert_eq!(result.len(), 3);
        for block_receipts in result {
            assert_eq!(block_receipts.len(), 0);
        }
    }

    #[test]
    fn test_receipts_by_block_range_consistency_with_individual_calls() {
        let factory = create_test_provider_factory();
        let data = BlockchainTestData::default();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.insert_block(&data.genesis.try_recover().unwrap()).unwrap();
        provider_rw
            .write_state(
                &ExecutionOutcome { first_block: 0, receipts: vec![vec![]], ..Default::default() },
                crate::OriginalValuesKnown::No,
                StateWriteConfig::default(),
            )
            .unwrap();
        for (block, outcome) in data.blocks.iter().take(3) {
            provider_rw.insert_block(block).unwrap();
            provider_rw
                .write_state(outcome, crate::OriginalValuesKnown::No, StateWriteConfig::default())
                .unwrap();
        }
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();

        // get receipts using block range method
        let range_result = provider.receipts_by_block_range(1..=3).unwrap();

        // get receipts using individual block calls
        let mut individual_results = Vec::new();
        for block_num in 1..=3 {
            let receipts =
                provider.receipts_by_block(block_num.into()).unwrap().unwrap_or_default();
            individual_results.push(receipts);
        }

        assert_eq!(range_result, individual_results);
    }

    #[test]
    fn test_receipts_by_block_returns_none_for_missing_unpruned_receipts() {
        let factory = create_test_provider_factory();
        let data = BlockchainTestData::default();

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw.insert_block(&data.genesis.try_recover().unwrap()).unwrap();
        provider_rw.insert_block(&data.blocks[0].0).unwrap();
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        assert!(provider.receipts_by_block(1.into()).unwrap().is_none());
    }

    #[test]
    fn test_write_trie_updates_sorted() {
        use reth_trie::{
            updates::{StorageTrieUpdatesSorted, TrieUpdatesSorted},
            BranchNodeCompact, StorageTrieEntry,
        };

        let factory = create_test_provider_factory();
        let provider_rw = factory.provider_rw().unwrap();

        // Pre-populate account trie with data that will be deleted
        {
            let tx = provider_rw.tx_ref();
            let mut cursor = tx.cursor_write::<tables::AccountsTrie>().unwrap();

            // Add account node that will be deleted
            let to_delete = StoredNibbles(Nibbles::from_nibbles([0x3, 0x4]));
            cursor
                .upsert(
                    to_delete,
                    &BranchNodeCompact::new(
                        0b1010_1010_1010_1010, // state_mask
                        0b0000_0000_0000_0000, // tree_mask
                        0b0000_0000_0000_0000, // hash_mask
                        vec![],
                        None,
                    ),
                )
                .unwrap();

            // Add account node that will be updated
            let to_update = StoredNibbles(Nibbles::from_nibbles([0x1, 0x2]));
            cursor
                .upsert(
                    to_update,
                    &BranchNodeCompact::new(
                        0b0101_0101_0101_0101, // old state_mask (will be updated)
                        0b0000_0000_0000_0000, // tree_mask
                        0b0000_0000_0000_0000, // hash_mask
                        vec![],
                        None,
                    ),
                )
                .unwrap();
        }

        // Pre-populate storage tries with data
        let storage_address1 = B256::repeat_byte(1u8);
        let storage_address2 = B256::repeat_byte(2u8);
        {
            let tx = provider_rw.tx_ref();
            let mut storage_cursor = tx.cursor_dup_write::<tables::StoragesTrie>().unwrap();

            // Add storage nodes for address1 (one will be deleted)
            storage_cursor
                .upsert(
                    storage_address1,
                    &StorageTrieEntry {
                        nibbles: StoredNibblesSubKey(Nibbles::from_nibbles([0x2, 0x0])),
                        node: BranchNodeCompact::new(
                            0b0011_0011_0011_0011, // will be deleted
                            0b0000_0000_0000_0000,
                            0b0000_0000_0000_0000,
                            vec![],
                            None,
                        ),
                    },
                )
                .unwrap();

            // Add storage nodes for address2.
            storage_cursor
                .upsert(
                    storage_address2,
                    &StorageTrieEntry {
                        nibbles: StoredNibblesSubKey(Nibbles::from_nibbles([0xa, 0xb])),
                        node: BranchNodeCompact::new(
                            0b1100_1100_1100_1100,
                            0b0000_0000_0000_0000,
                            0b0000_0000_0000_0000,
                            vec![],
                            None,
                        ),
                    },
                )
                .unwrap();
            storage_cursor
                .upsert(
                    storage_address2,
                    &StorageTrieEntry {
                        nibbles: StoredNibblesSubKey(Nibbles::from_nibbles([0xc, 0xd])),
                        node: BranchNodeCompact::new(
                            0b0011_1100_0011_1100,
                            0b0000_0000_0000_0000,
                            0b0000_0000_0000_0000,
                            vec![],
                            None,
                        ),
                    },
                )
                .unwrap();
        }

        // Create sorted account trie updates
        let account_nodes = vec![
            (
                Nibbles::from_nibbles([0x1, 0x2]),
                Some(BranchNodeCompact::new(
                    0b1111_1111_1111_1111, // state_mask (updated)
                    0b0000_0000_0000_0000, // tree_mask
                    0b0000_0000_0000_0000, // hash_mask (no hashes)
                    vec![],
                    None,
                )),
            ),
            (Nibbles::from_nibbles([0x3, 0x4]), None), // Deletion
            (
                Nibbles::from_nibbles([0x5, 0x6]),
                Some(BranchNodeCompact::new(
                    0b1111_1111_1111_1111, // state_mask
                    0b0000_0000_0000_0000, // tree_mask
                    0b0000_0000_0000_0000, // hash_mask (no hashes)
                    vec![],
                    None,
                )),
            ),
        ];

        // Create sorted storage trie updates
        let storage_trie1 = StorageTrieUpdatesSorted {
            storage_nodes: vec![
                (
                    Nibbles::from_nibbles([0x1, 0x0]),
                    Some(BranchNodeCompact::new(
                        0b1111_0000_0000_0000, // state_mask
                        0b0000_0000_0000_0000, // tree_mask
                        0b0000_0000_0000_0000, // hash_mask (no hashes)
                        vec![],
                        None,
                    )),
                ),
                (Nibbles::from_nibbles([0x2, 0x0]), None), // Deletion of existing node
            ],
        };

        let storage_trie2 = StorageTrieUpdatesSorted {
            storage_nodes: vec![
                (Nibbles::from_nibbles([0xa, 0xb]), None),
                (Nibbles::from_nibbles([0xc, 0xd]), None),
            ],
        };

        let mut storage_tries = B256Map::default();
        storage_tries.insert(storage_address1, storage_trie1);
        storage_tries.insert(storage_address2, storage_trie2);

        let trie_updates = TrieUpdatesSorted::new(account_nodes, storage_tries);

        // Write the sorted trie updates
        let num_entries = provider_rw.write_trie_updates_sorted(&trie_updates).unwrap();

        // We should have 2 account insertions + 1 account deletion + 1 storage insertion + 3
        // storage deletions = 7
        assert_eq!(num_entries, 7);

        // Verify account trie updates were written correctly
        let tx = provider_rw.tx_ref();
        let mut cursor = tx.cursor_read::<tables::AccountsTrie>().unwrap();

        // Check first account node was updated
        let nibbles1 = StoredNibbles(Nibbles::from_nibbles([0x1, 0x2]));
        let entry1 = cursor.seek_exact(nibbles1).unwrap();
        assert!(entry1.is_some(), "Updated account node should exist");
        let expected_mask = reth_trie::TrieMask::new(0b1111_1111_1111_1111);
        assert_eq!(
            entry1.unwrap().1.state_mask,
            expected_mask,
            "Account node should have updated state_mask"
        );

        // Check deleted account node no longer exists
        let nibbles2 = StoredNibbles(Nibbles::from_nibbles([0x3, 0x4]));
        let entry2 = cursor.seek_exact(nibbles2).unwrap();
        assert!(entry2.is_none(), "Deleted account node should not exist");

        // Check new account node exists
        let nibbles3 = StoredNibbles(Nibbles::from_nibbles([0x5, 0x6]));
        let entry3 = cursor.seek_exact(nibbles3).unwrap();
        assert!(entry3.is_some(), "New account node should exist");

        // Verify storage trie updates were written correctly
        let mut storage_cursor = tx.cursor_dup_read::<tables::StoragesTrie>().unwrap();

        // Check storage for address1
        let storage_entries1: Vec<_> = storage_cursor
            .walk_dup(Some(storage_address1), None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            storage_entries1.len(),
            1,
            "Storage address1 should have 1 entry after deletion"
        );
        assert_eq!(
            storage_entries1[0].1.nibbles.0,
            Nibbles::from_nibbles([0x1, 0x0]),
            "Remaining entry should be [0x1, 0x0]"
        );

        // Check storage for address2 was removed
        let storage_entries2: Vec<_> = storage_cursor
            .walk_dup(Some(storage_address2), None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(storage_entries2.len(), 0, "Storage address2 should be empty after removal");

        provider_rw.commit().unwrap();
    }

    #[test]
    fn test_save_blocks_only_masks_trie_with_deferred_blocks() {
        use reth_trie::{
            updates::{StorageTrieUpdatesSorted, TrieUpdatesSorted},
            BranchNodeCompact, HashedPostStateSorted, HashedStorageSorted,
        };

        fn branch(mask: u16) -> BranchNodeCompact {
            BranchNodeCompact::new(mask, 0, 0, vec![], None)
        }

        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());

        let mut test_block_builder = TestBlockBuilder::eth().with_state();
        let genesis = test_block_builder.get_executed_blocks(0..1).next().unwrap();
        let blocks: Vec<_> = test_block_builder.get_executed_blocks(1..3).collect();

        let provider_rw = factory.provider_rw().unwrap();
        save_genesis(&provider_rw, &genesis).unwrap();
        provider_rw.commit().unwrap();

        let kept_account = B256::with_last_byte(0x11);
        let masked_account = B256::with_last_byte(0x12);
        let kept_storage = B256::with_last_byte(0x21);
        let masked_storage = B256::with_last_byte(0x22);
        let kept_slot = B256::with_last_byte(0x31);
        let masked_slot = B256::with_last_byte(0x32);
        let kept_account_node = Nibbles::from_nibbles([0x1, 0x2]);
        let masked_account_node = Nibbles::from_nibbles([0x1, 0x3]);
        let kept_storage_node = Nibbles::from_nibbles([0x2, 0x1]);
        let masked_storage_node = Nibbles::from_nibbles([0x2, 0x2]);
        let full_persist_base = &blocks[0];
        let deferred_trie_base = &blocks[1];

        let full_persist_hashed_state = HashedPostStateSorted::new(
            vec![
                (kept_account, Some(Account::default())),
                (masked_account, Some(Account { nonce: 1, ..Default::default() })),
            ],
            B256Map::from_iter([
                (kept_storage, HashedStorageSorted { storage_slots: vec![(kept_slot, U256::ONE)] }),
                (
                    masked_storage,
                    HashedStorageSorted { storage_slots: vec![(masked_slot, U256::from(2))] },
                ),
            ]),
        );
        let full_persist_trie_updates = TrieUpdatesSorted::new(
            vec![
                (kept_account_node, Some(branch(0b0000_1111_0000_1111))),
                (masked_account_node, Some(branch(0b1111_0000_1111_0000))),
            ],
            B256Map::from_iter([
                (
                    kept_storage,
                    StorageTrieUpdatesSorted {
                        storage_nodes: vec![(kept_storage_node, Some(branch(0b1010)))],
                    },
                ),
                (
                    masked_storage,
                    StorageTrieUpdatesSorted {
                        storage_nodes: vec![(masked_storage_node, Some(branch(0b0101)))],
                    },
                ),
            ]),
        );

        let full_persist_block = ExecutedBlock::new(
            Arc::clone(&full_persist_base.recovered_block),
            Arc::clone(&full_persist_base.execution_output),
            SortedTrieData::new(
                Arc::new(full_persist_hashed_state),
                Arc::new(full_persist_trie_updates),
            ),
        );

        let deferred_trie_hashed_state = HashedPostStateSorted::new(
            vec![(masked_account, Some(Account { nonce: 3, ..Default::default() }))],
            B256Map::from_iter([(
                masked_storage,
                HashedStorageSorted { storage_slots: vec![(masked_slot, U256::from(4))] },
            )]),
        );
        let deferred_trie_updates = TrieUpdatesSorted::new(
            vec![(masked_account_node, Some(branch(0b0011_0011)))],
            B256Map::from_iter([(
                masked_storage,
                StorageTrieUpdatesSorted {
                    storage_nodes: vec![(masked_storage_node, Some(branch(0b1100)))],
                },
            )]),
        );
        let deferred_trie_block = ExecutedBlock::new(
            Arc::clone(&deferred_trie_base.recovered_block),
            Arc::clone(&deferred_trie_base.execution_output),
            SortedTrieData::new(
                Arc::new(deferred_trie_hashed_state),
                Arc::new(deferred_trie_updates),
            ),
        );

        let provider_rw = factory.provider_rw().unwrap();
        let input = SaveBlocksInput::new(
            vec![full_persist_block.clone(), deferred_trie_block.clone()],
            0,
            0,
            2,
            0,
        );
        provider_rw.save_blocks(&input).unwrap();
        provider_rw.commit().unwrap();

        let provider_rw = factory.provider_rw().unwrap();
        let input =
            SaveBlocksInput::new(vec![full_persist_block, deferred_trie_block.clone()], 2, 0, 2, 1);
        assert!(input.persist_rest_blocks().is_empty());
        provider_rw.save_blocks(&input).unwrap();
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let tx = provider.tx_ref();
        let finish_checkpoint = provider.get_stage_checkpoint(StageId::Finish).unwrap().unwrap();
        assert_eq!(finish_checkpoint.block_number, 2);
        assert_eq!(
            finish_checkpoint.finish_stage_checkpoint().unwrap().partial_state_trie,
            Some(1)
        );
        assert!(provider.block_hash(2).unwrap().is_some());

        let mut hashed_accounts = tx.cursor_read::<tables::HashedAccounts>().unwrap();
        assert!(hashed_accounts.seek_exact(kept_account).unwrap().is_some());
        assert!(hashed_accounts.seek_exact(masked_account).unwrap().is_none());

        let mut hashed_storages = tx.cursor_dup_read::<tables::HashedStorages>().unwrap();
        assert!(hashed_storages.seek_by_key_subkey(kept_storage, kept_slot).unwrap().is_some());
        assert!(hashed_storages
            .walk_dup(Some(masked_storage), None)
            .unwrap()
            .next()
            .transpose()
            .unwrap()
            .is_none());

        let mut account_trie = tx.cursor_read::<tables::AccountsTrie>().unwrap();
        assert!(account_trie.seek_exact(StoredNibbles(kept_account_node)).unwrap().is_some());
        assert!(account_trie.seek_exact(StoredNibbles(masked_account_node)).unwrap().is_none());

        let mut storage_trie = tx.cursor_dup_read::<tables::StoragesTrie>().unwrap();
        let kept_entries: Vec<_> = storage_trie
            .walk_dup(Some(kept_storage), None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(kept_entries.len(), 1);
        assert_eq!(kept_entries[0].1.nibbles.0, kept_storage_node);

        let masked_entries: Vec<_> = storage_trie
            .walk_dup(Some(masked_storage), None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(masked_entries.is_empty());

        drop(storage_trie);
        drop(account_trie);
        drop(hashed_storages);
        drop(hashed_accounts);
        drop(provider);

        let provider_rw = factory.provider_rw().unwrap();
        let input = SaveBlocksInput::new(vec![deferred_trie_block], 2, 1, 2, 2);
        assert!(input.persist_rest_blocks().is_empty());
        provider_rw.save_blocks(&input).unwrap();
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let finish_checkpoint = provider.get_stage_checkpoint(StageId::Finish).unwrap().unwrap();
        assert_eq!(finish_checkpoint.block_number, 2);
        assert!(finish_checkpoint.finish_stage_checkpoint().is_none());

        let mut hashed_accounts =
            provider.tx_ref().cursor_read::<tables::HashedAccounts>().unwrap();
        let (_, account) = hashed_accounts.seek_exact(masked_account).unwrap().unwrap();
        assert_eq!(account.nonce, 3);

        let mut hashed_storages =
            provider.tx_ref().cursor_dup_read::<tables::HashedStorages>().unwrap();
        let storage =
            hashed_storages.seek_by_key_subkey(masked_storage, masked_slot).unwrap().unwrap();
        assert_eq!(storage.value, U256::from(4));

        let mut account_trie = provider.tx_ref().cursor_read::<tables::AccountsTrie>().unwrap();
        assert!(account_trie.seek_exact(StoredNibbles(masked_account_node)).unwrap().is_some());

        let mut storage_trie = provider.tx_ref().cursor_dup_read::<tables::StoragesTrie>().unwrap();
        let masked_entries: Vec<_> = storage_trie
            .walk_dup(Some(masked_storage), None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(masked_entries.len(), 1);
        assert_eq!(masked_entries[0].1.nibbles.0, masked_storage_node);
    }

    #[test]
    fn test_save_blocks_partial_cycles_do_not_duplicate_static_file_writes() {
        let factory = create_test_provider_factory();
        let mut test_block_builder = TestBlockBuilder::eth().with_state();

        let genesis = test_block_builder.get_executed_blocks(0..1).next().unwrap();
        let blocks: Vec<_> = test_block_builder.get_executed_blocks(1..5).collect();

        let provider_rw = factory.provider_rw().unwrap();
        save_genesis(&provider_rw, &genesis).unwrap();
        provider_rw.commit().unwrap();

        let provider_rw = factory.provider_rw().unwrap();
        let input = SaveBlocksInput::new(blocks[..2].to_vec(), 0, 0, 2, 2);
        provider_rw.save_blocks(&input).unwrap();
        provider_rw.commit().unwrap();

        let provider_rw = factory.provider_rw().unwrap();
        let input = SaveBlocksInput::new(blocks[2..].to_vec(), 2, 2, 4, 2);
        provider_rw.save_blocks(&input).unwrap();
        provider_rw.commit().unwrap();

        let provider_rw = factory.provider_rw().unwrap();
        let stale_input = SaveBlocksInput::new(vec![blocks[0].clone()], 0, 0, 1, 1);
        let err = provider_rw.save_blocks(&stale_input).unwrap_err();
        assert!(err.to_string().contains("persistence frontiers do not match Finish checkpoint"));
        drop(provider_rw);

        let provider = factory.provider().unwrap();
        let finish_checkpoint = provider.get_stage_checkpoint(StageId::Finish).unwrap().unwrap();
        assert_eq!(finish_checkpoint.block_number, 4);
        assert_eq!(
            finish_checkpoint.finish_stage_checkpoint().unwrap().partial_state_trie,
            Some(2)
        );

        let static_files = factory.static_file_provider();
        assert_eq!(static_files.get_highest_static_file_block(StaticFileSegment::Headers), Some(4));
        assert_eq!(
            static_files.get_highest_static_file_block(StaticFileSegment::Transactions),
            Some(4)
        );
        assert_eq!(
            static_files.get_highest_static_file_block(StaticFileSegment::Receipts),
            Some(4)
        );
    }

    #[test]
    fn unwind_restores_trie_nodes_masked_above_the_frontier() {
        let (factory, mut in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        let blocks = TestBlockBuilder::eth().get_executed_blocks(0..11).collect::<Vec<_>>();
        let provider = factory.provider_rw().unwrap();
        for block in &blocks {
            provider.insert_block(block.recovered_block()).unwrap();
        }
        for block in &blocks[6..] {
            in_memory_state_writer.insert_executed(block.clone());
        }
        provider
            .save_stage_checkpoint(
                StageId::Finish,
                StageCheckpoint::new(10)
                    .with_finish_stage_checkpoint(FinishCheckpoint { partial_state_trie: Some(5) }),
            )
            .unwrap();
        let address = Address::with_last_byte(1);
        // Block 9 deletes storage that existed at block 4. Its masking leaves the trie tables
        // empty despite the persisted frontier being block 5; the changeset restores that storage.
        provider
            .tx_ref()
            .put::<tables::AccountChangeSets>(
                9,
                AccountBeforeTx { address, info: Some(Account { nonce: 1, ..Default::default() }) },
            )
            .unwrap();
        for slot in 0..257 {
            provider
                .tx_ref()
                .put::<tables::StorageChangeSets>(
                    BlockNumberAddress((9, address)),
                    StorageEntry { key: B256::from(U256::from(slot)), value: U256::from(1) },
                )
                .unwrap();
        }
        provider.commit().unwrap();
        let provider = factory.provider_rw().unwrap();
        assert_eq!(provider.tx_ref().entries::<tables::StoragesTrie>().unwrap(), 0);
        provider.unwind_trie_state_from(9).unwrap();
        assert!(provider.tx_ref().entries::<tables::StoragesTrie>().unwrap() > 0);
    }

    #[test]
    fn remove_block_and_execution_above_returns_persistence_frontiers() {
        let (factory, mut in_memory_state_writer) =
            create_test_provider_factory_with_in_memory_state_writer(MAINNET.clone());
        let mut test_block_builder = TestBlockBuilder::eth().with_state();

        let genesis = test_block_builder.get_executed_blocks(0..1).next().unwrap();
        let blocks: Vec<_> = test_block_builder.get_executed_blocks(1..5).collect();

        let provider_rw = factory.provider_rw().unwrap();
        save_genesis(&provider_rw, &genesis).unwrap();
        provider_rw.commit().unwrap();

        for block in &blocks[2..] {
            in_memory_state_writer.insert_executed(block.clone());
        }

        let provider_rw = factory.provider_rw().unwrap();
        let input = SaveBlocksInput::new(blocks, 0, 0, 4, 2);
        provider_rw.save_blocks(&input).unwrap();
        provider_rw.commit().unwrap();

        let provider_rw = factory.provider_rw().unwrap();
        let frontiers = provider_rw.remove_block_and_execution_above(3).unwrap();
        assert_eq!(frontiers, PersistenceFrontiers { db_tip: 3, partial_state_trie: 2 });
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();
        let checkpoint = provider.get_stage_checkpoint(StageId::Finish).unwrap().unwrap();
        assert_eq!(
            checkpoint.finish_stage_checkpoint().and_then(|finish| finish.partial_state_trie()),
            Some(2)
        );
    }

    #[test]
    fn test_prunable_receipts_logic() {
        let insert_blocks =
            |provider_rw: &DatabaseProviderRW<_, _>, tip_block: u64, tx_count: u8| {
                let mut rng = generators::rng();
                for block_num in 0..=tip_block {
                    let block = random_block(
                        &mut rng,
                        block_num,
                        BlockParams { tx_count: Some(tx_count), ..Default::default() },
                    );
                    provider_rw.insert_block(&block.try_recover().unwrap()).unwrap();
                }
            };

        let write_receipts = |provider_rw: DatabaseProviderRW<_, _>, block: u64| {
            let outcome = ExecutionOutcome {
                first_block: block,
                receipts: vec![vec![Receipt {
                    tx_type: Default::default(),
                    success: true,
                    cumulative_gas_used: block, // identifier to assert against
                    logs: vec![],
                }]],
                ..Default::default()
            };
            provider_rw
                .write_state(&outcome, crate::OriginalValuesKnown::No, StateWriteConfig::default())
                .unwrap();
            provider_rw.commit().unwrap();
        };

        // Legacy mode (receipts in DB) - should be prunable
        {
            let factory = create_test_provider_factory();
            let storage_settings = StorageSettings::v1();
            factory.set_storage_settings_cache(storage_settings);
            let factory = factory.with_prune_modes(PruneModes {
                receipts: Some(PruneMode::Before(100)),
                ..Default::default()
            });

            let tip_block = 200u64;
            let first_block = 1u64;

            // create chain
            let provider_rw = factory.provider_rw().unwrap();
            insert_blocks(&provider_rw, tip_block, 1);
            provider_rw.commit().unwrap();

            write_receipts(
                factory.provider_rw().unwrap().with_minimum_pruning_distance(100),
                first_block,
            );
            write_receipts(
                factory.provider_rw().unwrap().with_minimum_pruning_distance(100),
                tip_block - 1,
            );

            let provider = factory.provider().unwrap();

            assert!(provider.receipts_by_block(0.into()).unwrap().is_none());
            assert!(provider
                .receipts_by_block((tip_block - 1).into())
                .unwrap()
                .is_some_and(|r| r.len() == 1));
        }

        // Static files mode
        {
            let factory = create_test_provider_factory();
            let storage_settings = StorageSettings::v2();
            factory.set_storage_settings_cache(storage_settings);
            let factory = factory.with_prune_modes(PruneModes {
                receipts: Some(PruneMode::Before(2)),
                ..Default::default()
            });

            let tip_block = 200u64;

            // create chain
            let provider_rw = factory.provider_rw().unwrap();
            insert_blocks(&provider_rw, tip_block, 1);
            provider_rw.commit().unwrap();

            // Attempt to write receipts for block 0 and 1 (should be skipped)
            write_receipts(factory.provider_rw().unwrap().with_minimum_pruning_distance(100), 0);
            write_receipts(factory.provider_rw().unwrap().with_minimum_pruning_distance(100), 1);

            assert!(factory
                .static_file_provider()
                .get_highest_static_file_tx(StaticFileSegment::Receipts)
                .is_none(),);
            assert!(factory
                .static_file_provider()
                .get_highest_static_file_block(StaticFileSegment::Receipts)
                .is_some_and(|b| b == 1),);

            // Since we have prune mode Before(2), the next receipt (block 2) should be written to
            // static files.
            write_receipts(factory.provider_rw().unwrap().with_minimum_pruning_distance(100), 2);
            assert!(factory
                .static_file_provider()
                .get_highest_static_file_tx(StaticFileSegment::Receipts)
                .is_some_and(|num| num == 2),);

            // After having a receipt already in static files, attempt to skip the next receipt by
            // changing the prune mode. It should NOT skip it and should still write the receipt,
            // since static files do not support gaps.
            let factory = factory.with_prune_modes(PruneModes {
                receipts: Some(PruneMode::Before(100)),
                ..Default::default()
            });
            let provider_rw = factory.provider_rw().unwrap().with_minimum_pruning_distance(1);
            assert!(PruneMode::Distance(1).should_prune(3, tip_block));
            write_receipts(provider_rw, 3);

            // Ensure we can only fetch the 2 last receipts.
            //
            // Test setup only has 1 tx per block and each receipt has its cumulative_gas_used set
            // to the block number it belongs to easily identify and assert.
            let provider = factory.provider().unwrap();
            assert!(EitherWriter::receipts_destination(&provider).is_static_file());
            for (num, has_receipt) in [(0, false), (1, false), (2, true), (3, true)] {
                let receipts = provider.receipts_by_block(num.into()).unwrap();
                if has_receipt {
                    assert!(receipts.is_some_and(|r| r.len() == 1));
                } else {
                    assert!(receipts.is_none());
                }

                let receipt = provider.receipt(num).unwrap();
                if has_receipt {
                    assert!(receipt.is_some_and(|r| r.cumulative_gas_used == num));
                } else {
                    assert!(receipt.is_none());
                }
            }
        }
    }

    #[test]
    fn test_unwind_storage_hashing_with_hashed_state() {
        let factory = create_test_provider_factory();
        let storage_settings = StorageSettings::v2();
        factory.set_storage_settings_cache(storage_settings);

        let address = Address::random();
        let hashed_address = keccak256(address);

        let plain_slot = B256::random();
        let hashed_slot = keccak256(plain_slot);

        let current_value = U256::from(100);
        let old_value = U256::from(42);

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .tx
            .cursor_dup_write::<tables::HashedStorages>()
            .unwrap()
            .upsert(hashed_address, &StorageEntry { key: hashed_slot, value: current_value })
            .unwrap();

        let changesets = vec![(
            BlockNumberAddress((1, address)),
            StorageEntry { key: plain_slot, value: old_value },
        )];

        let result = provider_rw.unwind_storage_hashing(changesets.into_iter()).unwrap();

        assert_eq!(result.len(), 1);
        assert!(result.contains_key(&hashed_address));
        assert!(result[&hashed_address].contains(&hashed_slot));

        let mut cursor = provider_rw.tx.cursor_dup_read::<tables::HashedStorages>().unwrap();
        let entry = cursor
            .seek_by_key_subkey(hashed_address, hashed_slot)
            .unwrap()
            .expect("entry should exist");
        assert_eq!(entry.key, hashed_slot);
        assert_eq!(entry.value, old_value);
    }

    #[test]
    fn test_write_and_remove_state_roundtrip_legacy() {
        let factory = create_test_provider_factory();
        let storage_settings = StorageSettings::v1();
        assert!(!storage_settings.use_hashed_state());
        factory.set_storage_settings_cache(storage_settings);

        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let slot = U256::from(5);
        let slot_key = B256::from(slot);
        let hashed_slot = keccak256(slot_key);

        let mut rng = generators::rng();
        let block0 =
            random_block(&mut rng, 0, BlockParams { tx_count: Some(0), ..Default::default() });
        let block1 =
            random_block(&mut rng, 1, BlockParams { tx_count: Some(0), ..Default::default() });

        {
            let provider_rw = factory.provider_rw().unwrap();
            provider_rw.insert_block(&block0.try_recover().unwrap()).unwrap();
            provider_rw.insert_block(&block1.try_recover().unwrap()).unwrap();
            provider_rw
                .tx
                .cursor_write::<tables::PlainAccountState>()
                .unwrap()
                .upsert(address, &Account::default())
                .unwrap();
            provider_rw.commit().unwrap();
        }

        let provider_rw = factory.provider_rw().unwrap();

        let mut state_init: BundleStateInit = AddressMap::default();
        let mut storage_map: B256Map<(U256, U256)> = B256Map::default();
        storage_map.insert(slot_key, (U256::ZERO, U256::from(10)));
        state_init.insert(
            address,
            (
                Some(Account::default()),
                Some(Account { nonce: 1, ..Default::default() }),
                storage_map,
            ),
        );

        let mut reverts_init: RevertsInit = HashMap::default();
        let mut block_reverts: AddressMap<AccountRevertInit> = AddressMap::default();
        block_reverts.insert(
            address,
            (
                Some(Some(Account::default())),
                vec![StorageEntry { key: slot_key, value: U256::ZERO }],
            ),
        );
        reverts_init.insert(1, block_reverts);

        let execution_outcome =
            ExecutionOutcome::new_init(state_init, reverts_init, [], vec![vec![]], 1, vec![]);

        provider_rw
            .write_state(
                &execution_outcome,
                OriginalValuesKnown::Yes,
                StateWriteConfig {
                    write_receipts: false,
                    write_account_changesets: true,
                    write_storage_changesets: true,
                },
            )
            .unwrap();

        let hashed_state =
            execution_outcome.hash_state_slow::<reth_trie::KeccakKeyHasher>().into_sorted();
        provider_rw.write_hashed_state(&hashed_state).unwrap();

        let account = provider_rw
            .tx
            .cursor_read::<tables::PlainAccountState>()
            .unwrap()
            .seek_exact(address)
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(account.nonce, 1);

        let storage_entry = provider_rw
            .tx
            .cursor_dup_read::<tables::PlainStorageState>()
            .unwrap()
            .seek_by_key_subkey(address, slot_key)
            .unwrap()
            .unwrap();
        assert_eq!(storage_entry.key, slot_key);
        assert_eq!(storage_entry.value, U256::from(10));

        let hashed_entry = provider_rw
            .tx
            .cursor_dup_read::<tables::HashedStorages>()
            .unwrap()
            .seek_by_key_subkey(hashed_address, hashed_slot)
            .unwrap()
            .unwrap();
        assert_eq!(hashed_entry.key, hashed_slot);
        assert_eq!(hashed_entry.value, U256::from(10));

        let account_cs_entries = provider_rw
            .tx
            .cursor_dup_read::<tables::AccountChangeSets>()
            .unwrap()
            .walk(Some(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!account_cs_entries.is_empty());

        let storage_cs_entries = provider_rw
            .tx
            .cursor_read::<tables::StorageChangeSets>()
            .unwrap()
            .walk(Some(BlockNumberAddress((1, address))))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(!storage_cs_entries.is_empty());
        assert_eq!(storage_cs_entries[0].1.key, slot_key);

        provider_rw.remove_state_above(0).unwrap();

        let restored_account = provider_rw
            .tx
            .cursor_read::<tables::PlainAccountState>()
            .unwrap()
            .seek_exact(address)
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(restored_account.nonce, 0);

        let storage_gone = provider_rw
            .tx
            .cursor_dup_read::<tables::PlainStorageState>()
            .unwrap()
            .seek_by_key_subkey(address, slot_key)
            .unwrap();
        assert!(storage_gone.is_none() || storage_gone.unwrap().key != slot_key);

        let account_cs_after = provider_rw
            .tx
            .cursor_dup_read::<tables::AccountChangeSets>()
            .unwrap()
            .walk(Some(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(account_cs_after.is_empty());

        let storage_cs_after = provider_rw
            .tx
            .cursor_read::<tables::StorageChangeSets>()
            .unwrap()
            .walk(Some(BlockNumberAddress((1, address))))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(storage_cs_after.is_empty());
    }

    #[test]
    fn test_unwind_storage_hashing_legacy() {
        let factory = create_test_provider_factory();
        let storage_settings = StorageSettings::v1();
        assert!(!storage_settings.use_hashed_state());
        factory.set_storage_settings_cache(storage_settings);

        let address = Address::random();
        let hashed_address = keccak256(address);

        let plain_slot = B256::random();
        let hashed_slot = keccak256(plain_slot);

        let current_value = U256::from(100);
        let old_value = U256::from(42);

        let provider_rw = factory.provider_rw().unwrap();
        provider_rw
            .tx
            .cursor_dup_write::<tables::HashedStorages>()
            .unwrap()
            .upsert(hashed_address, &StorageEntry { key: hashed_slot, value: current_value })
            .unwrap();

        let changesets = vec![(
            BlockNumberAddress((1, address)),
            StorageEntry { key: plain_slot, value: old_value },
        )];

        let result = provider_rw.unwind_storage_hashing(changesets.into_iter()).unwrap();

        assert_eq!(result.len(), 1);
        assert!(result.contains_key(&hashed_address));
        assert!(result[&hashed_address].contains(&hashed_slot));

        let mut cursor = provider_rw.tx.cursor_dup_read::<tables::HashedStorages>().unwrap();
        let entry = cursor
            .seek_by_key_subkey(hashed_address, hashed_slot)
            .unwrap()
            .expect("entry should exist");
        assert_eq!(entry.key, hashed_slot);
        assert_eq!(entry.value, old_value);
    }

    #[test]
    fn test_write_state_hashed() {
        use reth_trie::{HashedPostState, KeccakKeyHasher};

        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());

        let address = Address::with_last_byte(1);
        let slot = U256::from(5);
        let slot_key = B256::from(slot);
        let hashed_address = keccak256(address);
        let hashed_slot = keccak256(slot_key);

        {
            let sf = factory.static_file_provider();
            let mut hw = sf.latest_writer(StaticFileSegment::Headers).unwrap();
            let h0 = alloy_consensus::Header { number: 0, ..Default::default() };
            hw.append_header(&h0, &B256::ZERO).unwrap();
            let h1 = alloy_consensus::Header { number: 1, ..Default::default() };
            hw.append_header(&h1, &B256::ZERO).unwrap();
            hw.commit().unwrap();

            let mut aw = sf.latest_writer(StaticFileSegment::AccountChangeSets).unwrap();
            aw.append_account_changeset(vec![], 0).unwrap();
            aw.commit().unwrap();

            let mut sw = sf.latest_writer(StaticFileSegment::StorageChangeSets).unwrap();
            sw.append_storage_changeset(vec![], 0).unwrap();
            sw.commit().unwrap();
        }

        let provider_rw = factory.provider_rw().unwrap();

        let bundle = BundleState::builder(1..=1)
            .state_present_account_info(
                address,
                AccountInfo { nonce: 1, balance: U256::from(10), ..Default::default() },
            )
            .state_storage(address, HashMap::from_iter([(slot, (U256::ZERO, U256::from(10)))]))
            .revert_account_info(1, address, Some(None))
            .revert_storage(1, address, vec![(slot, U256::ZERO)])
            .build();

        let execution_outcome = ExecutionOutcome::new(bundle.clone(), vec![vec![]], 1, Vec::new());

        provider_rw
            .tx
            .put::<tables::BlockBodyIndices>(
                1,
                StoredBlockBodyIndices { first_tx_num: 0, tx_count: 0 },
            )
            .unwrap();

        provider_rw
            .write_state(
                &execution_outcome,
                OriginalValuesKnown::Yes,
                StateWriteConfig {
                    write_receipts: false,
                    write_account_changesets: true,
                    write_storage_changesets: true,
                },
            )
            .unwrap();

        let hashed_state =
            HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle.state()).into_sorted();
        provider_rw.write_hashed_state(&hashed_state).unwrap();

        let plain_storage_entries = provider_rw
            .tx
            .cursor_dup_read::<tables::PlainStorageState>()
            .unwrap()
            .walk(None)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(plain_storage_entries.is_empty());

        let hashed_entry = provider_rw
            .tx
            .cursor_dup_read::<tables::HashedStorages>()
            .unwrap()
            .seek_by_key_subkey(hashed_address, hashed_slot)
            .unwrap()
            .unwrap();
        assert_eq!(hashed_entry.key, hashed_slot);
        assert_eq!(hashed_entry.value, U256::from(10));

        provider_rw.static_file_provider().commit().unwrap();

        let sf = factory.static_file_provider();
        let storage_cs = sf.storage_changeset(1).unwrap();
        assert!(!storage_cs.is_empty());
        assert_eq!(storage_cs[0].1.key, slot_key);

        let account_cs = sf.account_block_changeset(1).unwrap();
        assert!(!account_cs.is_empty());
        assert_eq!(account_cs[0].address, address);
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum StorageMode {
        V1,
        V2,
    }

    fn run_save_blocks_and_verify(mode: StorageMode) {
        use alloy_primitives::map::{FbBuildHasher, HashMap};

        let factory = create_test_provider_factory();

        match mode {
            StorageMode::V1 => factory.set_storage_settings_cache(StorageSettings::v1()),
            StorageMode::V2 => factory.set_storage_settings_cache(StorageSettings::v2()),
        }

        let num_blocks = 3u64;
        let accounts_per_block = 5usize;
        let slots_per_account = 3usize;

        let genesis = SealedBlock::<reth_ethereum_primitives::Block>::from_sealed_parts(
            SealedHeader::new(
                Header { number: 0, difficulty: U256::ONE, ..Default::default() },
                B256::ZERO,
            ),
            Default::default(),
        );

        let genesis_executed: ExecutedBlock = ExecutedBlock::new(
            Arc::new(genesis.try_recover().unwrap()),
            Arc::new(BlockExecutionOutput {
                result: BlockExecutionResult {
                    receipts: vec![],
                    requests: Default::default(),
                    gas_used: 0,
                    blob_gas_used: 0,
                },
                state: Default::default(),
            }),
            SortedTrieData::default(),
        );
        let provider_rw = factory.provider_rw().unwrap();
        save_genesis(&provider_rw, &genesis_executed).unwrap();
        provider_rw.commit().unwrap();

        let mut blocks: Vec<ExecutedBlock> = Vec::new();
        let mut parent_hash = B256::ZERO;

        for block_num in 1..=num_blocks {
            let mut builder = BundleState::builder(block_num..=block_num);

            for acct_idx in 0..accounts_per_block {
                let address = Address::with_last_byte((block_num * 10 + acct_idx as u64) as u8);
                let info = AccountInfo {
                    nonce: block_num,
                    balance: U256::from(block_num * 100 + acct_idx as u64),
                    ..Default::default()
                };

                let storage: HashMap<U256, (U256, U256), FbBuildHasher<32>> = (1..=
                    slots_per_account as u64)
                    .map(|s| {
                        (
                            U256::from(s + acct_idx as u64 * 100),
                            (U256::ZERO, U256::from(block_num * 1000 + s)),
                        )
                    })
                    .collect();

                let revert_storage: Vec<(U256, U256)> = (1..=slots_per_account as u64)
                    .map(|s| (U256::from(s + acct_idx as u64 * 100), U256::ZERO))
                    .collect();

                builder = builder
                    .state_present_account_info(address, info)
                    .revert_account_info(block_num, address, Some(None))
                    .state_storage(address, storage)
                    .revert_storage(block_num, address, revert_storage);
            }

            let bundle = builder.build();

            let hashed_state =
                HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle.state()).into_sorted();

            let header = Header {
                number: block_num,
                parent_hash,
                difficulty: U256::ONE,
                ..Default::default()
            };
            let block = SealedBlock::<reth_ethereum_primitives::Block>::seal_parts(
                header,
                Default::default(),
            );
            parent_hash = block.hash();

            let executed = ExecutedBlock::new(
                Arc::new(block.try_recover().unwrap()),
                Arc::new(BlockExecutionOutput {
                    result: BlockExecutionResult {
                        receipts: vec![],
                        requests: Default::default(),
                        gas_used: 0,
                        blob_gas_used: 0,
                    },
                    state: bundle,
                }),
                SortedTrieData::new(Arc::new(hashed_state), Default::default()),
            );
            blocks.push(executed);
        }

        let provider_rw = factory.provider_rw().unwrap();
        let input = SaveBlocksInput::new(blocks, 0, 0, num_blocks, num_blocks);
        provider_rw.save_blocks(&input).unwrap();
        provider_rw.commit().unwrap();

        let provider = factory.provider().unwrap();

        for block_num in 1..=num_blocks {
            for acct_idx in 0..accounts_per_block {
                let address = Address::with_last_byte((block_num * 10 + acct_idx as u64) as u8);
                let hashed_address = keccak256(address);

                let ha_entry = provider
                    .tx_ref()
                    .cursor_read::<tables::HashedAccounts>()
                    .unwrap()
                    .seek_exact(hashed_address)
                    .unwrap();
                assert!(
                    ha_entry.is_some(),
                    "HashedAccounts missing for block {block_num} acct {acct_idx}"
                );

                for s in 1..=slots_per_account as u64 {
                    let slot = U256::from(s + acct_idx as u64 * 100);
                    let slot_key = B256::from(slot);
                    let hashed_slot = keccak256(slot_key);

                    let hs_entry = provider
                        .tx_ref()
                        .cursor_dup_read::<tables::HashedStorages>()
                        .unwrap()
                        .seek_by_key_subkey(hashed_address, hashed_slot)
                        .unwrap();
                    assert!(
                        hs_entry.is_some(),
                        "HashedStorages missing for block {block_num} acct {acct_idx} slot {s}"
                    );
                    let entry = hs_entry.unwrap();
                    assert_eq!(entry.key, hashed_slot);
                    assert_eq!(entry.value, U256::from(block_num * 1000 + s));
                }
            }
        }

        for block_num in 1..=num_blocks {
            let header = provider.header_by_number(block_num).unwrap();
            assert!(header.is_some(), "Header missing for block {block_num}");

            let indices = provider.block_body_indices(block_num).unwrap();
            assert!(indices.is_some(), "BlockBodyIndices missing for block {block_num}");
        }

        let plain_accounts = provider.tx_ref().entries::<tables::PlainAccountState>().unwrap();
        let plain_storage = provider.tx_ref().entries::<tables::PlainStorageState>().unwrap();

        if mode == StorageMode::V2 {
            assert_eq!(plain_accounts, 0, "v2: PlainAccountState should be empty");
            assert_eq!(plain_storage, 0, "v2: PlainStorageState should be empty");

            let mdbx_account_cs = provider.tx_ref().entries::<tables::AccountChangeSets>().unwrap();
            assert_eq!(mdbx_account_cs, 0, "v2: AccountChangeSets in MDBX should be empty");

            let mdbx_storage_cs = provider.tx_ref().entries::<tables::StorageChangeSets>().unwrap();
            assert_eq!(mdbx_storage_cs, 0, "v2: StorageChangeSets in MDBX should be empty");

            provider.static_file_provider().commit().unwrap();
            let sf = factory.static_file_provider();

            for block_num in 1..=num_blocks {
                let account_cs = sf.account_block_changeset(block_num).unwrap();
                assert!(
                    !account_cs.is_empty(),
                    "v2: static file AccountChangeSets should exist for block {block_num}"
                );

                let storage_cs = sf.storage_changeset(block_num).unwrap();
                assert!(
                    !storage_cs.is_empty(),
                    "v2: static file StorageChangeSets should exist for block {block_num}"
                );

                for (_, entry) in &storage_cs {
                    assert!(
                        entry.key != keccak256(entry.key),
                        "v2: static file storage changeset should have plain slot keys"
                    );
                }
            }

            let rocksdb = factory.rocksdb_provider();
            for block_num in 1..=num_blocks {
                for acct_idx in 0..accounts_per_block {
                    let address = Address::with_last_byte((block_num * 10 + acct_idx as u64) as u8);
                    let shards = rocksdb.account_history_shards(address).unwrap();
                    assert!(
                        !shards.is_empty(),
                        "v2: RocksDB AccountsHistory missing for block {block_num} acct {acct_idx}"
                    );

                    for s in 1..=slots_per_account as u64 {
                        let slot = U256::from(s + acct_idx as u64 * 100);
                        let slot_key = B256::from(slot);
                        let shards = rocksdb.storage_history_shards(address, slot_key).unwrap();
                        assert!(
                            !shards.is_empty(),
                            "v2: RocksDB StoragesHistory missing for block {block_num} acct {acct_idx} slot {s}"
                        );
                    }
                }
            }
        } else {
            assert!(plain_accounts > 0, "v1: PlainAccountState should not be empty");
            assert!(plain_storage > 0, "v1: PlainStorageState should not be empty");

            let mdbx_account_cs = provider.tx_ref().entries::<tables::AccountChangeSets>().unwrap();
            assert!(mdbx_account_cs > 0, "v1: AccountChangeSets in MDBX should not be empty");

            let mdbx_storage_cs = provider.tx_ref().entries::<tables::StorageChangeSets>().unwrap();
            assert!(mdbx_storage_cs > 0, "v1: StorageChangeSets in MDBX should not be empty");

            for block_num in 1..=num_blocks {
                let storage_entries: Vec<_> = provider
                    .tx_ref()
                    .cursor_dup_read::<tables::StorageChangeSets>()
                    .unwrap()
                    .walk_range(BlockNumberAddress::range(block_num..=block_num))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                assert!(
                    !storage_entries.is_empty(),
                    "v1: MDBX StorageChangeSets should have entries for block {block_num}"
                );

                for (_, entry) in &storage_entries {
                    let slot_key = B256::from(entry.key);
                    assert!(
                        slot_key != keccak256(slot_key),
                        "v1: storage changeset keys should be plain (not hashed)"
                    );
                }
            }

            let mdbx_account_history =
                provider.tx_ref().entries::<tables::AccountsHistory>().unwrap();
            assert!(mdbx_account_history > 0, "v1: AccountsHistory in MDBX should not be empty");

            let mdbx_storage_history =
                provider.tx_ref().entries::<tables::StoragesHistory>().unwrap();
            assert!(mdbx_storage_history > 0, "v1: StoragesHistory in MDBX should not be empty");
        }
    }

    #[test]
    fn test_save_blocks_v1_table_assertions() {
        run_save_blocks_and_verify(StorageMode::V1);
    }

    #[test]
    fn test_save_blocks_v2_table_assertions() {
        run_save_blocks_and_verify(StorageMode::V2);
    }

    #[test]
    fn test_write_and_remove_state_roundtrip_v2() {
        let factory = create_test_provider_factory();
        let storage_settings = StorageSettings::v2();
        assert!(storage_settings.use_hashed_state());
        factory.set_storage_settings_cache(storage_settings);

        let address = Address::with_last_byte(1);
        let hashed_address = keccak256(address);
        let slot = U256::from(5);
        let slot_key = B256::from(slot);
        let hashed_slot = keccak256(slot_key);

        {
            let sf = factory.static_file_provider();
            let mut hw = sf.latest_writer(StaticFileSegment::Headers).unwrap();
            let h0 = alloy_consensus::Header { number: 0, ..Default::default() };
            hw.append_header(&h0, &B256::ZERO).unwrap();
            let h1 = alloy_consensus::Header { number: 1, ..Default::default() };
            hw.append_header(&h1, &B256::ZERO).unwrap();
            hw.commit().unwrap();

            let mut aw = sf.latest_writer(StaticFileSegment::AccountChangeSets).unwrap();
            aw.append_account_changeset(vec![], 0).unwrap();
            aw.commit().unwrap();

            let mut sw = sf.latest_writer(StaticFileSegment::StorageChangeSets).unwrap();
            sw.append_storage_changeset(vec![], 0).unwrap();
            sw.commit().unwrap();
        }

        {
            let provider_rw = factory.provider_rw().unwrap();
            provider_rw
                .tx
                .put::<tables::BlockBodyIndices>(
                    0,
                    StoredBlockBodyIndices { first_tx_num: 0, tx_count: 0 },
                )
                .unwrap();
            provider_rw
                .tx
                .put::<tables::BlockBodyIndices>(
                    1,
                    StoredBlockBodyIndices { first_tx_num: 0, tx_count: 0 },
                )
                .unwrap();
            provider_rw
                .tx
                .cursor_write::<tables::HashedAccounts>()
                .unwrap()
                .upsert(hashed_address, &Account::default())
                .unwrap();
            provider_rw.commit().unwrap();
        }

        let provider_rw = factory.provider_rw().unwrap();

        let bundle = BundleState::builder(1..=1)
            .state_present_account_info(
                address,
                AccountInfo { nonce: 1, balance: U256::from(10), ..Default::default() },
            )
            .state_storage(address, HashMap::from_iter([(slot, (U256::ZERO, U256::from(10)))]))
            .revert_account_info(1, address, Some(None))
            .revert_storage(1, address, vec![(slot, U256::ZERO)])
            .build();

        let execution_outcome = ExecutionOutcome::new(bundle.clone(), vec![vec![]], 1, Vec::new());

        provider_rw
            .write_state(
                &execution_outcome,
                OriginalValuesKnown::Yes,
                StateWriteConfig {
                    write_receipts: false,
                    write_account_changesets: true,
                    write_storage_changesets: true,
                },
            )
            .unwrap();

        let hashed_state =
            HashedPostState::from_bundle_state::<KeccakKeyHasher>(bundle.state()).into_sorted();
        provider_rw.write_hashed_state(&hashed_state).unwrap();

        let hashed_account = provider_rw
            .tx
            .cursor_read::<tables::HashedAccounts>()
            .unwrap()
            .seek_exact(hashed_address)
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(hashed_account.nonce, 1);

        let hashed_entry = provider_rw
            .tx
            .cursor_dup_read::<tables::HashedStorages>()
            .unwrap()
            .seek_by_key_subkey(hashed_address, hashed_slot)
            .unwrap()
            .unwrap();
        assert_eq!(hashed_entry.key, hashed_slot);
        assert_eq!(hashed_entry.value, U256::from(10));

        let plain_accounts = provider_rw.tx.entries::<tables::PlainAccountState>().unwrap();
        assert_eq!(plain_accounts, 0, "v2: PlainAccountState should be empty");

        let plain_storage = provider_rw.tx.entries::<tables::PlainStorageState>().unwrap();
        assert_eq!(plain_storage, 0, "v2: PlainStorageState should be empty");

        provider_rw.static_file_provider().commit().unwrap();

        let sf = factory.static_file_provider();
        let storage_cs = sf.storage_changeset(1).unwrap();
        assert!(!storage_cs.is_empty(), "v2: storage changesets should be in static files");
        assert_eq!(storage_cs[0].1.key, slot_key, "v2: changeset key should be plain");

        provider_rw.remove_state_above(0).unwrap();

        let restored_account = provider_rw
            .tx
            .cursor_read::<tables::HashedAccounts>()
            .unwrap()
            .seek_exact(hashed_address)
            .unwrap();
        assert!(
            restored_account.is_none(),
            "v2: account should be removed (didn't exist before block 1)"
        );

        let storage_gone = provider_rw
            .tx
            .cursor_dup_read::<tables::HashedStorages>()
            .unwrap()
            .seek_by_key_subkey(hashed_address, hashed_slot)
            .unwrap();
        assert!(
            storage_gone.is_none() || storage_gone.unwrap().key != hashed_slot,
            "v2: storage should be reverted (removed or different key)"
        );

        let mdbx_storage_cs = provider_rw.tx.entries::<tables::StorageChangeSets>().unwrap();
        assert_eq!(mdbx_storage_cs, 0, "v2: MDBX StorageChangeSets should remain empty");

        let mdbx_account_cs = provider_rw.tx.entries::<tables::AccountChangeSets>().unwrap();
        assert_eq!(mdbx_account_cs, 0, "v2: MDBX AccountChangeSets should remain empty");
    }

    #[test]
    fn test_unwind_storage_history_indices_v2() {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v2());

        let address = Address::with_last_byte(1);
        let slot_key = B256::with_last_byte(42);

        {
            let rocksdb = factory.rocksdb_provider();
            let mut batch = rocksdb.batch();
            batch.append_storage_history_shard(address, slot_key, vec![3u64, 7, 10]).unwrap();
            batch.commit().unwrap();

            let shards = rocksdb.storage_history_shards(address, slot_key).unwrap();
            assert!(!shards.is_empty(), "history should be written to rocksdb");
        }

        let provider_rw = factory.provider_rw().unwrap();

        let changesets = vec![
            (
                BlockNumberAddress((7, address)),
                StorageEntry { key: slot_key, value: U256::from(5) },
            ),
            (
                BlockNumberAddress((10, address)),
                StorageEntry { key: slot_key, value: U256::from(8) },
            ),
        ];

        let count = provider_rw.unwind_storage_history_indices(changesets.into_iter()).unwrap();
        assert_eq!(count, 2);

        provider_rw.commit().unwrap();

        let rocksdb = factory.rocksdb_provider();
        let shards = rocksdb.storage_history_shards(address, slot_key).unwrap();

        assert!(
            !shards.is_empty(),
            "history shards should still exist with block 3 after partial unwind"
        );

        let all_blocks: Vec<u64> = shards.iter().flat_map(|(_, list)| list.iter()).collect();
        assert!(all_blocks.contains(&3), "block 3 should remain");
        assert!(!all_blocks.contains(&7), "block 7 should be unwound");
        assert!(!all_blocks.contains(&10), "block 10 should be unwound");
    }

    #[test]
    fn test_chain_state_block_numbers_are_read_by_exact_key() {
        for (finalized, safe) in
            [(None, None), (None, Some(100)), (Some(90), None), (Some(90), Some(100))]
        {
            let factory = create_test_provider_factory();
            let provider = factory.provider_rw().unwrap();
            if let Some(block_number) = finalized {
                provider.save_finalized_block_number(block_number).unwrap();
            }
            if let Some(block_number) = safe {
                provider.save_safe_block_number(block_number).unwrap();
            }

            assert_eq!(provider.last_finalized_block_number().unwrap(), finalized);
            assert_eq!(provider.last_safe_block_number().unwrap(), safe);
            provider.commit().unwrap();

            let provider = factory.provider().unwrap();
            assert_eq!(provider.last_finalized_block_number().unwrap(), finalized);
            assert_eq!(provider.last_safe_block_number().unwrap(), safe);
        }
    }

    #[test]
    fn take_state_outcome_stops_at_execution_tip() {
        let factory = create_test_provider_factory();
        factory.set_storage_settings_cache(StorageSettings::v1());
        let provider = factory.database_provider_rw().unwrap();
        let tx = provider.tx_ref();
        for block in 0..=3 {
            tx.put::<tables::BlockBodyIndices>(
                block,
                StoredBlockBodyIndices { first_tx_num: 0, tx_count: 0 },
            )
            .unwrap();
        }
        // State above the execution tip must still be reverted.
        tx.put::<tables::AccountChangeSets>(
            3,
            AccountBeforeTx { address: Address::ZERO, info: None },
        )
        .unwrap();
        tx.put::<tables::PlainAccountState>(Address::ZERO, Account::default()).unwrap();
        let sf = factory.static_file_provider();
        let mut headers = sf.latest_writer(StaticFileSegment::Headers).unwrap();
        for number in 0..=3 {
            let header = Header { number, ..Default::default() };
            headers.append_header(&header, &header.hash_slow()).unwrap();
        }
        headers.commit().unwrap();
        drop(headers);
        assert_eq!(provider.last_block_number().unwrap(), 3);
        let outcome = provider.take_state_above(1, 2).unwrap();
        assert_eq!(outcome.first_block(), 2);
        assert_eq!(outcome.len(), 1);
        assert_eq!(tx.get::<tables::PlainAccountState>(Address::ZERO).unwrap(), None);
    }

    fn hashed_accounts_table<TX: DbTx + 'static, N: NodeTypes>(
        provider: &DatabaseProvider<TX, N>,
    ) -> Vec<(B256, Account)> {
        provider
            .tx
            .cursor_read::<tables::HashedAccounts>()
            .unwrap()
            .walk(None)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn hashed_storages_table<TX: DbTx + 'static, N: NodeTypes>(
        provider: &DatabaseProvider<TX, N>,
    ) -> Vec<(B256, StorageEntry)> {
        provider
            .tx
            .cursor_dup_read::<tables::HashedStorages>()
            .unwrap()
            .walk(None)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Hashed storage as a map, the way the table holds it.
    type StorageModel = BTreeMap<B256, BTreeMap<B256, U256>>;

    /// The [`tables::HashedStorages`] rows that hold `model`, in table order.
    fn storage_rows(model: &StorageModel) -> Vec<(B256, StorageEntry)> {
        model
            .iter()
            .flat_map(|(hashed_address, slots)| {
                slots.iter().map(|(key, value)| {
                    (*hashed_address, StorageEntry { key: *key, value: *value })
                })
            })
            .collect()
    }

    /// Applies one slot change to `model`: zero values delete the slot.
    fn apply_slot(model: &mut StorageModel, hashed_address: B256, key: B256, value: U256) {
        let slots = model.entry(hashed_address).or_default();
        if value.is_zero() {
            slots.remove(&key);
        } else {
            slots.insert(key, value);
        }
        if slots.is_empty() {
            model.remove(&hashed_address);
        }
    }

    fn account(nonce: u64) -> Account {
        Account { nonce, ..Default::default() }
    }

    type AccountChangesets = Vec<(BlockNumber, AccountBeforeTx)>;
    type StorageChangesets = Vec<(BlockNumberAddress, StorageEntry)>;

    /// Deterministic changes with many repeated addresses and slots, zero values and deleted
    /// accounts, large enough to take the parallel hashing path.
    fn hashing_fixture() -> (AccountChangesets, StorageChangesets) {
        let address = |i: u64| Address::from_word(keccak256(i.to_be_bytes()));
        let slot = |i: u64| keccak256((i + 1_000_000).to_be_bytes());
        let mut accounts = Vec::new();
        let mut storages = Vec::new();
        for block in 0..200u64 {
            for i in 0..30u64 {
                let n = block * 31 + i * 7;
                let info = (n % 5 != 0).then(|| account(n));
                accounts.push((block, AccountBeforeTx { address: address(n % 1_000), info }));
            }
            for a in 0..8u64 {
                for i in 0..5u64 {
                    let n = block * 13 + a * 11 + i;
                    let value = U256::from(keccak256(n.to_be_bytes()).0[0] % 4);
                    storages.push((
                        BlockNumberAddress((block, address((block + a) % 20))),
                        StorageEntry { key: slot(n % 97), value },
                    ));
                }
            }
        }
        assert!(storages.len() > PARALLEL_HASHING_THRESHOLD);
        (accounts, storages)
    }

    #[test]
    fn insert_account_for_hashing_keeps_last_entry() {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let (a, b, c) =
            (Address::with_last_byte(1), Address::with_last_byte(2), Address::with_last_byte(3));
        provider
            .insert_account_for_hashing([(a, Some(account(1))), (b, Some(account(1)))])
            .unwrap();

        let result = provider
            .insert_account_for_hashing([
                (a, Some(account(2))),
                (c, Some(account(1))),
                (b, None),
                (a, Some(account(3))),
                (c, None),
            ])
            .unwrap();

        let expected = BTreeMap::from([
            (keccak256(a), Some(account(3))),
            (keccak256(b), None),
            (keccak256(c), None),
        ]);
        assert_eq!(result, expected);
        assert_eq!(hashed_accounts_table(&provider), vec![(keccak256(a), account(3))]);
    }

    #[test]
    fn unwind_account_hashing_keeps_earliest_entry() {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let (a, b, c) =
            (Address::with_last_byte(1), Address::with_last_byte(2), Address::with_last_byte(3));
        provider
            .insert_account_for_hashing([(a, Some(account(9))), (b, Some(account(9)))])
            .unwrap();

        // `a` changed in blocks 1 and 2, `b` was created in block 1 and `c` deleted in block 2.
        let changesets = [
            (1, AccountBeforeTx { address: a, info: Some(account(1)) }),
            (1, AccountBeforeTx { address: b, info: None }),
            (2, AccountBeforeTx { address: a, info: Some(account(2)) }),
            (2, AccountBeforeTx { address: c, info: Some(account(5)) }),
            (2, AccountBeforeTx { address: b, info: Some(account(4)) }),
        ];
        let result = provider.unwind_account_hashing(changesets.iter()).unwrap();

        let expected = BTreeMap::from([
            (keccak256(a), Some(account(1))),
            (keccak256(b), None),
            (keccak256(c), Some(account(5))),
        ]);
        assert_eq!(result, expected);
        let mut table = vec![(keccak256(a), account(1)), (keccak256(c), account(5))];
        table.sort_unstable_by_key(|(hashed_address, _)| *hashed_address);
        assert_eq!(hashed_accounts_table(&provider), table);
    }

    #[test]
    fn insert_storage_for_hashing_keeps_last_value() {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let (a, b, c) =
            (Address::with_last_byte(1), Address::with_last_byte(2), Address::with_last_byte(3));
        let (s1, s2, s3) =
            (B256::with_last_byte(1), B256::with_last_byte(2), B256::with_last_byte(3));
        let entry = |key, value: u64| StorageEntry { key, value: U256::from(value) };
        provider
            .insert_storage_for_hashing([
                (a, vec![entry(s1, 1), entry(s2, 1)]),
                (b, vec![entry(s1, 1)]),
            ])
            .unwrap();

        let result = provider
            .insert_storage_for_hashing([
                // Repeated slot: the last value wins. Zero deletes the slot.
                (a, vec![entry(s1, 2), entry(s2, 0), entry(s3, 3), entry(s1, 4)]),
                // An unchanged slot is kept.
                (b, vec![entry(s1, 1)]),
                // Storage of a repeated address is replaced as a whole.
                (c, vec![entry(s1, 7)]),
                (c, vec![entry(s2, 8)]),
                // An address without entries is still reported.
                (Address::with_last_byte(4), vec![]),
            ])
            .unwrap();

        let expected = B256Map::from_iter([
            (keccak256(a), BTreeSet::from([keccak256(s1), keccak256(s2), keccak256(s3)])),
            (keccak256(b), BTreeSet::from([keccak256(s1)])),
            (keccak256(c), BTreeSet::from([keccak256(s2)])),
            (keccak256(Address::with_last_byte(4)), BTreeSet::new()),
        ]);
        assert_eq!(result, expected);

        let mut model = StorageModel::new();
        for (address, slot, value) in [(a, s1, 4), (a, s3, 3), (b, s1, 1), (c, s2, 8)] {
            apply_slot(&mut model, keccak256(address), keccak256(slot), U256::from(value));
        }
        assert_eq!(hashed_storages_table(&provider), storage_rows(&model));
    }

    #[test]
    fn unwind_storage_hashing_keeps_earliest_value() {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let (a, b) = (Address::with_last_byte(1), Address::with_last_byte(2));
        let (s1, s2, s3) =
            (B256::with_last_byte(1), B256::with_last_byte(2), B256::with_last_byte(3));
        let entry = |key, value: u64| StorageEntry { key, value: U256::from(value) };
        provider
            .insert_storage_for_hashing([
                (a, vec![entry(s1, 9), entry(s2, 9)]),
                (b, vec![entry(s1, 9)]),
            ])
            .unwrap();

        let changesets = vec![
            (BlockNumberAddress((1, a)), entry(s1, 1)),
            // `s2` was created in block 1, so unwinding deletes it.
            (BlockNumberAddress((1, a)), entry(s2, 0)),
            (BlockNumberAddress((1, b)), entry(s1, 9)),
            (BlockNumberAddress((2, a)), entry(s1, 2)),
            (BlockNumberAddress((2, a)), entry(s2, 5)),
            // `s3` was cleared in block 2, so unwinding restores it.
            (BlockNumberAddress((2, a)), entry(s3, 3)),
        ];
        let result = provider.unwind_storage_hashing(changesets.into_iter()).unwrap();

        let expected = B256Map::from_iter([
            (keccak256(a), BTreeSet::from([keccak256(s1), keccak256(s2), keccak256(s3)])),
            (keccak256(b), BTreeSet::from([keccak256(s1)])),
        ]);
        assert_eq!(result, expected);

        let mut model = StorageModel::new();
        for (address, slot, value) in [(a, s1, 1), (a, s3, 3), (b, s1, 9)] {
            apply_slot(&mut model, keccak256(address), keccak256(slot), U256::from(value));
        }
        assert_eq!(hashed_storages_table(&provider), storage_rows(&model));
    }

    /// Compares the hashing writes against applying every change one by one in the order the
    /// methods define: input order for inserts and reverse changeset order for unwinds.
    #[test]
    #[allow(clippy::clone_on_copy)]
    fn hashing_writes_match_sequential_application() {
        let factory = create_test_provider_factory();
        let provider = factory.provider_rw().unwrap();
        let (account_changesets, storage_changesets) = hashing_fixture();

        // Inserts: the last entry of a key wins.
        let accounts =
            account_changesets.iter().map(|(_, e)| (e.address, e.info.clone())).collect::<Vec<_>>();
        let mut expected_accounts = BTreeMap::new();
        for (address, info) in &accounts {
            expected_accounts.insert(keccak256(address), info.clone());
        }
        assert_eq!(provider.insert_account_for_hashing(accounts).unwrap(), expected_accounts);
        let mut account_table = expected_accounts
            .iter()
            .filter_map(|(hashed_address, info)| Some((*hashed_address, info.clone()?)))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            hashed_accounts_table(&provider),
            account_table.clone().into_iter().collect::<Vec<_>>()
        );

        let mut storages: Vec<(Address, Vec<StorageEntry>)> = Vec::new();
        for (BlockNumberAddress((_, address)), entry) in &storage_changesets {
            match storages.iter_mut().find(|(a, _)| a == address) {
                Some((_, entries)) => entries.push(*entry),
                None => storages.push((*address, vec![*entry])),
            }
        }
        let mut model = StorageModel::new();
        let mut expected_keys = B256Map::<BTreeSet<B256>>::default();
        for (address, entries) in &storages {
            for entry in entries {
                let (hashed_address, key) = (keccak256(address), keccak256(entry.key));
                apply_slot(&mut model, hashed_address, key, entry.value);
                expected_keys.entry(hashed_address).or_default().insert(key);
            }
        }
        assert_eq!(provider.insert_storage_for_hashing(storages).unwrap(), expected_keys);
        assert_eq!(hashed_storages_table(&provider), storage_rows(&model));

        // Unwinds: the earliest entry of a key wins.
        let mut expected_accounts = BTreeMap::new();
        for (_, entry) in account_changesets.iter().rev() {
            let hashed_address = keccak256(entry.address);
            expected_accounts.insert(hashed_address, entry.info.clone());
            match &entry.info {
                Some(info) => account_table.insert(hashed_address, info.clone()),
                None => account_table.remove(&hashed_address),
            };
        }
        assert_eq!(
            provider.unwind_account_hashing(account_changesets.iter()).unwrap(),
            expected_accounts
        );
        assert_eq!(hashed_accounts_table(&provider), account_table.into_iter().collect::<Vec<_>>());

        let mut expected_keys = B256Map::<BTreeSet<B256>>::default();
        for (BlockNumberAddress((_, address)), entry) in storage_changesets.iter().rev() {
            let (hashed_address, key) = (keccak256(address), keccak256(entry.key));
            apply_slot(&mut model, hashed_address, key, entry.value);
            expected_keys.entry(hashed_address).or_default().insert(key);
        }
        assert_eq!(
            provider.unwind_storage_hashing(storage_changesets.into_iter()).unwrap(),
            expected_keys
        );
        assert_eq!(hashed_storages_table(&provider), storage_rows(&model));
    }
}
