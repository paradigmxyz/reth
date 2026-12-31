//! A simple diskstore for blobs

use crate::{
    blobstore::{
        cells::{merge_cells, missing_hashes},
        without_blobs, BlobStore, BlobStoreCleanupStat, BlobStoreError, BlobStoreSize,
        BlobTransactionCellSidecar, ComputedCells, PooledBlobSidecar, RebuiltSidecars,
    },
    traits::EthPoolTransaction,
};
use alloy_eips::{
    eip4844::{
        env_settings::EnvKzgSettings, BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1, Bytes48,
    },
    eip7594::{BlobCellMask, BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, Cell},
    eip7840::BlobParams,
    merge::EPOCH_SLOTS,
};
use alloy_primitives::{
    map::{B256Map, B256Set, FbBuildHasher},
    TxHash, B256,
};
use alloy_rlp::{Decodable, Encodable, Header};
use reth_concurrency::sync::parking_lot::{Mutex, RwLock};
use reth_lru::LruMap;
use reth_primitives_traits::Recovered;
use smallvec::SmallVec;
use std::{
    fmt, fs,
    io::{self, Read, Seek, SeekFrom},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::{debug, trace};

#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// How many [`BlobTransactionSidecarVariant`] to cache in memory.
pub const DEFAULT_MAX_CACHED_BLOBS: u32 = 100;

/// A cache size heuristic based on the highest blob params
///
/// This uses the max blobs per tx and max blobs per block over 16 epochs: `21 * 6 * 512 = 64512`
/// This should be ~4MB
const VERSIONED_HASH_TO_TX_HASH_CACHE_SIZE: u64 =
    BlobParams::bpo2().max_blobs_per_tx * BlobParams::bpo2().max_blob_count * EPOCH_SLOTS * 16;

// Prefixes cell sidecar files. Full sidecar files start with a wrapper version or a list header,
// never a string header.
const CELL_SIDECAR_TAG: u8 = alloy_rlp::EMPTY_STRING_CODE;

/// A blob store that stores blob data on disk.
///
/// The type uses deferred deletion, meaning that blobs are not immediately deleted from disk, but
/// it's expected that the maintenance task will call [`BlobStore::cleanup`] to remove the deleted
/// blobs from disk.
#[derive(Clone, Debug)]
pub struct DiskFileBlobStore {
    inner: Arc<DiskFileBlobStoreInner>,
}

impl DiskFileBlobStore {
    /// Opens and initializes a new disk file blob store according to the given options.
    pub fn open(
        blob_dir: impl Into<PathBuf>,
        opts: DiskFileBlobStoreConfig,
    ) -> Result<Self, DiskFileBlobStoreError> {
        let blob_dir = blob_dir.into();
        let DiskFileBlobStoreConfig { max_cached_entries, .. } = opts;
        let inner = DiskFileBlobStoreInner::new(blob_dir, max_cached_entries);

        // initialize the blob store
        inner.delete_all()?;
        inner.create_blob_dir()?;

        Ok(Self { inner: Arc::new(inner) })
    }

    #[cfg(test)]
    pub(crate) fn is_cached(&self, tx: &B256) -> bool {
        self.inner.blob_cache.lock().get(tx).is_some()
    }

    #[cfg(test)]
    pub(crate) fn clear_cache(&self) {
        self.inner.blob_cache.lock().clear()
    }

    /// Look up EIP-7594 blobs by their versioned hashes.
    ///
    /// This returns a result vector with the **same length and order** as the input
    /// `versioned_hashes`. Each element is `Some(BlobAndProofV2)` if the blob is available, or
    /// `None` if it is missing or an older sidecar version.
    ///
    /// The lookup first scans the in-memory cache and, if not all blobs are found, falls back to
    /// reading candidate sidecars from disk using the `versioned_hash -> tx_hash` index.
    fn get_by_versioned_hashes_eip7594(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError> {
        // we must return the blobs in order but we don't necessarily find them in the requested
        // order
        let mut result = vec![None; versioned_hashes.len()];
        let mut missing_count = result.len();
        // first scan all cached full sidecars
        for (_, blob_sidecar) in self.inner.cached_sidecars() {
            if let Some(blob_sidecar) = blob_sidecar.as_eip7594() {
                for (hash_idx, match_result) in
                    blob_sidecar.match_versioned_hashes(versioned_hashes)
                {
                    let slot = &mut result[hash_idx];
                    if slot.is_none() {
                        missing_count -= 1;
                    }
                    *slot = Some(match_result);
                }
            }

            // return early if all blobs are found.
            if missing_count == 0 {
                // since versioned_hashes may have duplicates, we double check here
                if result.iter().all(|blob| blob.is_some()) {
                    return Ok(result);
                }
            }
        }

        // not all versioned hashes were found, try to look up a matching tx
        let mut missing_tx_hashes = Vec::new();
        let mut seen_missing_tx_hashes = B256Set::default();

        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, _) in
                result.iter().enumerate().filter(|(_, blob_and_proof)| blob_and_proof.is_none())
            {
                // this is safe because the result vec has the same len
                let versioned_hash = versioned_hashes[idx];
                if let Some(tx_hash) =
                    versioned_to_txhashes.get(&versioned_hash).and_then(|txs| txs.last()).copied() &&
                    seen_missing_tx_hashes.insert(tx_hash)
                {
                    missing_tx_hashes.push(tx_hash);
                }
            }
        }

        // if we have missing blobs, try to read them from disk and try again
        if !missing_tx_hashes.is_empty() {
            let blobs_from_disk = self.inner.read_many_decoded(missing_tx_hashes);
            for (_, stored) in blobs_from_disk {
                if let StoredSidecar::Full(blob_sidecar) = stored &&
                    let Some(blob_sidecar) = blob_sidecar.as_eip7594()
                {
                    for (hash_idx, match_result) in
                        blob_sidecar.match_versioned_hashes(versioned_hashes)
                    {
                        if result[hash_idx].is_none() {
                            result[hash_idx] = Some(match_result);
                        }
                    }
                }
            }
        }

        // Cleanup can unlink a selected sidecar before removing it from the index.
        // Only try other indexed copies for blobs the first disk read did not find.
        let fallback_txs = self.inner.indexed_fallback_txs(
            versioned_hashes,
            result.iter().enumerate().filter_map(|(idx, blob)| blob.is_none().then_some(idx)),
            &seen_missing_tx_hashes,
        );
        let mut read_fallback_txs = B256Set::default();
        for (idx, tx) in fallback_txs {
            if result[idx].is_some() || !read_fallback_txs.insert(tx) {
                continue
            }
            if let Some((_, StoredSidecar::Full(sidecar))) =
                self.inner.read_many_decoded(vec![tx]).pop() &&
                let Some(sidecar) = sidecar.as_eip7594()
            {
                for (idx, blob) in sidecar.match_versioned_hashes(versioned_hashes) {
                    result[idx].get_or_insert(blob);
                }
            }
            if result.iter().all(Option::is_some) {
                break
            }
        }

        let mut missing = missing_hashes(versioned_hashes, &result);
        for tx in self.inner.cell_txs_matching(&missing, true) {
            if missing.is_empty() {
                break
            }
            // Sidecars sharing a blob are read and rebuilt only while it is missing. One promoted
            // to its full sidecar since the listing has left the index and is read as stored.
            if self.inner.cell_sidecars.read().get(&tx).is_none_or(|cells| {
                cells.versioned_hashes.iter().any(|hash| missing.contains(hash))
            }) && let Some((_, stored)) = self.inner.read_many_decoded(vec![tx]).pop() &&
                let Some(blob_sidecar) = self.inner.full_sidecar(tx, stored) &&
                let Some(blob_sidecar) = blob_sidecar.as_eip7594()
            {
                for (hash_idx, match_result) in
                    blob_sidecar.match_versioned_hashes(versioned_hashes)
                {
                    missing.remove(&versioned_hashes[hash_idx]);
                    result[hash_idx].get_or_insert(match_result);
                }
            }
        }

        Ok(result)
    }

    /// Look up EIP-7594 blob cells by their versioned hashes.
    fn get_by_versioned_hashes_cells_eip7594(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        let mut result = vec![None; versioned_hashes.len()];
        let mut missing_count = result.len();

        for (tx, blob_sidecar) in self.inner.cached_sidecars() {
            if let Some(blob_sidecar) = blob_sidecar.as_eip7594() {
                for (hash_idx, match_result) in self.inner.computed.match_versioned_hashes(
                    tx,
                    blob_sidecar,
                    versioned_hashes,
                    cell_mask,
                )? {
                    let slot = &mut result[hash_idx];
                    if slot.is_none() {
                        missing_count -= 1;
                    }
                    *slot = Some(match_result);
                }
            }

            if missing_count == 0 && result.iter().all(Option::is_some) {
                return Ok(result)
            }
        }

        let mut missing_tx_hashes = Vec::new();
        let mut seen_missing_tx_hashes = B256Set::default();
        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, _) in
                result.iter().enumerate().filter(|(_, cells_and_proofs)| cells_and_proofs.is_none())
            {
                let versioned_hash = versioned_hashes[idx];
                if let Some(tx_hash) =
                    versioned_to_txhashes.get(&versioned_hash).and_then(|txs| txs.last()).copied() &&
                    seen_missing_tx_hashes.insert(tx_hash)
                {
                    missing_tx_hashes.push(tx_hash);
                }
            }
        }

        if !missing_tx_hashes.is_empty() {
            let blobs_from_disk = self.inner.read_many_decoded(missing_tx_hashes);
            for (tx, stored) in blobs_from_disk {
                if let StoredSidecar::Full(blob_sidecar) = stored &&
                    let Some(blob_sidecar) = blob_sidecar.as_eip7594()
                {
                    for (hash_idx, match_result) in self.inner.computed.match_versioned_hashes(
                        tx,
                        blob_sidecar,
                        versioned_hashes,
                        cell_mask,
                    )? {
                        if result[hash_idx].is_none() {
                            result[hash_idx] = Some(match_result);
                        }
                    }
                }
            }
        }

        let fallback_txs = self.inner.indexed_fallback_txs(
            versioned_hashes,
            result.iter().enumerate().filter_map(|(idx, cells)| cells.is_none().then_some(idx)),
            &seen_missing_tx_hashes,
        );
        let mut read_fallback_txs = B256Set::default();
        for (idx, tx) in fallback_txs {
            if result[idx].is_some() || !read_fallback_txs.insert(tx) {
                continue
            }
            if let Some((tx, StoredSidecar::Full(sidecar))) =
                self.inner.read_many_decoded(vec![tx]).pop() &&
                let Some(sidecar) = sidecar.as_eip7594()
            {
                for (idx, cells) in self.inner.computed.match_versioned_hashes(
                    tx,
                    sidecar,
                    versioned_hashes,
                    cell_mask,
                )? {
                    result[idx].get_or_insert(cells);
                }
            }
            if result.iter().all(Option::is_some) {
                break
            }
        }

        let missing = missing_hashes(versioned_hashes, &result);
        let cell_txs = self.inner.cell_txs_matching(&missing, false);
        for (_, stored) in self.inner.read_many_decoded(cell_txs) {
            if let StoredSidecar::Cells(cells) = stored {
                for (hash_idx, match_result) in
                    cells.match_versioned_hashes_cells(versioned_hashes, cell_mask)
                {
                    merge_cells(&mut result[hash_idx], match_result);
                }
            }
        }

        Ok(result)
    }
}

impl BlobStore for DiskFileBlobStore {
    fn insert(&self, tx: B256, data: PooledBlobSidecar) -> Result<(), BlobStoreError> {
        self.inner.insert_one(tx, self.inner.computed.insert_pooled(tx, data))
    }

    fn insert_all(&self, txs: Vec<(B256, PooledBlobSidecar)>) -> Result<(), BlobStoreError> {
        if txs.is_empty() {
            return Ok(())
        }
        let txs = txs
            .into_iter()
            .map(|(tx, data)| (tx, self.inner.computed.insert_pooled(tx, data)))
            .collect();
        self.inner.insert_many(txs)
    }

    fn insert_cells(
        &self,
        tx: B256,
        data: BlobTransactionCellSidecar,
    ) -> Result<(), BlobStoreError> {
        self.inner.insert_cells(tx, data)
    }

    fn delete(&self, tx: B256) -> Result<(), BlobStoreError> {
        if self.inner.contains(tx)? {
            self.inner.txs_to_delete.write().insert(tx);
        }
        Ok(())
    }

    fn delete_all(&self, txs: Vec<B256>) -> Result<(), BlobStoreError> {
        if txs.is_empty() {
            return Ok(())
        }
        let txs = self.inner.retain_existing(txs)?;
        self.inner.txs_to_delete.write().extend(txs);
        Ok(())
    }

    fn cleanup(&self) -> BlobStoreCleanupStat {
        let txs_to_delete = self.inner.txs_to_delete.read().iter().copied().collect::<Vec<_>>();
        let mut stat = BlobStoreCleanupStat::default();
        let mut subsize = 0;
        let mut removed = 0;
        let mut deleted = B256Set::default();
        debug!(target:"txpool::blob", num_blobs=%txs_to_delete.len(), "Removing blobs from disk");
        for tx in txs_to_delete {
            // An insert can cancel deletion after the snapshot. Check and unlink under the same
            // lock used to replace the file.
            let _lock = self.inner.file_lock.write();
            if !self.inner.txs_to_delete.write().remove(&tx) {
                continue
            }
            let path = self.inner.blob_disk_file(tx);
            let filesize = fs::metadata(&path).map_or(0, |meta| meta.len());
            match fs::remove_file(&path) {
                Ok(_) => {
                    stat.delete_succeed += 1;
                    subsize += filesize;
                    removed += 1;
                    deleted.insert(tx);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Already deleted, and uncounted, by an earlier or concurrent cleanup
                    stat.delete_succeed += 1;
                    deleted.insert(tx);
                }
                Err(e) => {
                    stat.delete_failed += 1;
                    let err = DiskFileBlobStoreError::DeleteFile(tx, path, e);
                    debug!(target:"txpool::blob", %err);
                }
            };
            self.inner.cell_sidecars.write().remove(&tx);
            self.inner.rebuilt.remove(&tx);
            self.inner.computed.remove(&tx);
        }
        if !deleted.is_empty() {
            self.inner.unindex_deleted(deleted);
        }
        self.inner.size_tracker.sub_size(subsize as usize);
        self.inner.size_tracker.sub_len(removed);
        stat
    }

    fn get(&self, tx: B256) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        self.inner.get_one(tx)
    }

    fn get_cell_sidecar(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionCellSidecar>, BlobStoreError> {
        if !self.inner.cell_sidecars.read().contains_key(&tx) {
            return Ok(None)
        }
        Ok(match self.inner.read_one(tx)? {
            Some(StoredSidecar::Cells(cells)) => Some(cells),
            _ => None,
        })
    }

    fn get_without_blobs(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionSidecarEip7594>, BlobStoreError> {
        // The blob cache can outlive a deleted sidecar, so cells stored since are read from disk.
        // Checked before the file lock, which other sidecars don't wait on.
        if self.inner.cell_sidecars.read().contains_key(&tx) {
            // `None` if the cells were replaced since the check: the whole file is read below.
            if let Some(sidecar) = self.inner.read_cells_without_blobs(tx)? {
                return Ok(Some(sidecar))
            }
        } else {
            // Cloned out, so the proofs aren't copied under the lock.
            let cached = self.inner.blob_cache.lock().get(&tx).cloned();
            if let Some(sidecar) = cached {
                return Ok(sidecar.as_eip7594().map(without_blobs))
            }
        }
        Ok(self.inner.read_one(tx)?.and_then(|stored| match stored {
            StoredSidecar::Cells(cells) => Some(cells.without_blobs()),
            // Caches full sidecars like `get`, so repeated requests don't hit the disk.
            full => self
                .inner
                .full_sidecar(tx, full)
                .and_then(|sidecar| sidecar.as_eip7594().map(without_blobs)),
        }))
    }

    fn contains(&self, tx: B256) -> Result<bool, BlobStoreError> {
        self.inner.contains(tx)
    }

    fn get_all(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        if txs.is_empty() {
            return Ok(Vec::new())
        }
        self.inner.get_all(txs)
    }

    fn get_exact(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        if txs.is_empty() {
            return Ok(Vec::new())
        }
        self.inner.get_exact(txs)
    }

    fn get_by_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError> {
        // the response must always be the same len as the request, misses must be None
        let mut result = vec![None; versioned_hashes.len()];

        // first scan all cached full sidecars
        for (_, blob_sidecar) in self.inner.cached_sidecars() {
            if let Some(blob_sidecar) = blob_sidecar.as_eip4844() {
                for (hash_idx, match_result) in
                    blob_sidecar.match_versioned_hashes(versioned_hashes)
                {
                    result[hash_idx] = Some(match_result);
                }
            }

            // return early if all blobs are found.
            if result.iter().all(|blob| blob.is_some()) {
                return Ok(result);
            }
        }

        // not all versioned hashes were be found, try to look up a matching tx

        let mut missing_tx_hashes = Vec::new();
        let mut seen_missing_tx_hashes = B256Set::default();

        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, _) in
                result.iter().enumerate().filter(|(_, blob_and_proof)| blob_and_proof.is_none())
            {
                // this is safe because the result vec has the same len
                let versioned_hash = versioned_hashes[idx];
                if let Some(tx_hash) =
                    versioned_to_txhashes.get(&versioned_hash).and_then(|txs| txs.last()).copied() &&
                    seen_missing_tx_hashes.insert(tx_hash)
                {
                    missing_tx_hashes.push(tx_hash);
                }
            }
        }

        // if we have missing blobs, try to read them from disk and try again
        if !missing_tx_hashes.is_empty() {
            let blobs_from_disk = self.inner.read_many_decoded(missing_tx_hashes);
            for (_, stored) in blobs_from_disk {
                if let StoredSidecar::Full(blob_sidecar) = stored &&
                    let Some(blob_sidecar) = blob_sidecar.as_eip4844()
                {
                    for (hash_idx, match_result) in
                        blob_sidecar.match_versioned_hashes(versioned_hashes)
                    {
                        if result[hash_idx].is_none() {
                            result[hash_idx] = Some(match_result);
                        }
                    }
                }
            }
        }

        let fallback_txs = self.inner.indexed_fallback_txs(
            versioned_hashes,
            result.iter().enumerate().filter_map(|(idx, blob)| blob.is_none().then_some(idx)),
            &seen_missing_tx_hashes,
        );
        let mut read_fallback_txs = B256Set::default();
        for (idx, tx) in fallback_txs {
            if result[idx].is_some() || !read_fallback_txs.insert(tx) {
                continue
            }
            if let Some((_, StoredSidecar::Full(sidecar))) =
                self.inner.read_many_decoded(vec![tx]).pop() &&
                let Some(sidecar) = sidecar.as_eip4844()
            {
                for (idx, blob) in sidecar.match_versioned_hashes(versioned_hashes) {
                    result[idx].get_or_insert(blob);
                }
            }
            if result.iter().all(Option::is_some) {
                break
            }
        }

        Ok(result)
    }

    fn get_by_versioned_hashes_v2(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError> {
        let result = self.get_by_versioned_hashes_eip7594(versioned_hashes)?;

        // only return the blobs if we found all requested versioned hashes
        if result.iter().all(|blob| blob.is_some()) {
            Ok(Some(result.into_iter().map(Option::unwrap).collect()))
        } else {
            Ok(None)
        }
    }

    fn get_by_versioned_hashes_v3(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError> {
        self.get_by_versioned_hashes_eip7594(versioned_hashes)
    }

    fn get_by_versioned_hashes_v4(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        self.get_by_versioned_hashes_cells_eip7594(versioned_hashes, cell_mask)
    }

    fn has_versioned_hashes(&self, versioned_hashes: &[B256]) -> Result<Vec<bool>, BlobStoreError> {
        let mut result = vec![false; versioned_hashes.len()];
        for (_, blob_sidecar) in self.inner.cached_sidecars() {
            for available_hash in blob_sidecar.versioned_hashes() {
                for (idx, requested_hash) in versioned_hashes.iter().enumerate() {
                    if !result[idx] && *requested_hash == available_hash {
                        result[idx] = true;
                    }
                }
            }

            if result.iter().all(|available| *available) {
                return Ok(result)
            }
        }

        let mut missing_tx_hashes = Vec::new();
        {
            let mut versioned_to_txhashes = self.inner.versioned_hashes_to_txhash.lock();
            for (idx, requested_hash) in versioned_hashes.iter().enumerate() {
                if !result[idx] &&
                    let Some(tx_hash) = versioned_to_txhashes
                        .get(requested_hash)
                        .and_then(|txs| txs.last())
                        .copied()
                {
                    missing_tx_hashes.push((idx, tx_hash));
                }
            }
        }

        // Held for both checks, so a promotion from cells to full in between is not missed.
        let cell_sidecars = self.inner.cell_sidecars.read();
        for &(idx, tx_hash) in &missing_tx_hashes {
            // The index can point to a transaction now stored as cells, which only count below.
            if !cell_sidecars.contains_key(&tx_hash) && self.inner.contains(tx_hash)? {
                result[idx] = true;
            }
        }

        if !missing_tx_hashes.is_empty() && result.iter().any(|available| !available) {
            // The newest indexed file may have been unlinked while cleanup is still running.
            let fallback_txs = {
                let mut index = self.inner.versioned_hashes_to_txhash.lock();
                let mut fallback_txs = Vec::new();
                for &(idx, selected) in &missing_tx_hashes {
                    if !result[idx] &&
                        let Some(txs) = index.get(&versioned_hashes[idx])
                    {
                        for &tx in txs.iter().rev() {
                            if tx != selected {
                                fallback_txs.push((idx, tx));
                            }
                        }
                    }
                }
                fallback_txs
            };
            for (idx, tx) in fallback_txs {
                if !result[idx] && !cell_sidecars.contains_key(&tx) && self.inner.contains(tx)? {
                    result[idx] = true;
                }
            }
        }

        // Only blobs that can be rebuilt from their cells count as available.
        for (available, requested_hash) in result.iter_mut().zip(versioned_hashes) {
            *available |= cell_sidecars.values().any(|cells| {
                cells.mask.is_recoverable() && cells.versioned_hashes.contains(requested_hash)
            });
        }

        Ok(result)
    }

    fn get_cells(
        &self,
        tx: B256,
        cell_mask: BlobCellMask,
    ) -> Result<Option<Vec<Cell>>, BlobStoreError> {
        let kept = self.inner.cell_sidecars.read().get(&tx).map(|cells| cells.mask);
        if let Some(kept) = kept {
            // Skips reading a sample that doesn't keep every requested cell.
            if !cell_mask.is_subset_of(kept) {
                return Ok(None)
            }
            return Ok(match self.inner.read_one(tx)? {
                Some(StoredSidecar::Cells(cells)) => cells.matching_cells(cell_mask),
                _ => None,
            })
        }

        // Skips reading a sidecar whose cells the budget can't compute.
        if !self.inner.computed.can_compute(&tx, cell_mask) {
            return Ok(None)
        }

        let Some(sidecar) = self.get(tx)? else {
            return Ok(None);
        };

        let Some(sidecar) = sidecar.as_eip7594() else {
            return Ok(None);
        };

        self.inner.computed.matching_cells(tx, sidecar, cell_mask)
    }

    fn data_size_hint(&self) -> Option<usize> {
        Some(self.inner.size_tracker.data_size())
    }

    fn blobs_len(&self) -> usize {
        self.inner.size_tracker.blobs_len()
    }

    fn set_kzg_settings(&self, settings: EnvKzgSettings) {
        self.inner.rebuilt.set_kzg_settings(settings)
    }

    fn kzg_settings(&self) -> EnvKzgSettings {
        self.inner.rebuilt.kzg_settings()
    }
}

struct DiskFileBlobStoreInner {
    blob_dir: PathBuf,
    blob_cache: Mutex<LruMap<TxHash, Arc<BlobTransactionSidecarVariant>, FbBuildHasher<32>>>,
    size_tracker: BlobStoreSize,
    // Acquire before `txs_to_delete` when changing a file and its deletion status together.
    file_lock: RwLock<()>,
    txs_to_delete: RwLock<B256Set>,
    /// Tracks known versioned hashes and the transactions they exist in.
    ///
    /// Entries are added once the sidecar file is written and dropped by `cleanup`, both under
    /// `file_lock`. Lookups normally read the newest, then try another indexed copy on a miss.
    versioned_hashes_to_txhash: Mutex<LruMap<B256, SmallVec<[TxHash; 1]>, FbBuildHasher<32>>>,
    // Transactions stored as cell sidecars. They are not in `versioned_hashes_to_txhash`, which
    // only points to full sidecars.
    cell_sidecars: RwLock<B256Map<CellSidecarFile>>,
    // Sidecars rebuilt from cell sidecars.
    rebuilt: RebuiltSidecars,
    // Cells computed from full sidecars.
    computed: ComputedCells,
    // Files read by `read_many_raw`, so tests can check which reads a lookup skips.
    #[cfg(test)]
    files_read: AtomicUsize,
}

impl DiskFileBlobStoreInner {
    /// Creates a new empty disk file blob store with the given maximum length of the blob cache.
    fn new(blob_dir: PathBuf, max_length: u32) -> Self {
        Self {
            blob_dir,
            blob_cache: Mutex::new(LruMap::with_hasher(max_length, Default::default())),
            size_tracker: Default::default(),
            file_lock: Default::default(),
            txs_to_delete: Default::default(),
            versioned_hashes_to_txhash: Mutex::new(LruMap::with_hasher(
                VERSIONED_HASH_TO_TX_HASH_CACHE_SIZE as u32,
                Default::default(),
            )),
            cell_sidecars: Default::default(),
            rebuilt: Default::default(),
            computed: Default::default(),
            #[cfg(test)]
            files_read: Default::default(),
        }
    }

    /// Creates the directory where blobs will be stored on disk.
    fn create_blob_dir(&self) -> Result<(), DiskFileBlobStoreError> {
        debug!(target:"txpool::blob", blob_dir = ?self.blob_dir, "Creating blob store");
        fs::create_dir_all(&self.blob_dir)
            .map_err(|e| DiskFileBlobStoreError::Open(self.blob_dir.clone(), e))
    }

    /// Deletes the entire blob store.
    fn delete_all(&self) -> Result<(), DiskFileBlobStoreError> {
        match fs::remove_dir_all(&self.blob_dir) {
            Ok(_) => {
                debug!(target:"txpool::blob", blob_dir = ?self.blob_dir, "Removed blob store directory");
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(DiskFileBlobStoreError::Open(self.blob_dir.clone(), err)),
        }
        Ok(())
    }

    /// Ensures blob is in the blob cache and written to the disk.
    fn insert_one(
        &self,
        tx: B256,
        data: BlobTransactionSidecarVariant,
    ) -> Result<(), BlobStoreError> {
        let mut buf = Vec::with_capacity(data.rlp_encoded_fields_length());
        data.rlp_encode_fields(&mut buf);

        let data = Arc::new(data);
        self.blob_cache.lock().insert(tx, Arc::clone(&data));

        let size = self.write_one_encoded(tx, &buf, &data)?;

        self.size_tracker.add_size(size);
        self.size_tracker.inc_len(1);
        Ok(())
    }

    /// Ensures blobs are in the blob cache and written to the disk.
    fn insert_many(
        &self,
        txs: Vec<(B256, BlobTransactionSidecarVariant)>,
    ) -> Result<(), BlobStoreError> {
        let raw = txs
            .into_iter()
            .map(|(tx, data)| {
                let mut buf = Vec::with_capacity(data.rlp_encoded_fields_length());
                data.rlp_encode_fields(&mut buf);
                (tx, self.blob_disk_file(tx), buf, Arc::new(data))
            })
            .collect::<Vec<_>>();

        {
            // cache blobs
            let mut cache = self.blob_cache.lock();
            for (tx, _, _, data) in &raw {
                cache.insert(*tx, Arc::clone(data));
            }
        }

        let mut add = 0;
        let mut num = 0;
        {
            let _lock = self.file_lock.write();
            for (tx, path, data, sidecar) in raw {
                let replaced = match self.replace_cells(tx, &path, &data) {
                    Ok(replaced) => replaced,
                    Err(err) => {
                        debug!(target:"txpool::blob", %err, ?path, "Failed to replace cell file");
                        continue
                    }
                };
                if replaced {
                    add += data.len();
                    num += 1;
                } else if path.exists() {
                    debug!(target:"txpool::blob", ?path, "Blob already exists");
                } else if let Err(err) = fs::write(&path, &data) {
                    debug!(target:"txpool::blob", %err, ?path, "Failed to write blob file");
                    continue
                } else {
                    add += data.len();
                    num += 1;
                }
                // The sidecar belongs to a live transaction again once the insert succeeds.
                self.txs_to_delete.write().remove(&tx);
                self.index_versioned_hashes(tx, &sidecar);
            }
        }
        self.size_tracker.add_size(add);
        self.size_tracker.inc_len(num);

        Ok(())
    }

    // Lists `tx` under its versioned hashes once its file is written. Called with `file_lock`
    // held for writing, so `unindex_deleted` cannot drop it after a new insert.
    fn index_versioned_hashes(&self, tx: TxHash, sidecar: &BlobTransactionSidecarVariant) {
        let mut map = self.versioned_hashes_to_txhash.lock();
        for hash in sidecar.versioned_hashes() {
            if let Some(txs) = map.get_or_insert(hash, SmallVec::new) &&
                !txs.contains(&tx)
            {
                txs.push(tx);
            }
        }
    }

    // Drops the transactions `cleanup` deleted from the index, keeping those inserted again since,
    // and frees the lists they leave empty.
    fn unindex_deleted(&self, mut deleted: B256Set) {
        let _lock = self.file_lock.write();
        deleted.retain(|tx| !self.blob_disk_file(*tx).is_file());
        self.versioned_hashes_to_txhash.lock().retain(|_, txs| {
            txs.retain(|tx| !deleted.contains(tx));
            txs.shrink_to_fit();
            !txs.is_empty()
        });
    }

    // On a miss, try other indexed copies without adding reads to the usual lookup path.
    fn indexed_fallback_txs(
        &self,
        hashes: &[B256],
        missing: impl Iterator<Item = usize>,
        attempted: &B256Set,
    ) -> Vec<(usize, TxHash)> {
        if attempted.is_empty() {
            return Vec::new()
        }
        let mut missing = missing.peekable();
        if missing.peek().is_none() {
            return Vec::new()
        }
        let mut fallback = Vec::new();
        let mut index = self.versioned_hashes_to_txhash.lock();
        for idx in missing {
            if let Some(txs) = index.get(&hashes[idx]) {
                for &tx in txs.iter().rev() {
                    if !attempted.contains(&tx) {
                        fallback.push((idx, tx));
                    }
                }
            }
        }
        fallback
    }

    // Replaces the cell file of `tx` at `path` with its full sidecar, returning `false` if there
    // is none. The cell file is kept if this fails. Called with `file_lock` held for writing.
    fn replace_cells(&self, tx: B256, path: &Path, data: &[u8]) -> io::Result<bool> {
        if !self.cell_sidecars.read().contains_key(&tx) {
            return Ok(false)
        }
        let size = fs::metadata(path).map_or(0, |meta| meta.len());
        write_sidecar_atomically(path, data)?;
        self.cell_sidecars.write().remove(&tx);
        self.rebuilt.remove(&tx);
        self.size_tracker.sub_size(size as usize);
        self.size_tracker.sub_len(1);
        Ok(true)
    }

    // Stores a sample, replacing an older sample and keeping any full sidecar.
    fn insert_cells(
        &self,
        tx: B256,
        data: BlobTransactionCellSidecar,
    ) -> Result<(), BlobStoreError> {
        let path = self.blob_disk_file(tx);
        let buf = encode_cells(&data);
        // `encode_cells` writes the commitments and proofs right before the cells, which end it.
        let end = buf.len() - alloy_rlp::list_length::<_, Cell>(data.cells());
        let start = end -
            alloy_rlp::list_length::<_, Bytes48>(data.commitments()) -
            alloy_rlp::list_length::<_, Bytes48>(data.proofs());
        let file = CellSidecarFile {
            mask: data.mask(),
            versioned_hashes: data.versioned_hashes().collect(),
            without_blobs: start..end,
        };

        let _lock = self.file_lock.write();
        // A cached full sidecar can outlive its file. The index and file decide what to replace.
        let replacing = self.cell_sidecars.read().contains_key(&tx);
        if replacing || !path.exists() {
            let old_size =
                if replacing { fs::metadata(&path).map_or(0, |meta| meta.len()) } else { 0 };
            write_sidecar_atomically(&path, &buf)
                .map_err(|err| DiskFileBlobStoreError::WriteFile(tx, path, err))?;
            self.cell_sidecars.write().insert(tx, file);
            if replacing {
                self.rebuilt.remove(&tx);
                self.size_tracker.sub_size(old_size as usize);
            } else {
                self.size_tracker.inc_len(1);
            }
            self.size_tracker.add_size(buf.len());
        }
        // The sidecar belongs to a live transaction again once the insert succeeds.
        self.txs_to_delete.write().remove(&tx);
        Ok(())
    }

    // Returns the transactions stored as cells with a blob in `hashes`, only those whose blobs
    // can be rebuilt if `recoverable`.
    fn cell_txs_matching(&self, hashes: &B256Set, recoverable: bool) -> Vec<TxHash> {
        if hashes.is_empty() {
            return Vec::new()
        }
        self.cell_sidecars
            .read()
            .iter()
            .filter(|(_, cells)| {
                (cells.mask.is_recoverable() || !recoverable) &&
                    cells.versioned_hashes.iter().any(|hash| hashes.contains(hash))
            })
            .map(|(tx, _)| *tx)
            .collect()
    }

    /// Returns true if the blob for the given transaction hash is in the blob cache or on disk.
    fn contains(&self, tx: B256) -> Result<bool, BlobStoreError> {
        if self.blob_cache.lock().get(&tx).is_some() {
            return Ok(true)
        }
        // we only check if the file exists and assume it's valid
        Ok(self.blob_disk_file(tx).is_file())
    }

    /// Returns all the blob transactions which are in the cache or on the disk.
    fn retain_existing(&self, txs: Vec<B256>) -> Result<Vec<B256>, BlobStoreError> {
        let (in_cache, not_in_cache): (Vec<B256>, Vec<B256>) = {
            let mut cache = self.blob_cache.lock();
            txs.into_iter().partition(|tx| cache.get(tx).is_some())
        };

        let mut existing = in_cache;
        for tx in not_in_cache {
            if self.blob_disk_file(tx).is_file() {
                existing.push(tx);
            }
        }

        Ok(existing)
    }

    /// Retrieves the blob for the given transaction hash from the blob cache or disk.
    fn get_one(
        &self,
        tx: B256,
    ) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        if let Some(blob) = self.blob_cache.lock().get(&tx) {
            return Ok(Some(blob.clone()))
        }
        // A sample can't rebuild its blobs, so the payload builder's lookups skip its file.
        if self.cell_sidecars.read().get(&tx).is_some_and(|cells| !cells.mask.is_recoverable()) {
            return Ok(None)
        }

        Ok(self.read_one(tx)?.and_then(|stored| self.full_sidecar(tx, stored)))
    }

    // Returns a full sidecar read from disk, caching it, or rebuilds one from cells.
    fn full_sidecar(
        &self,
        tx: B256,
        stored: StoredSidecar,
    ) -> Option<Arc<BlobTransactionSidecarVariant>> {
        match stored {
            StoredSidecar::Full(blob) => {
                let blob_arc = Arc::new(blob);
                self.blob_cache.lock().insert(tx, blob_arc.clone());
                Some(blob_arc)
            }
            StoredSidecar::Cells(cells) => self.rebuilt.get_or_rebuild(tx, &cells),
        }
    }

    /// Returns the path to the blob file for the given transaction hash.
    #[inline]
    fn blob_disk_file(&self, tx: B256) -> PathBuf {
        self.blob_dir.join(format!("{tx:x}"))
    }

    /// Retrieves the blob data for the given transaction hash.
    #[inline]
    fn read_one(&self, tx: B256) -> Result<Option<StoredSidecar>, BlobStoreError> {
        let path = self.blob_disk_file(tx);
        let data = {
            let _lock = self.file_lock.read();
            match fs::read(&path) {
                Ok(data) => data,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => {
                    return Err(BlobStoreError::Other(Box::new(DiskFileBlobStoreError::ReadFile(
                        tx, path, e,
                    ))))
                }
            }
        };
        StoredSidecar::decode(&data).map(Some).map_err(BlobStoreError::DecodeError)
    }

    // Reads only the commitments and proofs of a cell file, skipping its cells, or returns `None`
    // if `tx` isn't stored as cells.
    fn read_cells_without_blobs(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionSidecarEip7594>, BlobStoreError> {
        let path = self.blob_disk_file(tx);
        let data = {
            // Taken before the index, which changes with the file under the write lock.
            let _lock = self.file_lock.read();
            let Some(range) =
                self.cell_sidecars.read().get(&tx).map(|cells| cells.without_blobs.clone())
            else {
                return Ok(None)
            };
            let mut data = vec![0; range.len()];
            let read = match fs::File::open(&path) {
                Ok(mut file) => file
                    .seek(SeekFrom::Start(range.start as u64))
                    .and_then(|_| file.read_exact(&mut data)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => Err(e),
            };
            read.map_err(|e| {
                BlobStoreError::Other(Box::new(DiskFileBlobStoreError::ReadFile(tx, path, e)))
            })?;
            data
        };
        let mut buf = data.as_slice();
        let commitments = Decodable::decode(&mut buf)?;
        let proofs = Decodable::decode(&mut buf)?;
        if !buf.is_empty() {
            return Err(alloy_rlp::Error::ListLengthMismatch { expected: 0, got: buf.len() }.into())
        }
        Ok(Some(BlobTransactionSidecarEip7594::new(Vec::new(), commitments, proofs)))
    }

    /// Returns decoded blobs read from disk.
    ///
    /// Only returns sidecars that were found and successfully decoded.
    fn read_many_decoded(&self, txs: Vec<TxHash>) -> Vec<(TxHash, StoredSidecar)> {
        self.read_many_raw(txs)
            .into_iter()
            .filter_map(|(tx, data)| StoredSidecar::decode(&data).map(|sidecar| (tx, sidecar)).ok())
            .collect()
    }

    /// Retrieves the raw blob data for the given transaction hashes.
    ///
    /// Only returns the blobs that were found in file.
    #[inline]
    fn read_many_raw(&self, txs: Vec<TxHash>) -> Vec<(TxHash, Vec<u8>)> {
        let mut res = Vec::with_capacity(txs.len());
        let _lock = self.file_lock.read();
        for tx in txs {
            let path = self.blob_disk_file(tx);
            match fs::read(&path) {
                Ok(data) => {
                    #[cfg(test)]
                    self.files_read.fetch_add(1, Ordering::Relaxed);
                    res.push((tx, data));
                }
                Err(err) => {
                    debug!(target:"txpool::blob", %err, ?tx, "Failed to read blob file");
                }
            };
        }
        res
    }

    /// Writes the blob data for the given transaction hash to the disk, replacing its cell file.
    #[inline]
    fn write_one_encoded(
        &self,
        tx: B256,
        data: &[u8],
        sidecar: &BlobTransactionSidecarVariant,
    ) -> Result<usize, DiskFileBlobStoreError> {
        trace!(target:"txpool::blob", "[{:?}] writing blob file", tx);
        let mut add = 0;
        let path = self.blob_disk_file(tx);
        {
            let _lock = self.file_lock.write();
            if self
                .replace_cells(tx, &path, data)
                .map_err(|e| DiskFileBlobStoreError::WriteFile(tx, path.clone(), e))?
            {
                add = data.len();
            } else if !path.exists() {
                fs::write(&path, data)
                    .map_err(|e| DiskFileBlobStoreError::WriteFile(tx, path, e))?;
                add = data.len();
            }
            self.txs_to_delete.write().remove(&tx);
            self.index_versioned_hashes(tx, sidecar);
        }
        Ok(add)
    }

    /// Retrieves blobs for the given transaction hashes from the blob cache or disk.
    ///
    /// This will not return an error if there are missing blobs. Therefore, the result may be a
    /// subset of the request or an empty vector if none of the blobs were found.
    #[inline]
    fn get_all(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        let mut res = Vec::with_capacity(txs.len());
        let mut cache_miss = Vec::new();
        {
            let mut cache = self.blob_cache.lock();
            for tx in txs {
                if let Some(blob) = cache.get(&tx) {
                    res.push((tx, blob.clone()));
                } else {
                    cache_miss.push(tx)
                }
            }
        }
        if cache_miss.is_empty() {
            return Ok(res)
        }
        let from_disk = self.read_many_decoded(cache_miss);
        if from_disk.is_empty() {
            return Ok(res)
        }
        let mut from_cells = Vec::new();
        let from_disk = from_disk
            .into_iter()
            .filter_map(|(tx, stored)| match stored {
                StoredSidecar::Full(data) => {
                    let data = Arc::new(data);
                    res.push((tx, data.clone()));
                    Some((tx, data))
                }
                StoredSidecar::Cells(cells) => {
                    from_cells.push((tx, cells));
                    None
                }
            })
            .collect::<Vec<_>>();

        {
            let mut cache = self.blob_cache.lock();
            for (tx, data) in from_disk {
                cache.insert(tx, data);
            }
        }
        for (tx, cells) in from_cells {
            if let Some(data) = self.rebuilt.get_or_rebuild(tx, &cells) {
                res.push((tx, data));
            }
        }

        Ok(res)
    }

    /// Retrieves blobs for the given transaction hashes from the blob cache or disk.
    ///
    /// Returns an error if there are any missing blobs.
    #[inline]
    fn get_exact(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        txs.into_iter()
            .map(|tx| self.get_one(tx)?.ok_or(BlobStoreError::MissingSidecar(tx)))
            .collect()
    }

    /// Returns the cached sidecars, so a lookup can scan them without holding the cache lock.
    ///
    /// Matching versioned hashes hashes every commitment and copies matched blobs, which must not
    /// block blob imports and pooled transaction serving.
    fn cached_sidecars(&self) -> Vec<(TxHash, Arc<BlobTransactionSidecarVariant>)> {
        self.blob_cache.lock().iter().map(|(tx, sidecar)| (*tx, Arc::clone(sidecar))).collect()
    }
}

impl fmt::Debug for DiskFileBlobStoreInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskFileBlobStoreInner")
            .field("blob_dir", &self.blob_dir)
            .field("cached_blobs", &self.blob_cache.try_lock().map(|lock| lock.len()))
            .field("txs_to_delete", &self.txs_to_delete.try_read())
            .finish()
    }
}

/// Errors that can occur when interacting with a disk file blob store.
#[derive(Debug, thiserror::Error)]
pub enum DiskFileBlobStoreError {
    /// Thrown during [`DiskFileBlobStore::open`] if the blob store directory cannot be opened.
    #[error("failed to open blobstore at {0}: {1}")]
    /// Indicates a failure to open the blob store directory.
    Open(PathBuf, io::Error),
    /// Failure while reading a blob file.
    #[error("[{0}] failed to read blob file at {1}: {2}")]
    /// Indicates a failure while reading a blob file.
    ReadFile(TxHash, PathBuf, io::Error),
    /// Failure while writing a blob file.
    #[error("[{0}] failed to write blob file at {1}: {2}")]
    /// Indicates a failure while writing a blob file.
    WriteFile(TxHash, PathBuf, io::Error),
    /// Failure while deleting a blob file.
    #[error("[{0}] failed to delete blob file at {1}: {2}")]
    /// Indicates a failure while deleting a blob file.
    DeleteFile(TxHash, PathBuf, io::Error),
}

impl From<DiskFileBlobStoreError> for BlobStoreError {
    fn from(value: DiskFileBlobStoreError) -> Self {
        Self::Other(Box::new(value))
    }
}

/// Configuration for a disk file blob store.
#[derive(Debug, Clone)]
pub struct DiskFileBlobStoreConfig {
    /// The maximum number of blobs to keep in the in memory blob cache.
    pub max_cached_entries: u32,
    /// How to open the blob store.
    pub open: OpenDiskFileBlobStore,
}

impl Default for DiskFileBlobStoreConfig {
    fn default() -> Self {
        Self { max_cached_entries: DEFAULT_MAX_CACHED_BLOBS, open: Default::default() }
    }
}

impl DiskFileBlobStoreConfig {
    /// Set maximum number of blobs to keep in the in memory blob cache.
    pub const fn with_max_cached_entries(mut self, max_cached_entries: u32) -> Self {
        self.max_cached_entries = max_cached_entries;
        self
    }
}

/// How to open a disk file blob store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenDiskFileBlobStore {
    /// Clear everything in the blob store.
    #[default]
    Clear,
    /// Keep the existing blob store and index
    ReIndex,
}

// What the disk store keeps in memory about a cell sidecar file.
#[derive(Debug)]
struct CellSidecarFile {
    // The kept cell columns.
    mask: BlobCellMask,
    versioned_hashes: Vec<B256>,
    // Bytes of the file holding the encoded commitments and proofs.
    without_blobs: Range<usize>,
}

// A sidecar decoded from its blob file.
pub(crate) enum StoredSidecar {
    Full(BlobTransactionSidecarVariant),
    Cells(BlobTransactionCellSidecar),
}

impl StoredSidecar {
    pub(crate) fn decode(data: &[u8]) -> alloy_rlp::Result<Self> {
        match data.split_first() {
            Some((&CELL_SIDECAR_TAG, mut cells)) => decode_cells(&mut cells).map(Self::Cells),
            _ => BlobTransactionSidecarVariant::rlp_decode_fields(&mut &data[..]).map(Self::Full),
        }
    }

    // Encodes the sidecar as its blob file, the inverse of `decode`.
    pub(crate) fn encode(&self) -> Vec<u8> {
        match self {
            Self::Full(sidecar) => {
                let mut buf = Vec::with_capacity(sidecar.rlp_encoded_fields_length());
                sidecar.rlp_encode_fields(&mut buf);
                buf
            }
            Self::Cells(cells) => encode_cells(cells),
        }
    }

    // Returns the sidecar the blob store holds for `hash`, or its sampled cells.
    pub(crate) fn load(
        blob_store: &dyn BlobStore,
        hash: TxHash,
    ) -> Result<Option<Self>, BlobStoreError> {
        if let Some(sidecar) = blob_store.get(hash)? {
            return Ok(Some(Self::Full(Arc::unwrap_or_clone(sidecar))))
        }
        Ok(blob_store.get_cell_sidecar(hash)?.map(Self::Cells))
    }

    // Reattaches the sidecar to its blob transaction, keeping a sample's cells and mask.
    pub(crate) fn into_pool_transaction<T: EthPoolTransaction>(
        self,
        tx: Recovered<T::Consensus>,
    ) -> Option<T> {
        match self {
            Self::Full(sidecar) => T::try_from_eip4844(tx, sidecar),
            Self::Cells(cells) => {
                let sample = PooledBlobSidecar::from_cells(cells);
                let mut tx = T::try_from_eip4844(tx, sample.sidecar().clone())?;
                tx.set_blob_sidecar(sample).then_some(tx)
            }
        }
    }
}

// Stages a sidecar beside its destination so a failed replacement leaves the old file in place.
fn write_sidecar_atomically(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

// Encodes the blob file of `cells`: the tag, then `rlp([mask, commitments, proofs, cells])`
// with the mask as a `u128`.
pub(super) fn encode_cells(cells: &BlobTransactionCellSidecar) -> Vec<u8> {
    let header = Header {
        list: true,
        payload_length: cells.mask().bits().length() +
            alloy_rlp::list_length::<_, Bytes48>(cells.commitments()) +
            alloy_rlp::list_length::<_, Bytes48>(cells.proofs()) +
            alloy_rlp::list_length::<_, Cell>(cells.cells()),
    };
    let mut buf = Vec::with_capacity(1 + header.length_with_payload());
    buf.push(CELL_SIDECAR_TAG);
    header.encode(&mut buf);
    cells.mask().bits().encode(&mut buf);
    alloy_rlp::encode_list::<_, Bytes48>(cells.commitments(), &mut buf);
    alloy_rlp::encode_list::<_, Bytes48>(cells.proofs(), &mut buf);
    alloy_rlp::encode_list::<_, Cell>(cells.cells(), &mut buf);
    buf
}

// Decodes the `rlp([mask, commitments, proofs, cells])` written by [`encode_cells`] after the tag.
fn decode_cells(buf: &mut &[u8]) -> alloy_rlp::Result<BlobTransactionCellSidecar> {
    let mut fields = Header::decode_bytes(buf, true)?;
    let mask = BlobCellMask::from_bits(Decodable::decode(&mut fields)?);
    let sidecar = BlobTransactionCellSidecar::new(
        Decodable::decode(&mut fields)?,
        Decodable::decode(&mut fields)?,
        Decodable::decode(&mut fields)?,
        mask,
    )
    .ok_or(alloy_rlp::Error::Custom("cell sidecar counts do not match"))?;
    if !fields.is_empty() {
        return Err(alloy_rlp::Error::ListLengthMismatch { expected: 0, got: fields.len() })
    }
    Ok(sidecar)
}

#[cfg(test)]
mod tests {
    use alloy_consensus::BlobTransactionSidecar;
    use alloy_eips::{
        eip4844::{kzg_to_versioned_hash, Blob, BlobAndProofV2},
        eip7594::{
            BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, CELLS_PER_EXT_BLOB,
        },
    };

    use super::*;
    use crate::blobstore::{
        cells::tests::{fixture, subset},
        tests::assert_serves_parity_cells,
    };
    use alloy_primitives::{b256, hex, keccak256};
    use reth_concurrency::sync::time::Instant;

    fn tmp_store() -> (DiskFileBlobStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskFileBlobStore::open(dir.path(), Default::default()).unwrap();
        (store, dir)
    }

    // A store that caches no full sidecars, so reads go to disk.
    fn tmp_uncached_store() -> (DiskFileBlobStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let config = DiskFileBlobStoreConfig::default().with_max_cached_entries(0);
        let store = DiskFileBlobStore::open(dir.path(), config).unwrap();
        (store, dir)
    }

    fn rng_blobs(num: usize) -> Vec<(TxHash, BlobTransactionSidecarVariant)> {
        let mut rng = rand::rng();
        (0..num)
            .map(|_| {
                let tx = TxHash::random_with(&mut rng);
                let blob = BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
                    blobs: vec![],
                    commitments: vec![],
                    proofs: vec![],
                });
                (tx, blob)
            })
            .collect()
    }

    fn wrapped_blobs(
        blobs: Vec<(TxHash, BlobTransactionSidecarVariant)>,
    ) -> Vec<(TxHash, PooledBlobSidecar)> {
        blobs.into_iter().map(|(tx, blob)| (tx, blob.into())).collect()
    }

    fn eip7594_single_blob_sidecar() -> (BlobTransactionSidecarVariant, B256, BlobAndProofV2) {
        let blob = Blob::default();
        let commitment = Bytes48::default();
        let cell_proofs = vec![Bytes48::default(); CELLS_PER_EXT_BLOB];

        let versioned_hash = kzg_to_versioned_hash(commitment.as_slice());

        let expected =
            BlobAndProofV2 { blob: Box::new(Blob::default()), proofs: cell_proofs.clone() };
        let sidecar = BlobTransactionSidecarEip7594::new(vec![blob], vec![commitment], cell_proofs);

        (BlobTransactionSidecarVariant::Eip7594(sidecar), versioned_hash, expected)
    }

    // One cell of the blob in `eip7594_single_blob_sidecar`, with its placeholder proofs.
    fn single_cell_sidecar() -> BlobTransactionCellSidecar {
        BlobTransactionCellSidecar::new(
            vec![Bytes48::default()],
            vec![Bytes48::default(); CELLS_PER_EXT_BLOB],
            vec![Cell::default()],
            BlobCellMask::from_bits(1),
        )
        .unwrap()
    }

    #[reth_concurrency::test]
    fn disk_insert_all_get_all() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(10);
        let all_hashes = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        // all cached
        for (tx, blob) in &blobs {
            assert!(store.is_cached(tx));
            let b = store.get(*tx).unwrap().map(Arc::unwrap_or_clone).unwrap();
            assert_eq!(b, *blob);
        }

        let all = store.get_all(all_hashes.clone()).unwrap();
        for (tx, blob) in all {
            assert!(blobs.contains(&(tx, Arc::unwrap_or_clone(blob))), "missing blob {tx:?}");
        }

        assert!(store.contains(all_hashes[0]).unwrap());
        store.delete_all(all_hashes.clone()).unwrap();
        assert!(store.inner.txs_to_delete.read().contains(&all_hashes[0]));
        store.clear_cache();
        store.cleanup();

        assert!(store.get(blobs[0].0).unwrap().is_none());

        let all = store.get_all(all_hashes.clone()).unwrap();
        assert!(all.is_empty());

        assert!(!store.contains(all_hashes[0]).unwrap());
        assert!(store.get_exact(all_hashes).is_err());

        assert_eq!(store.data_size_hint(), Some(0));
        assert_eq!(store.inner.size_tracker.num_blobs.load(Ordering::Relaxed), 0);
    }

    #[reth_concurrency::test]
    fn disk_readmitted_sample_replaces_queued_cells() {
        let (store, _dir) = tmp_store();
        let hash = TxHash::random();
        let old_mask = BlobCellMask::from_bits(1);
        let new_mask = BlobCellMask::from_bits(2 | 4);
        let sample = subset(new_mask);
        let expected = sample.matching_cells(new_mask).unwrap();
        let expected_size = encode_cells(&sample).len();

        store.insert_cells(hash, subset(old_mask)).unwrap();
        store.delete(hash).unwrap();
        store.insert_cells(hash, sample).unwrap();

        assert_eq!(store.get_cells(hash, old_mask).unwrap(), None);
        assert_eq!(store.cleanup().delete_succeed, 0);
        assert_eq!(store.get_cells(hash, new_mask).unwrap(), Some(expected));
        assert_eq!(store.blobs_len(), 1);
        assert_eq!(store.data_size_hint(), Some(expected_size));
    }

    #[reth_concurrency::test]
    fn disk_get_skips_sample_files() {
        let (store, _dir) = tmp_store();
        let tx = TxHash::random();
        store.insert_cells(tx, subset(BlobCellMask::from_bits(1))).unwrap();
        // A read would fail to decode the file.
        fs::write(store.inner.blob_disk_file(tx), b"garbage").unwrap();

        assert_eq!(store.get(tx).unwrap(), None);
    }

    #[reth_concurrency::test]
    fn disk_readmitted_sample_preserves_queued_full_sidecar() {
        let (store, _dir) = tmp_uncached_store();
        let (full, _, _) = eip7594_single_blob_sidecar();
        let tx = TxHash::random();
        store.insert(tx, full.clone().into()).unwrap();
        store.delete(tx).unwrap();
        store.insert_cells(tx, single_cell_sidecar()).unwrap();

        assert_eq!(store.cleanup().delete_succeed, 0);
        assert_eq!(store.get(tx).unwrap().as_deref(), Some(&full));
        assert_eq!(store.blobs_len(), 1);
    }

    #[reth_concurrency::test]
    fn disk_readmitted_full_sidecar_replaces_queued_sample() {
        let (store, _dir) = tmp_uncached_store();
        let (full, _, _) = eip7594_single_blob_sidecar();
        let (tx, other) = (TxHash::random(), TxHash::random());
        for tx in [tx, other] {
            store.insert_cells(tx, single_cell_sidecar()).unwrap();
            store.delete(tx).unwrap();
        }
        store.insert(tx, full.clone().into()).unwrap();
        store.insert_all(vec![(other, full.clone().into())]).unwrap();

        assert_eq!(store.cleanup().delete_succeed, 0);
        for tx in [tx, other] {
            assert_eq!(store.get(tx).unwrap().as_deref(), Some(&full));
        }
        assert_eq!(store.blobs_len(), 2);
    }

    #[reth_concurrency::test]
    fn disk_queued_deletions_count_until_cleanup() {
        let (store, _dir) = tmp_store();
        assert_eq!(store.blobs_len(), 0);

        let blobs = rng_blobs(2);
        let hashes = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs)).unwrap();

        // queued deletions keep the blobs counted, so the store isn't reported empty before
        // cleanup ran
        store.delete_all(vec![hashes[0]]).unwrap();
        assert_eq!(store.blobs_len(), 2);

        store.cleanup();
        assert_eq!(store.blobs_len(), 1);

        // the removed blob is still cached, so it can be queued again
        store.delete(hashes[0]).unwrap();
        store.cleanup();
        assert_eq!(store.blobs_len(), 1);
    }

    #[reth_concurrency::test]
    fn disk_insert_and_retrieve() {
        let (store, _dir) = tmp_store();

        let (tx, blob) = rng_blobs(1).into_iter().next().unwrap();
        store.insert(tx, blob.clone().into()).unwrap();

        assert!(store.is_cached(&tx));
        let retrieved_blob = store.get(tx).unwrap().map(Arc::unwrap_or_clone).unwrap();
        assert_eq!(retrieved_blob, blob);
    }

    #[reth_concurrency::test]
    fn disk_delete_blob() {
        let (store, _dir) = tmp_store();

        let (tx, blob) = rng_blobs(1).into_iter().next().unwrap();
        store.insert(tx, blob.into()).unwrap();
        assert!(store.is_cached(&tx));

        store.delete(tx).unwrap();
        assert!(store.inner.txs_to_delete.read().contains(&tx));
        store.cleanup();

        let result = store.get(tx).unwrap();
        assert_eq!(
            result,
            Some(Arc::new(BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
                blobs: vec![],
                commitments: vec![],
                proofs: vec![]
            })))
        );
    }

    #[reth_concurrency::test]
    fn disk_cleanup_drops_computed_cells() {
        let (store, _dir) = tmp_store();
        let (sidecar, _, _) = eip7594_single_blob_sidecar();
        let tx = B256::random();
        store.insert(tx, sidecar.into()).unwrap();

        // A parity column, so the cells are computed and cached.
        store.get_cells(tx, BlobCellMask::from_bits(1 << 100)).unwrap().unwrap();
        assert!(store.inner.computed.cache.lock().cells.contains(&tx));
        store.delete(tx).unwrap();
        store.cleanup();
        assert!(store.inner.computed.cache.lock().cells.is_empty());
    }

    #[reth_concurrency::test]
    fn disk_get_cells_past_the_budget_skips_the_read() {
        let (store, _dir) = tmp_store();
        let (sidecar, _, _) = eip7594_single_blob_sidecar();
        let (tx, cached) = (B256::random(), B256::random());
        store.insert(tx, sidecar.clone().into()).unwrap();
        store.insert(cached, sidecar.into()).unwrap();
        let parity = BlobCellMask::from_bits(1 << 100);
        let cells = store.get_cells(cached, parity).unwrap();
        assert!(cells.is_some());
        store.clear_cache();

        assert!(store.inner.computed.cache.lock().spend(Instant::now(), 10_000));
        assert_eq!(store.get_cells(tx, parity).unwrap(), None);
        assert!(!store.is_cached(&tx));
        // Cached cells and data columns cost no computation, so they're still read.
        assert_eq!(store.get_cells(cached, parity).unwrap(), cells);
        assert!(store.get_cells(tx, BlobCellMask::DATA_COLUMNS).unwrap().is_some());
        assert!(store.is_cached(&tx));
    }

    #[reth_concurrency::test]
    fn disk_get_cells_of_columns_not_kept_skips_the_read() {
        let (store, _dir) = tmp_store();
        let tx = TxHash::random();
        let kept = BlobCellMask::from_bits(0b11);
        store.insert_cells(tx, subset(kept)).unwrap();
        // A file that can't be decoded shows whether it was read.
        let path = store.inner.blob_disk_file(tx);
        fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(1).unwrap();

        assert_eq!(store.get_cells(tx, BlobCellMask::from_bits(0b100)).unwrap(), None);
        assert_eq!(store.get_cells(tx, BlobCellMask::from_bits(0b101)).unwrap(), None);
        assert!(matches!(
            store.get_cells(tx, kept),
            Err(BlobStoreError::DecodeError(alloy_rlp::Error::InputTooShort))
        ));
    }

    #[reth_concurrency::test]
    fn disk_insert_all_and_delete_all() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(5);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        for (tx, _) in &blobs {
            assert!(store.is_cached(tx));
        }

        store.delete_all(txs.clone()).unwrap();
        store.cleanup();

        for tx in txs {
            let result = store.get(tx).unwrap();
            assert_eq!(
                result,
                Some(Arc::new(BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
                    blobs: vec![],
                    commitments: vec![],
                    proofs: vec![]
                })))
            );
        }
    }

    #[reth_concurrency::test]
    fn disk_get_all_blobs() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(3);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        let retrieved_blobs = store.get_all(txs.clone()).unwrap();
        for (tx, blob) in retrieved_blobs {
            assert!(blobs.contains(&(tx, Arc::unwrap_or_clone(blob))));
        }

        store.delete_all(txs).unwrap();
        store.cleanup();
    }

    #[reth_concurrency::test]
    fn disk_get_exact_blobs_success() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(3);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs.clone())).unwrap();

        let retrieved_blobs = store.get_exact(txs).unwrap();
        for (retrieved_blob, (_, original_blob)) in retrieved_blobs.into_iter().zip(blobs) {
            assert_eq!(Arc::unwrap_or_clone(retrieved_blob), original_blob);
        }
    }

    #[reth_concurrency::test]
    fn disk_get_exact_blobs_failure() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(2);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs)).unwrap();

        // Try to get a blob that was never inserted
        let missing_tx = TxHash::random();
        let result = store.get_exact(vec![txs[0], missing_tx]);
        assert!(result.is_err());
    }

    #[reth_concurrency::test]
    fn disk_data_size_hint() {
        let (store, _dir) = tmp_store();
        assert_eq!(store.data_size_hint(), Some(0));

        let blobs = rng_blobs(2);
        store.insert_all(wrapped_blobs(blobs)).unwrap();
        assert!(store.data_size_hint().unwrap() > 0);
    }

    #[reth_concurrency::test]
    fn disk_cleanup_stat() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(3);
        let txs = blobs.iter().map(|(tx, _)| *tx).collect::<Vec<_>>();
        store.insert_all(wrapped_blobs(blobs)).unwrap();

        store.delete_all(txs).unwrap();
        let stat = store.cleanup();
        assert_eq!(stat.delete_succeed, 3);
        assert_eq!(stat.delete_failed, 0);
    }

    #[reth_concurrency::test]
    fn disk_get_blobs_v3_returns_partial_results() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();

        assert_ne!(versioned_hash, B256::ZERO);

        let request = vec![versioned_hash, B256::ZERO];
        let v2 = store.get_by_versioned_hashes_v2(&request).unwrap();
        assert!(v2.is_none(), "v2 must return null if any requested blob is missing");

        let v3 = store.get_by_versioned_hashes_v3(&request).unwrap();
        assert_eq!(v3, vec![Some(expected), None]);
    }

    #[reth_concurrency::test]
    fn disk_has_blobs_returns_ordered_availability() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();

        let request = vec![B256::ZERO, versioned_hash, versioned_hash];
        assert_eq!(store.has_versioned_hashes(&request).unwrap(), vec![false, true, true]);
    }

    #[reth_concurrency::test]
    fn disk_get_blobs_v4_returns_requested_cells() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();

        let cell_mask = BlobCellMask::from_bits((1u128 << 0) | (1u128 << 7));
        let request = vec![versioned_hash, B256::ZERO];

        let v4 = store.get_by_versioned_hashes_v4(&request, cell_mask).unwrap();
        assert_eq!(v4.len(), request.len());
        assert!(v4[1].is_none());

        let cells_and_proofs = v4[0].as_ref().unwrap();
        assert_eq!(cells_and_proofs.blob_cells.len(), 2);
        assert_eq!(cells_and_proofs.proofs.len(), 2);
        assert!(cells_and_proofs.blob_cells.iter().all(Option::is_some));
        assert_eq!(cells_and_proofs.proofs, vec![Some(Bytes48::default()); 2]);

        assert_serves_parity_cells(&store, &store.inner.computed);
        let (uncached, _dir) = tmp_uncached_store();
        assert_serves_parity_cells(&uncached, &uncached.inner.computed);
    }

    #[reth_concurrency::test]
    fn disk_get_blobs_v3_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();
        store.clear_cache();

        let v3 = store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap();
        assert_eq!(v3, vec![Some(expected)]);
    }

    #[reth_concurrency::test]
    fn disk_has_blobs_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();
        store.clear_cache();

        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![true]);
    }

    #[reth_concurrency::test]
    fn disk_has_blobs_ignores_stale_index_entries() {
        let (store, _dir) = tmp_store();

        let tx_hash = TxHash::random();
        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(tx_hash, sidecar.into()).unwrap();
        store.clear_cache();

        store.delete(tx_hash).unwrap();
        store.cleanup();

        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![false]);
    }

    #[reth_concurrency::test]
    fn disk_get_without_blobs_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let tx_hash = TxHash::random();
        let (sidecar, _, _) = eip7594_single_blob_sidecar();
        let expected = sidecar.as_eip7594().map(without_blobs);
        store.insert(tx_hash, sidecar.into()).unwrap();
        store.clear_cache();

        assert_eq!(store.get_without_blobs(tx_hash).unwrap(), expected);
        assert!(store.is_cached(&tx_hash));
    }

    #[reth_concurrency::test]
    fn disk_get_blobs_v4_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();
        store.clear_cache();

        let v4 = store
            .get_by_versioned_hashes_v4(&[versioned_hash], BlobCellMask::from_bits(1u128))
            .unwrap();
        let cells_and_proofs = v4[0].as_ref().unwrap();
        assert_eq!(cells_and_proofs.blob_cells.len(), 1);
        assert_eq!(cells_and_proofs.proofs, vec![Some(Bytes48::default())]);
    }

    #[reth_concurrency::test]
    fn disk_get_cells_can_fallback_to_disk() {
        let (store, _dir) = tmp_store();

        let tx_hash = TxHash::random();
        let (full, all) = fixture();
        store.insert(tx_hash, BlobTransactionSidecarVariant::Eip7594(full.clone()).into()).unwrap();

        let cell_mask = BlobCellMask::from_bits((1u128 << 0) | (1u128 << 7));
        let expected = all.matching_cells(cell_mask).unwrap();

        store.clear_cache();

        assert_eq!(store.get_cells(tx_hash, cell_mask).unwrap(), Some(expected));
    }

    #[reth_concurrency::test]
    fn disk_double_cleanup_no_failure() {
        let (store, _dir) = tmp_store();

        let blobs = rng_blobs(5);
        let all_hashes: Vec<_> = blobs.iter().map(|(tx, _)| *tx).collect();
        store.insert_all(wrapped_blobs(blobs)).unwrap();
        store.clear_cache();

        // Schedule blobs for deletion
        store.delete_all(all_hashes.clone()).unwrap();

        // First cleanup: files exist, all should succeed
        let stat1 = store.cleanup();
        assert_eq!(stat1.delete_succeed, 5);
        assert_eq!(stat1.delete_failed, 0);

        // Manually re-enqueue the same hashes to simulate a concurrent cleanup race
        store.inner.txs_to_delete.write().extend(all_hashes);

        // Second cleanup: files already deleted, should still report success (NotFound)
        let stat2 = store.cleanup();
        assert_eq!(stat2.delete_succeed, 5);
        assert_eq!(stat2.delete_failed, 0);
    }

    #[reth_concurrency::test]
    fn disk_cell_files_are_tagged_and_cleaned_up() {
        let (store, _dir) = tmp_store();
        let tx = TxHash::random();
        let cells = single_cell_sidecar();
        store.insert_cells(tx, cells.clone()).unwrap();
        let file = fs::read(store.inner.blob_disk_file(tx)).unwrap();
        assert_eq!(file, encode_cells(&cells));

        store.delete(tx).unwrap();
        store.cleanup();
        assert!(store.inner.cell_sidecars.read().is_empty());
    }

    #[reth_concurrency::test]
    fn disk_get_blobs_v3_does_not_cache_disk_reads() {
        let (store, _dir) = tmp_store();
        let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
        let tx = TxHash::random();
        store.insert(tx, sidecar.into()).unwrap();
        store.clear_cache();

        assert_eq!(
            store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap(),
            vec![Some(expected)]
        );
        assert!(!store.is_cached(&tx));
    }

    #[reth_concurrency::test]
    fn disk_cells_keep_the_index_on_a_full_blob() {
        let (store, _dir) = tmp_uncached_store();
        let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
        store.insert(TxHash::random(), sidecar.into()).unwrap();
        // Another transaction keeps one cell of the same blob.
        store.insert_cells(TxHash::random(), single_cell_sidecar()).unwrap();

        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![true]);
        assert_eq!(
            store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap(),
            vec![Some(expected)]
        );
    }

    #[reth_concurrency::test]
    fn disk_failed_cell_write_is_not_recorded() {
        let (store, dir) = tmp_store();
        fs::remove_dir_all(dir.path()).unwrap();
        let tx = TxHash::random();

        let Err(BlobStoreError::Other(err)) = store.insert_cells(tx, single_cell_sidecar()) else {
            panic!("expected a write error")
        };
        assert!(matches!(
            err.downcast_ref::<DiskFileBlobStoreError>(),
            Some(DiskFileBlobStoreError::WriteFile(failed, _, _)) if *failed == tx
        ));
        assert!(store.inner.cell_sidecars.read().is_empty());
        assert_eq!(store.blobs_len(), 0);
    }

    #[reth_concurrency::test]
    fn disk_failed_replacement_keeps_the_cell_file() {
        let (store, _dir) = tmp_uncached_store();
        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        let tx = TxHash::random();
        let cells = single_cell_sidecar();
        store.insert_cells(tx, cells.clone()).unwrap();
        let cell_mask = BlobCellMask::from_bits(1);

        // A directory at the staging path fails the write, even when run as root.
        fs::create_dir(store.inner.blob_disk_file(tx).with_extension("tmp")).unwrap();
        let result = store.insert(tx, sidecar.into());

        let Err(BlobStoreError::Other(err)) = result else { panic!("expected a write error") };
        assert!(matches!(
            err.downcast_ref::<DiskFileBlobStoreError>(),
            Some(DiskFileBlobStoreError::WriteFile(failed, _, _)) if *failed == tx
        ));
        assert_eq!(store.get_cells(tx, cell_mask).unwrap(), cells.matching_cells(cell_mask));
        // The full sidecar was indexed, but the cells cannot rebuild its blob.
        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![false]);
    }

    #[reth_concurrency::test]
    fn disk_cells_are_stored_over_a_deleted_cached_sidecar() {
        let (store, _dir) = tmp_store();
        // A legacy sidecar, which has no body to serve without blobs.
        let (tx, sidecar) = rng_blobs(1).pop().unwrap();
        store.insert(tx, sidecar.into()).unwrap();
        store.delete(tx).unwrap();
        store.cleanup();
        assert!(store.is_cached(&tx));

        let cells = single_cell_sidecar();
        store.insert_cells(tx, cells.clone()).unwrap();
        // The stale cache entry doesn't hide the cells.
        assert_eq!(store.get_without_blobs(tx).unwrap(), Some(cells.without_blobs()));
        // The cells outlive the eviction of the deleted sidecar.
        store.clear_cache();
        let cell_mask = BlobCellMask::from_bits(1);
        assert_eq!(store.get_cells(tx, cell_mask).unwrap(), cells.matching_cells(cell_mask));
    }

    #[reth_concurrency::test]
    fn disk_get_without_blobs_skips_cells() {
        let (store, _dir) = tmp_store();
        let tx = TxHash::random();
        // A deleted full sidecar stays cached after cleanup.
        let (sidecar, _, _) = eip7594_single_blob_sidecar();
        store.insert(tx, sidecar.into()).unwrap();
        store.delete(tx).unwrap();
        store.cleanup();
        assert!(store.is_cached(&tx));
        // The top columns, so the mask is encoded in full.
        let cells = subset(BlobCellMask::from_bits(0b11 << 126));
        store.insert_cells(tx, cells.clone()).unwrap();
        // Matches the commitments and proofs of the whole decoded file.
        let Ok(Some(StoredSidecar::Cells(stored))) = store.inner.read_one(tx) else { panic!() };
        let expected = Some(stored.without_blobs());
        assert_eq!(expected, Some(cells.without_blobs()));
        assert_eq!(store.get_without_blobs(tx).unwrap(), expected);

        // Without its cells the file can't be decoded, but serving it without blobs still works.
        let path = store.inner.blob_disk_file(tx);
        let range = store.inner.cell_sidecars.read()[&tx].without_blobs.clone();
        fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(range.end as u64).unwrap();
        assert!(matches!(
            store.inner.read_one(tx),
            Err(BlobStoreError::DecodeError(alloy_rlp::Error::InputTooShort))
        ));
        assert_eq!(store.get_without_blobs(tx).unwrap(), expected);

        // A misplaced range fails to decode instead of serving other bytes.
        store.inner.cell_sidecars.write().get_mut(&tx).unwrap().without_blobs =
            range.start - 1..range.end;
        assert!(matches!(
            store.get_without_blobs(tx),
            Err(BlobStoreError::DecodeError(alloy_rlp::Error::UnexpectedString))
        ));

        // A missing file is no sidecar, as for whole-file reads, even with a stale cache entry.
        fs::remove_file(&path).unwrap();
        assert!(store.inner.cell_sidecars.read().contains_key(&tx));
        assert_eq!(store.get_without_blobs(tx).unwrap(), None);
    }

    #[reth_concurrency::test]
    fn disk_has_blobs_ignores_index_entries_of_cell_files() {
        let (store, _dir) = tmp_uncached_store();
        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        let tx = TxHash::random();
        store.insert(tx, sidecar.into()).unwrap();
        store.delete(tx).unwrap();
        store.cleanup();
        // The index still points to `tx`, which comes back with one cell.
        store.insert_cells(tx, single_cell_sidecar()).unwrap();

        assert_eq!(store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap(), vec![None]);
        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![false]);
    }

    #[reth_concurrency::test]
    fn disk_get_blobs_v3_rebuilds_a_shared_blob_once() {
        let (store, _dir) = tmp_store();
        let (_, all) = fixture();
        let hash = all.versioned_hashes().next().unwrap();
        let half = subset(BlobCellMask::from_bits(u128::MAX / 3));
        store.insert_cells(B256::random(), half.clone()).unwrap();
        store.insert_cells(B256::random(), half).unwrap();

        assert!(store.get_by_versioned_hashes_v3(&[hash]).unwrap()[0].is_some());
        assert_eq!(store.inner.rebuilt.cache.lock().sidecars.len(), 1);
    }

    #[reth_concurrency::test]
    fn disk_get_blobs_v3_reads_one_copy_of_a_shared_blob() {
        let (store, _dir) = tmp_store();
        let (_, all) = fixture();
        // A hash no copy holds keeps the lookup going past the first copy.
        let hashes = all.versioned_hashes().chain([B256::random()]).collect::<Vec<_>>();
        for _ in 0..3 {
            store.insert_cells(B256::random(), all.clone()).unwrap();
        }

        let found = store.get_by_versioned_hashes_v3(&hashes).unwrap();
        assert_eq!(found.iter().map(Option::is_some).collect::<Vec<_>>(), [true, true, false]);
        // The first copy read covers both blobs, so the others stay unread.
        assert_eq!(store.inner.files_read.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn cell_sidecar_encoding_round_trips_and_is_pinned() {
        let kept = subset(BlobCellMask::from_bits(0b1011));
        let file = encode_cells(&kept);
        assert!(
            matches!(StoredSidecar::decode(&file), Ok(StoredSidecar::Cells(cells)) if cells == kept)
        );
        // Blob files already on disk use this format, so changing it must be deliberate.
        let encoded = &file[1..];
        assert_eq!(encoded.len(), 24960);
        // `list(24957 bytes) || mask 0b1011 || list(2 commitments)`, then the proofs and cells.
        assert_eq!(encoded[..6], hex!("f9617d0bf862"));
        assert_eq!(
            keccak256(encoded),
            b256!("0x2948138e5fbdb4c428508553a0d9aa6715b2112f87ea7efa9999c9c5abb5428a")
        );

        // Encodes the fields of `kept` with `cells` in place of its cells, followed by `trailing`.
        let file_with = |cells: &[Cell], trailing: &[u8]| {
            let mut fields = Vec::new();
            kept.mask().bits().encode(&mut fields);
            alloy_rlp::encode_list::<_, Bytes48>(kept.commitments(), &mut fields);
            alloy_rlp::encode_list::<_, Bytes48>(kept.proofs(), &mut fields);
            alloy_rlp::encode_list::<_, Cell>(cells, &mut fields);
            fields.extend_from_slice(trailing);
            let mut file = vec![CELL_SIDECAR_TAG];
            Header { list: true, payload_length: fields.len() }.encode(&mut file);
            file.extend(fields);
            file
        };
        assert_eq!(file_with(kept.cells(), &[]), file);
        assert_eq!(
            StoredSidecar::decode(&file_with(kept.cells(), &[alloy_rlp::EMPTY_STRING_CODE])).err(),
            Some(alloy_rlp::Error::ListLengthMismatch { expected: 0, got: 1 })
        );
        assert_eq!(
            StoredSidecar::decode(&file_with(&kept.cells()[1..], &[])).err(),
            Some(alloy_rlp::Error::Custom("cell sidecar counts do not match"))
        );
    }

    #[reth_concurrency::test]
    fn disk_deleted_duplicate_keeps_shared_blob() {
        for batched in [false, true] {
            let (store, _dir) = tmp_uncached_store();
            let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
            let (surviving, deleted) = (TxHash::random(), TxHash::random());
            let txs = vec![(surviving, sidecar.clone()), (deleted, sidecar)];
            if batched {
                store.insert_all(wrapped_blobs(txs)).unwrap();
            } else {
                for (tx, sidecar) in txs {
                    store.insert(tx, sidecar.into()).unwrap();
                }
            }

            // Deleting the newest transaction with the blob must not hide the surviving one.
            store.delete(deleted).unwrap();
            store.cleanup();
            assert_eq!(
                store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap(),
                vec![Some(expected)]
            );
            assert_eq!(
                store
                    .get_by_versioned_hashes_v4(&[versioned_hash], BlobCellMask::from_bits(1))
                    .unwrap(),
                vec![Some(BlobCellsAndProofsV1 {
                    blob_cells: vec![Some(Cell::default())],
                    proofs: vec![Some(Bytes48::default())],
                })]
            );
            assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![true]);

            // `cleanup` drops the deleted transaction but keeps one whose file exists again.
            store.inner.unindex_deleted(B256Set::from_iter([surviving]));
            let indexed =
                store.inner.versioned_hashes_to_txhash.lock().get(&versioned_hash).cloned();
            assert_eq!(indexed.unwrap().as_slice(), [surviving]);
        }
    }

    #[reth_concurrency::test]
    fn disk_cleanup_does_not_hide_surviving_duplicate() {
        let (store, _dir) = tmp_uncached_store();
        let (sidecar, versioned_hash, expected) = eip7594_single_blob_sidecar();
        let (surviving, deleted) = (TxHash::random(), TxHash::random());
        store.insert(surviving, sidecar.clone().into()).unwrap();
        for _ in 0..2 {
            store.insert(TxHash::random(), sidecar.clone().into()).unwrap();
        }
        store.insert(deleted, sidecar.into()).unwrap();

        assert!(store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap()[0].is_some());
        assert_eq!(store.inner.files_read.load(Ordering::Relaxed), 1);

        store.delete(deleted).unwrap();
        // Cleanup removes the file before updating the index at the end of the batch.
        {
            let _lock = store.inner.file_lock.write();
            fs::remove_file(store.inner.blob_disk_file(deleted)).unwrap();
        }

        let absent = B256::random();
        let found = store.get_by_versioned_hashes_v3(&[versioned_hash, absent]).unwrap();
        assert_eq!(found.iter().map(Option::is_some).collect::<Vec<_>>(), [true, false]);
        assert_eq!(store.inner.files_read.load(Ordering::Relaxed), 2);
        let found = store
            .get_by_versioned_hashes_v4(&[versioned_hash, absent], BlobCellMask::from_bits(1))
            .unwrap();
        assert_eq!(found.iter().map(Option::is_some).collect::<Vec<_>>(), [true, false]);
        assert_eq!(store.inner.files_read.load(Ordering::Relaxed), 3);

        assert_eq!(
            store.get_by_versioned_hashes_v3(&[versioned_hash]).unwrap(),
            vec![Some(expected)]
        );
        assert!(store.get_by_versioned_hashes_v2(&[versioned_hash]).unwrap().is_some());
        assert!(store
            .get_by_versioned_hashes_v4(&[versioned_hash], BlobCellMask::from_bits(1))
            .unwrap()[0]
            .is_some());
        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![true]);
    }

    #[reth_concurrency::test]
    fn disk_cleanup_does_not_hide_surviving_eip4844_duplicate() {
        let (store, _dir) = tmp_uncached_store();
        let commitment = Bytes48::default();
        let versioned_hash = kzg_to_versioned_hash(commitment.as_slice());
        let sidecar = BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar {
            blobs: vec![Blob::default()],
            commitments: vec![commitment],
            proofs: vec![Bytes48::default()],
        });
        let (surviving, deleted) = (TxHash::random(), TxHash::random());
        store.insert(surviving, sidecar.clone().into()).unwrap();
        for _ in 0..2 {
            store.insert(TxHash::random(), sidecar.clone().into()).unwrap();
        }
        store.insert(deleted, sidecar.into()).unwrap();

        store.delete(deleted).unwrap();
        {
            let _lock = store.inner.file_lock.write();
            fs::remove_file(store.inner.blob_disk_file(deleted)).unwrap();
        }
        let found = store.get_by_versioned_hashes_v1(&[versioned_hash, B256::random()]).unwrap();
        assert_eq!(found.iter().map(Option::is_some).collect::<Vec<_>>(), [true, false]);
        assert_eq!(store.inner.files_read.load(Ordering::Relaxed), 1);
        assert!(store.get_by_versioned_hashes_v1(&[versioned_hash]).unwrap()[0].is_some());
        assert_eq!(store.has_versioned_hashes(&[versioned_hash]).unwrap(), vec![true]);
    }

    #[reth_concurrency::test]
    fn disk_cleanup_fallback_keeps_shared_sidecar_for_two_hashes() {
        let (store, _dir) = tmp_uncached_store();
        let (single_a, shared_hash, _) = eip7594_single_blob_sidecar();
        let other_commitment = Bytes48::from([1; 48]);
        let other_hash = kzg_to_versioned_hash(other_commitment.as_slice());
        let shared = BlobTransactionSidecarVariant::Eip7594(BlobTransactionSidecarEip7594::new(
            vec![Blob::default(); 2],
            vec![Bytes48::default(), other_commitment],
            vec![Bytes48::default(); 2 * CELLS_PER_EXT_BLOB],
        ));
        let single_b = BlobTransactionSidecarVariant::Eip7594(BlobTransactionSidecarEip7594::new(
            vec![Blob::default()],
            vec![other_commitment],
            vec![Bytes48::default(); CELLS_PER_EXT_BLOB],
        ));
        let (surviving, newer, deleted_a, deleted_b) =
            (TxHash::random(), TxHash::random(), TxHash::random(), TxHash::random());
        store.insert(surviving, shared.into()).unwrap();
        store.insert(newer, single_a.clone().into()).unwrap();
        store.insert(deleted_a, single_a.into()).unwrap();
        store.insert(deleted_b, single_b.into()).unwrap();

        store.delete_all(vec![deleted_a, deleted_b]).unwrap();
        {
            let _lock = store.inner.file_lock.write();
            fs::remove_file(store.inner.blob_disk_file(deleted_a)).unwrap();
            fs::remove_file(store.inner.blob_disk_file(deleted_b)).unwrap();
        }
        assert_eq!(store.has_versioned_hashes(&[shared_hash, other_hash]).unwrap(), vec![true; 2]);
        let found = store.get_by_versioned_hashes_v3(&[shared_hash, other_hash]).unwrap();
        assert_eq!(found.iter().map(Option::is_some).collect::<Vec<_>>(), [true; 2]);
        assert_eq!(store.inner.files_read.load(Ordering::Relaxed), 2);
        let found = store
            .get_by_versioned_hashes_v4(&[shared_hash, other_hash], BlobCellMask::from_bits(1))
            .unwrap();
        assert_eq!(found.iter().map(Option::is_some).collect::<Vec<_>>(), [true; 2]);
        assert_eq!(store.inner.files_read.load(Ordering::Relaxed), 4);
    }
}
