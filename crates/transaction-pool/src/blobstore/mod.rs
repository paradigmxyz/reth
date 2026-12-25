//! Storage for blob data of EIP4844 transactions.

pub use alloy_eips::eip7594::BlobTransactionCellSidecar;
use alloy_eips::{
    eip4844::{env_settings::EnvKzgSettings, BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1},
    eip7594::{
        blob_data_cells, BlobCellMask, BlobTransactionSidecarEip7594,
        BlobTransactionSidecarVariant, Cell, CELLS_PER_EXT_BLOB,
    },
};
use alloy_primitives::{map::FbBuildHasher, TxHash, B256};
pub use converter::BlobSidecarConverter;
pub use disk::{DiskFileBlobStore, DiskFileBlobStoreConfig, OpenDiskFileBlobStore};
pub use mem::InMemoryBlobStore;
pub use noop::NoopBlobStore;
use reth_concurrency::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    parking_lot::Mutex,
    time::Instant,
};
use reth_lru::LruMap;
use std::{fmt, ops::Deref, sync::Arc, time::Duration};
use tracing::{error, warn};
pub use tracker::{BlobStoreCanonTracker, BlobStoreUpdates};

pub(crate) mod cells;
mod converter;
pub mod disk;
mod mem;
mod noop;
mod tracker;

/// Most bytes of sidecars rebuilt from cells to keep in memory.
const MAX_REBUILT_SIDECARS_SIZE: usize = 64 * 1024 * 1024;

/// Most bytes of cells computed from full sidecars to keep in memory.
const MAX_COMPUTED_CELLS_SIZE: usize = 64 * 1024 * 1024;

/// Most blobs to compute cells for at once, ~60 ms of work at ~1.9 ms per blob.
const MAX_COMPUTED_CELL_BLOBS: u32 = 32;

/// Refill of one blob to compute, ~15 ms of work a second at ~1.9 ms per blob.
const COMPUTED_CELL_BLOB_REFILL: Duration = Duration::from_millis(125);

/// Blob cell availability stored for a transaction.
///
/// Bit `i` corresponds to cell index `i`. The two words are stored least-significant first: index
/// `0` contains cells `0..64` and index `1` contains cells `64..128`.
#[derive(Debug, Clone)]
pub struct BlobCellAvailability(Arc<[AtomicU64; 2]>);

impl BlobCellAvailability {
    const LOW_WORD: usize = 0;
    const HIGH_WORD: usize = 1;

    /// Creates availability for the cells in `mask`.
    pub fn new(mask: BlobCellMask) -> Self {
        let bits = mask.bits();
        Self(Arc::new([AtomicU64::new(bits as u64), AtomicU64::new((bits >> 64) as u64)]))
    }

    /// Returns full availability for all blob cells.
    pub fn full() -> Self {
        Self::new(BlobCellMask::ALL)
    }

    /// Returns a snapshot of the available cells.
    ///
    /// The two words are loaded independently. After publication, writers only add bits so a
    /// concurrent snapshot can understate availability but never overstate it.
    pub fn get(&self) -> BlobCellMask {
        let low = self.0[Self::LOW_WORD].load(Ordering::Relaxed) as u128;
        let high = self.0[Self::HIGH_WORD].load(Ordering::Relaxed) as u128;
        BlobCellMask::from_bits((high << 64) | low)
    }

    /// Returns true if all blob cells are available.
    pub fn is_full(&self) -> bool {
        self.get() == BlobCellMask::ALL
    }

    /// Marks every cell as available, once the missing cells were rebuilt.
    pub fn set_full(&self) {
        self.set(BlobCellMask::ALL);
    }

    // Sets availability before pool publication or after storing cells.
    pub(crate) fn set(&self, mask: BlobCellMask) {
        let bits = mask.bits();
        self.0[Self::LOW_WORD].store(bits as u64, Ordering::Relaxed);
        self.0[Self::HIGH_WORD].store((bits >> 64) as u64, Ordering::Relaxed);
    }
}

impl PartialEq for BlobCellAvailability {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Eq for BlobCellAvailability {}

/// A blob sidecar paired with its shared cell availability.
///
/// A sidecar fetched as cells keeps them in [`Self::cells`] until validation turns them into a
/// full sidecar, or keeps them as they are for a sampler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PooledBlobSidecar {
    sidecar: BlobTransactionSidecarVariant,
    availability: BlobCellAvailability,
    cells: Option<Arc<BlobTransactionCellSidecar>>,
    // Every cell of the full sidecar, computed by validation, so the store can serve them.
    pub(crate) computed_cells: Option<Arc<Vec<Cell>>>,
}

impl PooledBlobSidecar {
    /// Creates a sidecar with the given shared cell availability.
    pub const fn new(
        sidecar: BlobTransactionSidecarVariant,
        availability: BlobCellAvailability,
    ) -> Self {
        Self { sidecar, availability, cells: None, computed_cells: None }
    }

    /// Creates a sidecar from fetched cells. Validation keeps the full sidecar they rebuild, or
    /// keeps a sampler's cells as they are.
    pub fn from_cells(cells: BlobTransactionCellSidecar) -> Self {
        Self {
            sidecar: cells.without_blobs().into(),
            availability: BlobCellAvailability::new(cells.mask()),
            cells: Some(Arc::new(cells)),
            computed_cells: None,
        }
    }

    /// Returns the wrapped sidecar.
    pub const fn sidecar(&self) -> &BlobTransactionSidecarVariant {
        &self.sidecar
    }

    /// Returns whether this is an EIP-7594 sidecar.
    pub const fn is_eip7594(&self) -> bool {
        self.sidecar.is_eip7594()
    }

    /// Returns the shared cell availability.
    pub const fn availability(&self) -> &BlobCellAvailability {
        &self.availability
    }

    /// Consumes the wrapper and returns the sidecar.
    pub fn into_sidecar(self) -> BlobTransactionSidecarVariant {
        self.sidecar
    }

    /// Returns the fetched cells, if this sidecar was created with [`Self::from_cells`].
    pub fn cells(&self) -> Option<&BlobTransactionCellSidecar> {
        self.cells.as_deref()
    }

    // Takes the fetched cells out, leaving none.
    pub(crate) const fn take_cells(&mut self) -> Option<Arc<BlobTransactionCellSidecar>> {
        self.cells.take()
    }

    // Replaces the fetched cells with the full sidecar they rebuild, which still needs validation.
    pub(crate) fn set_full_sidecar(&mut self, sidecar: BlobTransactionSidecarEip7594) {
        self.sidecar = BlobTransactionSidecarVariant::Eip7594(sidecar);
        self.cells = None;
    }

    /// Creates a full sidecar with every cell its validation computed, as the validator passes it
    /// to the blob store.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_computed_cells(sidecar: BlobTransactionSidecarEip7594, cells: Vec<Cell>) -> Self {
        Self {
            computed_cells: Some(cells.into()),
            ..BlobTransactionSidecarVariant::Eip7594(sidecar).into()
        }
    }
}

impl Deref for PooledBlobSidecar {
    type Target = BlobTransactionSidecarVariant;

    fn deref(&self) -> &Self::Target {
        &self.sidecar
    }
}

impl From<BlobTransactionSidecarVariant> for PooledBlobSidecar {
    fn from(sidecar: BlobTransactionSidecarVariant) -> Self {
        // TODO: Initialize this with the actual mask once sparse sidecars are supported.
        Self::new(sidecar, BlobCellAvailability::full())
    }
}

/// A blob store that can be used to store blob data of EIP4844 transactions.
///
/// This type is responsible for keeping track of blob data until it is no longer needed (after
/// finalization).
///
/// Note: this is Clone because it is expected to be wrapped in an Arc.
pub trait BlobStore: fmt::Debug + Send + Sync + 'static {
    /// Inserts the blob sidecar into the store
    fn insert(&self, tx: B256, data: PooledBlobSidecar) -> Result<(), BlobStoreError>;

    /// Inserts multiple blob sidecars into the store
    fn insert_all(&self, txs: Vec<(B256, PooledBlobSidecar)>) -> Result<(), BlobStoreError>;

    /// Inserts a validated sidecar that keeps only some cells, preserving any full sidecar and
    /// replacing an earlier sample for the same transaction.
    ///
    /// The default rebuilds the blobs and inserts the full sidecar, so it fails with too few cells.
    /// A store meant to hold samples must override it, because a sample the store rejects stays
    /// pooled but is never announced or included.
    fn insert_cells(
        &self,
        tx: B256,
        data: BlobTransactionCellSidecar,
    ) -> Result<(), BlobStoreError> {
        if self.contains(tx)? {
            return Ok(())
        }
        let sidecar = data
            .recover(self.kzg_settings().get())
            .map_err(|err| BlobStoreError::Other(Box::new(err)))?;
        self.insert(tx, BlobTransactionSidecarVariant::Eip7594(sidecar).into())
    }

    /// Deletes the blob sidecar from the store
    fn delete(&self, tx: B256) -> Result<(), BlobStoreError>;

    /// Deletes multiple blob sidecars from the store
    fn delete_all(&self, txs: Vec<B256>) -> Result<(), BlobStoreError>;

    /// A maintenance function that can be called periodically to clean up the blob store, returns
    /// the number of successfully deleted blobs and the number of failed deletions.
    ///
    /// This is intended to be called in the background to clean up any old or unused data, in case
    /// the store uses deferred cleanup: [`DiskFileBlobStore`]
    fn cleanup(&self) -> BlobStoreCleanupStat;

    /// Retrieves the decoded blob data for the given transaction hash.
    fn get(&self, tx: B256) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError>;

    /// Retrieves the EIP-7594 sidecar of `tx` without its blobs, as served to eth/72 peers.
    ///
    /// Unlike [`Self::get`], this also returns sidecars stored only as cells. Returns `None` if
    /// `tx` is missing or has a legacy sidecar.
    fn get_without_blobs(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionSidecarEip7594>, BlobStoreError> {
        Ok(self.get(tx)?.and_then(|sidecar| sidecar.as_eip7594().map(without_blobs)))
    }

    /// Returns the stored sample for `tx` with its cells and their column mask.
    ///
    /// Returns `None` if no sample is stored. Stores without support for samples use this default.
    fn get_cell_sidecar(
        &self,
        _tx: B256,
    ) -> Result<Option<BlobTransactionCellSidecar>, BlobStoreError> {
        Ok(None)
    }

    /// Checks if the given transaction hash is in the blob store.
    ///
    /// This is also true for a transaction stored only as cells, even if [`Self::get`] cannot
    /// rebuild its blobs.
    fn contains(&self, tx: B256) -> Result<bool, BlobStoreError>;

    /// Retrieves all decoded blob data for the given transaction hashes.
    ///
    /// This only returns the blobs that were found in the store.
    /// If there's no blob it will not be returned.
    ///
    /// Note: this is not guaranteed to return the blobs in the same order as the input.
    fn get_all(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError>;

    /// Returns the exact [`BlobTransactionSidecarVariant`] for the given transaction hashes in the
    /// exact order they were requested.
    ///
    /// Returns an error if any of the blobs are not found in the blob store.
    fn get_exact(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError>;

    /// Return the [`BlobAndProofV1`]s for a list of blob versioned hashes.
    fn get_by_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError>;

    /// Return the [`BlobAndProofV2`]s for a list of blob versioned hashes.
    /// Blobs and proofs are returned only if they are present for _all_ requested
    /// versioned hashes.
    ///
    /// This differs from [`BlobStore::get_by_versioned_hashes_v1`] in that it also returns all the
    /// cell proofs in [`BlobAndProofV2`] supported by the EIP-7594 blob sidecar variant.
    ///
    /// The response also differs from [`BlobStore::get_by_versioned_hashes_v1`] in that this
    /// returns `None` if any of the requested versioned hashes are not present in the blob store:
    /// e.g. where v1 would return `[A, None, C]` v2 would return `None`. See also <https://github.com/ethereum/execution-apis/blob/main/src/engine/osaka.md#engine_getblobsv2>
    fn get_by_versioned_hashes_v2(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError>;

    /// Return the [`BlobAndProofV2`]s for a list of blob versioned hashes.
    ///
    /// The response is always the same length as the request. Missing or older-version blobs are
    /// returned as `None` elements.
    fn get_by_versioned_hashes_v3(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError>;

    /// Return the [`BlobCellsAndProofsV1`]s for a list of blob versioned hashes and requested cell
    /// indices.
    ///
    /// The response is always the same length as the request. Missing or older-version blobs are
    /// returned as `None` elements.
    fn get_by_versioned_hashes_v4(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError>;

    /// Return whether each requested blob versioned hash is available.
    ///
    /// A blob stored only as cells counts as available only if enough of them are kept to rebuild
    /// it. The response is always the same length and order as the request.
    fn has_versioned_hashes(&self, versioned_hashes: &[B256]) -> Result<Vec<bool>, BlobStoreError>;

    /// Returns all requested cells for all blobs belonging to the transaction.
    ///
    /// The `cell_mask` is applied independently to every blob in the tx.
    ///
    /// Returned cells are flattened in blob order, then cell-index order. Returns `None` if the
    /// transaction isn't stored or its cells can't be computed within the budget.
    ///
    /// Example:
    /// If the tx contains blobs `[blob0, blob1]` and the requested indices are
    /// `[2, 5, 9]`, the returned vector is:
    ///
    /// ```text
    /// [
    ///   blob0_cell2,
    ///   blob0_cell5,
    ///   blob0_cell9,
    ///   blob1_cell2,
    ///   blob1_cell5,
    ///   blob1_cell9,
    /// ]
    /// ```
    fn get_cells(
        &self,
        tx_hash: TxHash,
        cell_mask: BlobCellMask,
    ) -> Result<Option<Vec<Cell>>, BlobStoreError>;

    /// Data size of all transactions in the blob store.
    fn data_size_hint(&self) -> Option<usize>;

    /// How many blobs are in the blob store.
    fn blobs_len(&self) -> usize;

    /// Sets the KZG settings blobs are rebuilt from cells with, called when the pool is created.
    /// A store that keeps them must also return them from [`Self::kzg_settings`].
    fn set_kzg_settings(&self, _settings: EnvKzgSettings) {}

    /// Returns the KZG settings the default [`Self::insert_cells`] rebuilds blobs with.
    fn kzg_settings(&self) -> EnvKzgSettings {
        EnvKzgSettings::Default
    }
}

/// Error variants that can occur when interacting with a blob store.
#[derive(Debug, thiserror::Error)]
pub enum BlobStoreError {
    /// Thrown if the blob sidecar is not found for a given transaction hash but was required.
    #[error("blob sidecar not found for transaction {0:?}")]
    MissingSidecar(B256),
    /// Failed to decode the stored blob data.
    #[error("failed to decode blob data: {0}")]
    DecodeError(#[from] alloy_rlp::Error),
    /// Other implementation specific error.
    #[error(transparent)]
    Other(Box<dyn core::error::Error + Send + Sync>),
}

/// Keeps track of the size of the blob store.
#[derive(Debug, Default)]
pub(crate) struct BlobStoreSize {
    data_size: AtomicUsize,
    num_blobs: AtomicUsize,
}

impl BlobStoreSize {
    #[inline]
    pub(crate) fn add_size(&self, add: usize) {
        self.data_size.fetch_add(add, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn sub_size(&self, sub: usize) {
        let _ = self.data_size.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            Some(current.saturating_sub(sub))
        });
    }

    #[inline]
    pub(crate) fn update_len(&self, len: usize) {
        self.num_blobs.store(len, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn inc_len(&self, add: usize) {
        self.num_blobs.fetch_add(add, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn sub_len(&self, sub: usize) {
        let _ = self.num_blobs.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            Some(current.saturating_sub(sub))
        });
    }

    #[inline]
    pub(crate) fn data_size(&self) -> usize {
        self.data_size.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn blobs_len(&self) -> usize {
        self.num_blobs.load(Ordering::Relaxed)
    }
}

impl PartialEq for BlobStoreSize {
    fn eq(&self, other: &Self) -> bool {
        self.data_size.load(Ordering::Relaxed) == other.data_size.load(Ordering::Relaxed) &&
            self.num_blobs.load(Ordering::Relaxed) == other.num_blobs.load(Ordering::Relaxed)
    }
}

/// Returns `sidecar` with its commitments and cell proofs, but no blobs.
fn without_blobs(sidecar: &BlobTransactionSidecarEip7594) -> BlobTransactionSidecarEip7594 {
    BlobTransactionSidecarEip7594::new(
        Vec::new(),
        sidecar.commitments.clone(),
        sidecar.cell_proofs.clone(),
    )
}

/// Sidecars rebuilt from stored cells, so reads don't rebuild them on every call.
///
/// Evicts the least recently used sidecars past [`MAX_REBUILT_SIDECARS_SIZE`].
#[derive(Debug)]
pub(crate) struct RebuiltSidecars {
    cache: Mutex<RebuiltCache>,
    // Most bytes to keep, [`MAX_REBUILT_SIDECARS_SIZE`] outside tests.
    max_size: usize,
}

impl RebuiltSidecars {
    /// Returns the cached sidecar, or rebuilds it outside the lock if `cells` is recoverable.
    pub(crate) fn get_or_rebuild(
        &self,
        tx: TxHash,
        cells: &BlobTransactionCellSidecar,
    ) -> Option<Arc<BlobTransactionSidecarVariant>> {
        let settings = {
            let cache = &mut *self.cache.lock();
            if let Some(sidecar) = cache.sidecars.get(&tx) {
                return Some(Arc::clone(sidecar))
            }
            cache.kzg_settings.clone()
        };
        if !cells.is_recoverable() {
            return None
        }
        let settings = settings.get();
        // Joining kept data columns is far cheaper than recovering the blobs. Only the kept
        // cells' proofs were checked when stored, so the joined sidecar's proofs are checked too.
        let joined = BlobCellMask::DATA_COLUMNS.is_subset_of(cells.mask()).then(|| {
            let hashes = cells.versioned_hashes().collect::<Vec<_>>();
            cells::to_full_sidecar(cells, settings)
                .and_then(|sidecar| sidecar.validate(&hashes, settings).map(|()| sidecar))
        });
        let rebuilt = match joined {
            Some(Ok(sidecar)) => Ok(sidecar),
            joined => {
                if let Some(Err(err)) = joined {
                    warn!(target: "txpool::blob", %err, ?tx, "Stored cell proofs failed to verify");
                }
                cells.recover(settings)
            }
        };
        let sidecar = match rebuilt {
            Ok(sidecar) => Arc::new(BlobTransactionSidecarVariant::Eip7594(sidecar)),
            Err(err) => {
                // Stored cells are validated, so this is a local fault.
                error!(target: "txpool::blob", %err, ?tx, "Failed to rebuild blobs from cells");
                return None
            }
        };
        let cache = &mut *self.cache.lock();
        // A concurrent read may have rebuilt it first.
        if let Some(cached) = cache.sidecars.get(&tx) {
            return Some(Arc::clone(cached))
        }
        cache.size += sidecar.size();
        cache.sidecars.insert(tx, Arc::clone(&sidecar));
        while cache.size > self.max_size &&
            let Some((_, evicted)) = cache.sidecars.pop_oldest()
        {
            cache.size -= evicted.size();
        }
        Some(sidecar)
    }

    /// Drops the rebuilt sidecar of `tx`, if any.
    pub(crate) fn remove(&self, tx: &TxHash) {
        let cache = &mut *self.cache.lock();
        if let Some(evicted) = cache.sidecars.remove(tx) {
            cache.size -= evicted.size();
        }
    }

    /// Sets the KZG settings later rebuilds use.
    pub(crate) fn set_kzg_settings(&self, settings: EnvKzgSettings) {
        self.cache.lock().kzg_settings = settings;
    }

    /// Returns the KZG settings rebuilds use.
    pub(crate) fn kzg_settings(&self) -> EnvKzgSettings {
        self.cache.lock().kzg_settings.clone()
    }
}

impl Default for RebuiltSidecars {
    fn default() -> Self {
        Self {
            cache: Mutex::new(RebuiltCache {
                sidecars: LruMap::with_hasher(u32::MAX, Default::default()),
                size: 0,
                kzg_settings: EnvKzgSettings::Default,
            }),
            max_size: MAX_REBUILT_SIDECARS_SIZE,
        }
    }
}

// The rebuilt sidecars, least recently used first out, their total size, and the KZG settings
// they're rebuilt with.
#[derive(Debug)]
struct RebuiltCache {
    sidecars: LruMap<TxHash, Arc<BlobTransactionSidecarVariant>, FbBuildHasher<32>>,
    size: usize,
    kzg_settings: EnvKzgSettings,
}

/// Every cell of the full sidecars whose parity cells were requested, so serving them to several
/// peers computes them once.
///
/// Computing cells is charged to one budget shared by all peers.
///
/// Evicts the least recently used cells past [`MAX_COMPUTED_CELLS_SIZE`]. A transaction hash
/// commits to its versioned hashes, which full sidecars are checked against when stored, so cached
/// cells never go stale. Cells of a deleted transaction can be cached again by a request racing the
/// delete, or by one the disk store serves from its blob cache, and stay until evicted.
#[derive(Debug)]
pub(crate) struct ComputedCells {
    cache: Mutex<ComputedCache>,
    // Most bytes to keep, [`MAX_COMPUTED_CELLS_SIZE`] outside tests.
    max_size: usize,
}

impl ComputedCells {
    /// Returns the cells of `sidecar` at the columns in `cell_mask`. Data cells are copied from the
    /// blobs, any parity cell computes every cell of `tx` outside the lock unless they are cached.
    /// Returns `None` if they aren't cached and the budget is used up.
    pub(crate) fn matching_cells(
        &self,
        tx: TxHash,
        sidecar: &BlobTransactionSidecarEip7594,
        cell_mask: BlobCellMask,
    ) -> Result<Option<Vec<Cell>>, BlobStoreError> {
        self.matching_cells_with_clock(tx, sidecar, cell_mask, Instant::now)
    }

    // Sample the clock only when a cache miss needs to reserve computation time.
    fn matching_cells_with_clock(
        &self,
        tx: TxHash,
        sidecar: &BlobTransactionSidecarEip7594,
        cell_mask: BlobCellMask,
        now: impl FnOnce() -> Instant,
    ) -> Result<Option<Vec<Cell>>, BlobStoreError> {
        if cell_mask.is_subset_of(BlobCellMask::DATA_COLUMNS) {
            let mut cells = Vec::with_capacity(sidecar.blobs.len() * cell_mask.count());
            for blob in &sidecar.blobs {
                let data = blob_data_cells(blob);
                cells.extend(cell_mask.selected_indices().map(|index| Cell::from(data[index])));
            }
            return Ok(Some(cells))
        }
        let cached = {
            let cache = &mut *self.cache.lock();
            let cached = cache.cells.get(&tx).cloned();
            // Any peer can ask for uncached cells, so computing them shares one budget. Past it
            // they're skipped, as EIP-8070 allows.
            if cached.is_none() && !cache.spend(now(), sidecar.blobs.len()) {
                return Ok(None)
            }
            cached
        };
        let cells = match cached {
            Some(cells) => cells,
            None => {
                let cells: Arc<Vec<Cell>> = sidecar
                    .compute_cells()
                    .map_err(|err| BlobStoreError::Other(Box::new(err)))?
                    .into();
                self.insert(tx, Arc::clone(&cells));
                cells
            }
        };
        Ok(cell_mask.matching_cells_from_computed_cells(&cells))
    }

    /// Returns the cells and proofs of the blobs matching `versioned_hashes`, by index in it.
    /// Parity cells come from the cache. On a miss only the matched blobs are computed, uncached
    /// and outside the budget, so only trusted callers such as the engine API use this.
    pub(crate) fn match_versioned_hashes(
        &self,
        tx: TxHash,
        sidecar: &BlobTransactionSidecarEip7594,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<(usize, BlobCellsAndProofsV1)>, BlobStoreError> {
        let compute = || {
            sidecar
                .match_versioned_hashes_cells(versioned_hashes, cell_mask)
                .map(Iterator::collect)
                .map_err(|err| BlobStoreError::Other(Box::new(err)))
        };
        if cell_mask.is_subset_of(BlobCellMask::DATA_COLUMNS) {
            return compute()
        }
        let hashes = sidecar.versioned_hashes().collect::<Vec<_>>();
        let matches = versioned_hashes
            .iter()
            .enumerate()
            .filter_map(|(idx, requested)| {
                Some((idx, hashes.iter().position(|hash| hash == requested)?))
            })
            .collect::<Vec<_>>();
        // The stores ask every sidecar they hold, and reading the cache would promote them all.
        if matches.is_empty() {
            return Ok(Vec::new())
        }
        let cached = self.cache.lock().cells.get(&tx).cloned();
        let Some(cells) = cached else { return compute() };
        // A blob without all of its cells or proofs is skipped, as alloy does.
        let (cells, _) = cells.as_chunks::<CELLS_PER_EXT_BLOB>();
        let (proofs, _) = sidecar.cell_proofs.as_chunks::<CELLS_PER_EXT_BLOB>();
        Ok(matches
            .into_iter()
            .filter_map(|(idx, blob)| {
                let (cells, proofs) = (cells.get(blob)?, proofs.get(blob)?);
                let found = BlobCellsAndProofsV1 {
                    blob_cells: cell_mask.selected_indices().map(|i| Some(cells[i])).collect(),
                    proofs: cell_mask.selected_indices().map(|i| Some(proofs[i])).collect(),
                };
                Some((idx, found))
            })
            .collect())
    }

    /// Caches the cells validation computed for `tx`, if any, and returns the sidecar to store.
    pub(crate) fn insert_pooled(
        &self,
        tx: TxHash,
        pooled: PooledBlobSidecar,
    ) -> BlobTransactionSidecarVariant {
        if let Some(cells) = pooled.computed_cells {
            self.insert(tx, cells);
        }
        pooled.sidecar
    }

    // Caches every cell of `tx`.
    fn insert(&self, tx: TxHash, cells: Arc<Vec<Cell>>) {
        let cache = &mut *self.cache.lock();
        // A concurrent request may have computed them first. Empty cells add no size, so caching
        // them would escape the eviction.
        if cells.is_empty() || cache.cells.contains(&tx) {
            return
        }
        cache.size += size_of_val(cells.as_slice());
        cache.cells.insert(tx, cells);
        while cache.size > self.max_size &&
            let Some((_, evicted)) = cache.cells.pop_oldest()
        {
            cache.size -= size_of_val(evicted.as_slice());
        }
    }

    /// Whether the cells of `tx` at `cell_mask` are free to serve or fit in the budget.
    pub(crate) fn can_compute(&self, tx: &TxHash, cell_mask: BlobCellMask) -> bool {
        if cell_mask.is_subset_of(BlobCellMask::DATA_COLUMNS) {
            return true
        }
        let cache = self.cache.lock();
        cache.cells.contains(tx) || cache.has_budget(Instant::now())
    }

    /// Drops the computed cells of `tx`, if any.
    pub(crate) fn remove(&self, tx: &TxHash) {
        let cache = &mut *self.cache.lock();
        if let Some(evicted) = cache.cells.remove(tx) {
            cache.size -= size_of_val(evicted.as_slice());
        }
    }
}

impl Default for ComputedCells {
    fn default() -> Self {
        Self {
            cache: Mutex::new(ComputedCache {
                cells: LruMap::with_hasher(u32::MAX, Default::default()),
                size: 0,
                full_at: Instant::now(),
            }),
            max_size: MAX_COMPUTED_CELLS_SIZE,
        }
    }
}

// The computed cells, least recently used first out, their total size, and when the compute budget
// is full again.
#[derive(Debug)]
struct ComputedCache {
    cells: LruMap<TxHash, Arc<Vec<Cell>>, FbBuildHasher<32>>,
    size: usize,
    full_at: Instant,
}

impl ComputedCache {
    /// Spends `blobs` of the compute budget at `now`, or returns `false` if none is left.
    fn spend(&mut self, now: Instant, blobs: usize) -> bool {
        if !self.has_budget(now) {
            return false
        }
        self.full_at = self.full_at.max(now) +
            COMPUTED_CELL_BLOB_REFILL * u32::try_from(blobs).unwrap_or(u32::MAX);
        true
    }

    /// Whether any of the compute budget is left at `now`.
    fn has_budget(&self, now: Instant) -> bool {
        self.full_at.saturating_duration_since(now) <=
            COMPUTED_CELL_BLOB_REFILL * (MAX_COMPUTED_CELL_BLOBS - 1)
    }
}

/// Statistics for the cleanup operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlobStoreCleanupStat {
    /// the number of successfully deleted blobs
    pub delete_succeed: usize,
    /// the number of failed deletions
    pub delete_failed: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blobstore::cells::tests::{fixture, subset};
    use alloy_eips::{eip4844::Blob, eip7594::CELLS_PER_EXT_BLOB};

    // Checks that `store` serves parity columns from the cells validation kept, and without them
    // as alloy computes them, caching nothing.
    pub(super) fn assert_serves_parity_cells(store: &impl BlobStore, computed: &ComputedCells) {
        let (full, all) = fixture();
        let cell_mask = BlobCellMask::from_bits(1 | 1 << 100 | 1 << 127);
        let mut request = full.versioned_hashes().collect::<Vec<_>>();
        request.reverse();
        let mut expected = vec![None; request.len()];
        for (idx, found) in full.match_versioned_hashes_cells(&request, cell_mask).unwrap() {
            expected[idx] = Some(found);
        }

        // Altered cells, which only the cache can return.
        let alter = |cell: &mut Cell| cell[0] ^= 0xff;
        let mut kept = all.cells().to_vec();
        kept.iter_mut().for_each(alter);
        let mut altered = expected.clone();
        altered.iter_mut().flatten().flat_map(|f| &mut f.blob_cells).flatten().for_each(alter);

        let tx = B256::random();
        store.insert(tx, PooledBlobSidecar::with_computed_cells(full.clone(), kept)).unwrap();
        assert_eq!(store.get_by_versioned_hashes_v4(&request, cell_mask).unwrap(), altered);
        computed.remove(&tx);
        assert_eq!(store.get_by_versioned_hashes_v4(&request, cell_mask).unwrap(), expected);
        assert!(!computed.cache.lock().cells.contains(&tx));
    }

    // A store with the sizes it counts for a cell sidecar and for the full sidecar.
    struct TestStore {
        store: Box<dyn BlobStore>,
        cells_size: usize,
        full_size: usize,
        _dir: Option<tempfile::TempDir>,
    }

    // An in-memory and a disk store for `cells`.
    fn stores(cells: &BlobTransactionCellSidecar) -> Vec<TestStore> {
        let (full, _) = fixture();
        let full = BlobTransactionSidecarVariant::Eip7594(full.clone());
        let dir = tempfile::tempdir().unwrap();
        let disk = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        vec![
            TestStore {
                store: Box::new(InMemoryBlobStore::default()),
                cells_size: cells.size(),
                full_size: full.size(),
                _dir: None,
            },
            TestStore {
                store: Box::new(disk),
                cells_size: disk::encode_cells(cells).len(),
                full_size: full.rlp_encoded_fields_length(),
                _dir: Some(dir),
            },
        ]
    }

    #[expect(dead_code)]
    struct DynStore {
        store: Box<dyn BlobStore>,
    }

    #[reth_concurrency::test]
    fn blob_cell_availability_uses_cell_index_bit_order() {
        let availability =
            BlobCellAvailability(Arc::new([AtomicU64::new(1), AtomicU64::new(1 << 1)]));

        let mask = availability.get();
        assert!(mask.contains(0));
        assert!(mask.contains(65));
        assert_eq!(mask.count(), 2);
    }

    #[reth_concurrency::test]
    fn set_full_marks_every_cell_for_every_clone() {
        let availability = BlobCellAvailability::new(BlobCellMask::from_bits(1));
        let shared = availability.clone();
        availability.set_full();
        assert!(shared.is_full());
    }

    #[reth_concurrency::test]
    fn rebuilt_sidecars_are_cached_within_their_size() {
        let (full, _) = fixture();
        let full = Arc::new(BlobTransactionSidecarVariant::Eip7594(full.clone()));
        let half = subset(BlobCellMask::from_bits(u128::MAX / 3));
        let too_few = subset(BlobCellMask::from_bits(1));
        let (first, second) = (B256::random(), B256::random());

        let rebuilt = RebuiltSidecars { max_size: full.size(), ..Default::default() };
        assert_eq!(rebuilt.get_or_rebuild(first, &too_few), None);
        assert_eq!(rebuilt.get_or_rebuild(first, &half), Some(full.clone()));
        // A cached sidecar is returned without rebuilding, even from unrecoverable cells.
        assert_eq!(rebuilt.get_or_rebuild(first, &too_few), Some(full.clone()));

        // Caching a second one goes over the size, so the first is evicted.
        assert_eq!(rebuilt.get_or_rebuild(second, &half), Some(full.clone()));
        assert_eq!(rebuilt.get_or_rebuild(first, &too_few), None);
        assert_eq!(rebuilt.get_or_rebuild(second, &too_few), Some(full));
        rebuilt.remove(&second);
        let cache = rebuilt.cache.lock();
        assert!(cache.sidecars.is_empty());
        assert_eq!(cache.size, 0);
    }

    #[reth_concurrency::test]
    fn rebuilt_sidecars_join_kept_data_columns() {
        let (full, _) = fixture();
        let data = subset(BlobCellMask::DATA_COLUMNS);
        let rebuilt = RebuiltSidecars::default();
        let sidecar = rebuilt.get_or_rebuild(B256::random(), &data).unwrap();
        assert_eq!(sidecar.as_eip7594(), Some(full));

        // The proofs of columns not kept were never checked, so a bad one is recovered instead.
        // The first blob is zero and all its proofs are equal, so a proof of the second is copied.
        let mut proofs = data.proofs().to_vec();
        proofs[2 * CELLS_PER_EXT_BLOB - 1] = proofs[CELLS_PER_EXT_BLOB];
        let bad_proof = BlobTransactionCellSidecar::new(
            data.commitments().to_vec(),
            proofs,
            data.cells().to_vec(),
            data.mask(),
        )
        .unwrap();
        let sidecar = rebuilt.get_or_rebuild(B256::random(), &bad_proof).unwrap();
        assert_eq!(sidecar.as_eip7594(), Some(full));
    }

    #[reth_concurrency::test]
    fn data_cells_are_copied_from_the_blobs() {
        // Distinct bytes in every field element, whose first byte keeps it below the modulus.
        let mut blob = Blob::default();
        for (index, byte) in blob.iter_mut().enumerate() {
            if index % 32 != 0 {
                *byte = index as u8 ^ (index >> 8) as u8;
            }
        }
        let full =
            BlobTransactionSidecarEip7594::try_from_blobs(vec![blob, Blob::default()]).unwrap();
        let all = full.compute_cells().unwrap();
        let computed = ComputedCells::default();

        for mask in [BlobCellMask::DATA_COLUMNS, BlobCellMask::from_bits(0b1011 << 60)] {
            let expected = mask.matching_cells_from_computed_cells(&all);
            assert_eq!(computed.matching_cells(B256::ZERO, &full, mask).unwrap(), expected);
        }
        // No parity cell was asked for, so nothing was computed.
        assert!(computed.cache.lock().cells.is_empty());
    }

    #[reth_concurrency::test]
    fn computed_cells_are_cached_within_their_size() {
        let (full, all) = fixture();
        // A parity column, so the cells are computed.
        let mask = BlobCellMask::from_bits(0b101 << 63);
        let expected = all.matching_cells(mask);
        // No blobs to compute cells from, so only cached cells can be returned for it.
        let empty = BlobTransactionSidecarEip7594::default();
        let (first, second) = (B256::random(), B256::random());

        let computed = ComputedCells { max_size: size_of_val(all.cells()), ..Default::default() };
        assert_eq!(computed.matching_cells(first, full, mask).unwrap(), expected);
        assert_eq!(computed.matching_cells(first, &empty, mask).unwrap(), expected);

        // Caching a second one goes over the size, so the first is evicted.
        assert_eq!(computed.matching_cells(second, full, mask).unwrap(), expected);
        assert_eq!(computed.matching_cells(first, &empty, mask).unwrap(), Some(Vec::new()));
        // Caching the second again counts its size once, so it is not evicted.
        computed.insert(second, all.cells().to_vec().into());
        assert_eq!(computed.matching_cells(second, &empty, mask).unwrap(), expected);
        // Empty cells are not cached.
        let third = B256::random();
        assert_eq!(computed.matching_cells(third, &empty, mask).unwrap(), Some(Vec::new()));
        assert!(!computed.cache.lock().cells.contains(&third));
        computed.remove(&first);
        computed.remove(&second);
        let cache = computed.cache.lock();
        assert!(cache.cells.is_empty());
        assert_eq!(cache.size, 0);
    }

    #[reth_concurrency::test]
    fn computed_cells_skip_blobs_without_every_proof() {
        let (full, all) = fixture();
        let computed = ComputedCells::default();
        let tx = B256::random();
        computed.insert(tx, all.cells().to_vec().into());
        // The second blob lacks its last proof, so only the first is served.
        let mut short = full.clone();
        short.cell_proofs.pop();
        let hashes = short.versioned_hashes().collect::<Vec<_>>();
        let parity = BlobCellMask::from_bits(1 << 100);
        let found = computed.match_versioned_hashes(tx, &short, &hashes, parity).unwrap();
        assert_eq!(found.iter().map(|(idx, _)| *idx).collect::<Vec<_>>(), vec![0]);
    }

    #[reth_concurrency::test]
    fn computed_cells_unmatched_sidecars_keep_eviction_order() {
        let (full, all) = fixture();
        let computed =
            ComputedCells { max_size: 2 * size_of_val(all.cells()), ..Default::default() };
        let (oldest, newer, newest) = (B256::random(), B256::random(), B256::random());
        computed.insert(oldest, all.cells().to_vec().into());
        computed.insert(newer, all.cells().to_vec().into());
        // A request matching none of its blobs leaves the oldest entry first to be evicted.
        let parity = BlobCellMask::from_bits(1 << 100);
        assert!(computed
            .match_versioned_hashes(oldest, full, &[B256::ZERO], parity)
            .unwrap()
            .is_empty());
        computed.insert(newest, all.cells().to_vec().into());
        let cache = computed.cache.lock();
        assert!(!cache.cells.contains(&oldest));
        assert!(cache.cells.contains(&newer));
    }

    #[reth_concurrency::test]
    fn computed_cells_resume_at_budget_refill() {
        let (full, all) = fixture();
        let parity = BlobCellMask::from_bits(1 << 64);
        let empty = BlobTransactionSidecarEip7594::default();
        let (cached, uncached) = (B256::random(), B256::random());
        let computed = ComputedCells::default();
        let start = Instant::now();
        let expected = all.matching_cells(parity);
        assert_eq!(
            computed.matching_cells_with_clock(cached, full, parity, || start).unwrap(),
            expected
        );

        let remaining = MAX_COMPUTED_CELL_BLOBS as usize - full.blobs.len();
        assert!(computed.cache.lock().spend(start, remaining));
        let refill = start + COMPUTED_CELL_BLOB_REFILL;
        let before_refill = refill - Duration::from_nanos(1);
        assert_eq!(
            computed.matching_cells_with_clock(uncached, full, parity, || before_refill).unwrap(),
            None
        );
        // Cached cells and data cells cost nothing to serve.
        assert_eq!(
            computed.matching_cells_with_clock(cached, &empty, parity, || before_refill).unwrap(),
            expected
        );
        assert_eq!(
            computed
                .matching_cells_with_clock(uncached, full, BlobCellMask::DATA_COLUMNS, || {
                    before_refill
                })
                .unwrap(),
            all.matching_cells(BlobCellMask::DATA_COLUMNS)
        );
        assert_eq!(
            computed.matching_cells_with_clock(uncached, full, parity, || refill).unwrap(),
            expected
        );
    }

    #[reth_concurrency::test]
    fn compute_budget_refills_one_blob_per_interval_up_to_the_cap() {
        let start = Instant::now();
        let max = MAX_COMPUTED_CELL_BLOBS as usize;
        let budget = &mut ComputedCells::default().cache.into_inner();
        budget.full_at = start;
        assert!(budget.spend(start, max - 1));
        // One blob left still computes a whole transaction.
        assert!(budget.spend(start, 4));
        assert!(!budget.spend(start, 1));
        // The 3 blobs computed past the budget are paid back first.
        assert!(!budget.spend(start + COMPUTED_CELL_BLOB_REFILL * 3, 1));
        assert!(budget.spend(start + COMPUTED_CELL_BLOB_REFILL * 4, 1));

        // A full budget doesn't save up idle time.
        let later = start + COMPUTED_CELL_BLOB_REFILL * 1000;
        budget.full_at = start;
        assert!(budget.spend(later, max));
        assert!(!budget.spend(later, 1));
    }

    #[reth_concurrency::test]
    fn stores_rebuild_blobs_from_half_of_the_cells() {
        let (full, all) = fixture();
        let hash = all.versioned_hashes().next().unwrap();
        let expected = BlobAndProofV2 {
            blob: Box::new(full.blobs[0]),
            proofs: full.cell_proofs[..CELLS_PER_EXT_BLOB].to_vec(),
        };
        let full = Arc::new(BlobTransactionSidecarVariant::Eip7594(full.clone()));
        let (cells, proofs) = (all.cells(), all.proofs());
        // Every other column.
        let half = subset(BlobCellMask::from_bits(u128::MAX / 3));

        for TestStore { store, cells_size, full_size, _dir } in stores(&half) {
            let tx = B256::random();
            store.insert_cells(tx, half.clone()).unwrap();
            assert!(store.contains(tx).unwrap());
            assert_eq!((store.blobs_len(), store.data_size_hint()), (1, Some(cells_size)));

            let rebuilt = store.get(tx).unwrap().unwrap();
            assert_eq!(rebuilt, full);
            // Rebuilt once, then served from the cache.
            assert!(Arc::ptr_eq(&rebuilt, &store.get(tx).unwrap().unwrap()));
            assert_eq!(store.get_all(vec![tx, B256::ZERO]).unwrap(), vec![(tx, full.clone())]);
            assert_eq!(store.get_exact(vec![tx]).unwrap(), vec![full.clone()]);
            assert_eq!(
                store.get_by_versioned_hashes_v3(&[hash, B256::ZERO]).unwrap(),
                vec![Some(expected.clone()), None]
            );
            assert_eq!(store.has_versioned_hashes(&[hash, B256::ZERO]).unwrap(), vec![true, false]);

            // Cells are served from the kept ones without rebuilding.
            assert_eq!(
                store.get_cells(tx, BlobCellMask::from_bits(0b101)).unwrap(),
                Some(vec![cells[0], cells[2], cells[128], cells[130]])
            );
            assert_eq!(store.get_cells(tx, BlobCellMask::from_bits(0b110)).unwrap(), None);
            assert_eq!(
                store.get_by_versioned_hashes_v4(&[hash], BlobCellMask::from_bits(0b110)).unwrap(),
                vec![Some(BlobCellsAndProofsV1 {
                    blob_cells: vec![None, Some(cells[2])],
                    proofs: vec![None, Some(proofs[2])],
                })]
            );

            // A full sidecar replaces the cells, and later cells are ignored.
            store.insert(tx, (*full).clone().into()).unwrap();
            store.insert_cells(tx, half.clone()).unwrap();
            assert_eq!(store.get(tx).unwrap(), Some(full.clone()));
            assert_eq!(store.get_without_blobs(tx).unwrap(), Some(half.without_blobs()));
            assert_eq!((store.blobs_len(), store.data_size_hint()), (1, Some(full_size)));
            let other = B256::random();
            store.insert_cells(other, half.clone()).unwrap();
            store.insert_all(vec![(other, (*full).clone().into())]).unwrap();
            assert_eq!((store.blobs_len(), store.data_size_hint()), (2, Some(2 * full_size)));
        }
    }

    #[reth_concurrency::test]
    fn stores_serve_cells_they_cannot_rebuild() {
        let (_, all) = fixture();
        let hash = all.versioned_hashes().next().unwrap();
        let (cells, proofs) = (all.cells(), all.proofs());
        let kept = BlobCellMask::from_bits(0b1011);
        let partial = subset(kept);

        for TestStore { store, cells_size, _dir, .. } in stores(&partial) {
            let tx = B256::random();
            store.insert_cells(tx, partial.clone()).unwrap();
            assert_eq!((store.blobs_len(), store.data_size_hint()), (1, Some(cells_size)));
            assert_eq!(store.get(tx).unwrap(), None);
            assert!(matches!(
                store.get_exact(vec![tx]),
                Err(BlobStoreError::MissingSidecar(missing)) if missing == tx
            ));
            assert_eq!(store.get_by_versioned_hashes_v3(&[hash]).unwrap(), vec![None]);
            assert_eq!(store.has_versioned_hashes(&[hash]).unwrap(), vec![false]);
            // Its body can still be served without blobs.
            assert_eq!(store.get_without_blobs(tx).unwrap(), Some(partial.without_blobs()));
            assert_eq!(
                store.get_cells(tx, kept).unwrap(),
                Some(vec![cells[0], cells[1], cells[3], cells[128], cells[129], cells[131]])
            );
            assert_eq!(
                store.get_by_versioned_hashes_v4(&[hash], BlobCellMask::from_bits(0b110)).unwrap(),
                vec![Some(BlobCellsAndProofsV1 {
                    blob_cells: vec![Some(cells[1]), None],
                    proofs: vec![Some(proofs[1]), None],
                })]
            );

            store.delete(tx).unwrap();
            store.cleanup();
            assert!(!store.contains(tx).unwrap());
            assert_eq!((store.blobs_len(), store.data_size_hint()), (0, Some(0)));
            assert_eq!(store.get_cells(tx, kept).unwrap(), None);
        }
    }

    #[reth_concurrency::test]
    fn stores_rebuild_blobs_from_a_later_cell_sidecar() {
        let (full, all) = fixture();
        let hash = all.versioned_hashes().next().unwrap();
        let expected = BlobAndProofV2 {
            blob: Box::new(full.blobs[0]),
            proofs: full.cell_proofs[..CELLS_PER_EXT_BLOB].to_vec(),
        };
        let one_column = subset(BlobCellMask::from_bits(1));

        for TestStore { store, _dir, .. } in stores(&one_column) {
            store.insert_cells(B256::random(), one_column.clone()).unwrap();
            store
                .insert_cells(B256::random(), subset(BlobCellMask::from_bits(u128::MAX / 3)))
                .unwrap();

            assert_eq!(store.has_versioned_hashes(&[hash]).unwrap(), vec![true]);
            assert_eq!(
                store.get_by_versioned_hashes_v3(&[hash]).unwrap(),
                vec![Some(expected.clone())]
            );
        }
    }

    #[reth_concurrency::test]
    fn stores_merge_cells_of_one_blob_from_different_sidecars() {
        let (_, all) = fixture();
        let hash = all.versioned_hashes().next().unwrap();
        let (cells, proofs) = (all.cells(), all.proofs());
        let first = subset(BlobCellMask::from_bits(0b01));

        for TestStore { store, _dir, .. } in stores(&first) {
            store.insert_cells(B256::random(), first.clone()).unwrap();
            store.insert_cells(B256::random(), subset(BlobCellMask::from_bits(0b10))).unwrap();

            assert_eq!(
                store.get_by_versioned_hashes_v4(&[hash], BlobCellMask::from_bits(0b11)).unwrap(),
                vec![Some(BlobCellsAndProofsV1 {
                    blob_cells: vec![Some(cells[0]), Some(cells[1])],
                    proofs: vec![Some(proofs[0]), Some(proofs[1])],
                })]
            );
        }
    }
}
