use crate::blobstore::{
    cells::{merge_cells, missing_hashes},
    without_blobs, BlobStore, BlobStoreCleanupStat, BlobStoreError, BlobStoreSize,
    BlobTransactionCellSidecar, ComputedCells, PooledBlobSidecar, RebuiltSidecars,
};
use alloy_eips::{
    eip4844::{env_settings::EnvKzgSettings, BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1},
    eip7594::{BlobCellMask, BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, Cell},
};
use alloy_primitives::{map::B256Map, B256};
use reth_concurrency::sync::parking_lot::RwLock;
use std::sync::Arc;

/// An in-memory blob store.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InMemoryBlobStore {
    inner: Arc<InMemoryBlobStoreInner>,
}

impl InMemoryBlobStore {
    /// Look up EIP-7594 blobs by their versioned hashes.
    ///
    /// This returns a result vector with the **same length and order** as the input
    /// `versioned_hashes`. Each element is `Some(BlobAndProofV2)` if the blob is available, or
    /// `None` if it is missing or an older sidecar version.
    fn get_by_versioned_hashes_eip7594(
        &self,
        versioned_hashes: &[B256],
    ) -> Vec<Option<BlobAndProofV2>> {
        let mut result = vec![None; versioned_hashes.len()];
        if result.is_empty() {
            return result
        }
        let mut missing_count = result.len();
        let (blob_sidecars, cells) = self.inner.snapshot();
        for (_, blob_sidecar) in blob_sidecars {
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

            // Return early if all blobs are found.
            if missing_count == 0 {
                // since versioned_hashes may have duplicates, we double check here
                if result.iter().all(|blob| blob.is_some()) {
                    return result
                }
            }
        }
        let mut missing = missing_hashes(versioned_hashes, &result);
        for (tx, cells) in cells {
            // Sidecars sharing a blob are rebuilt only while it is missing.
            if cells.versioned_hashes().any(|hash| missing.contains(&hash)) &&
                let Some(sidecar) = self.inner.rebuilt.get_or_rebuild(tx, &cells) &&
                let Some(sidecar) = sidecar.as_eip7594()
            {
                for (hash_idx, match_result) in sidecar.match_versioned_hashes(versioned_hashes) {
                    missing.remove(&versioned_hashes[hash_idx]);
                    result[hash_idx].get_or_insert(match_result);
                }
            }
        }
        result
    }

    /// Look up EIP-7594 blob cells by their versioned hashes.
    fn get_by_versioned_hashes_cells_eip7594(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        let mut result = vec![None; versioned_hashes.len()];
        if result.is_empty() {
            return Ok(result)
        }
        let mut missing_count = result.len();
        let (blob_sidecars, cells) = self.inner.snapshot();
        for (tx, blob_sidecar) in blob_sidecars {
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
        let missing = missing_hashes(versioned_hashes, &result);
        for (_, cells) in cells
            .into_iter()
            .filter(|(_, cells)| cells.versioned_hashes().any(|hash| missing.contains(&hash)))
        {
            for (hash_idx, match_result) in
                cells.match_versioned_hashes_cells(versioned_hashes, cell_mask)
            {
                merge_cells(&mut result[hash_idx], match_result);
            }
        }
        Ok(result)
    }
}

#[derive(Debug, Default)]
struct InMemoryBlobStoreInner {
    /// Storage for all blob data.
    store: RwLock<B256Map<Arc<BlobTransactionSidecarVariant>>>,
    // Sidecars that keep only some cells, for transactions not in `store`. Locked after `store`
    // when both are held.
    cells: RwLock<B256Map<Arc<BlobTransactionCellSidecar>>>,
    // Sidecars rebuilt from `cells`.
    rebuilt: RebuiltSidecars,
    // Cells computed from the sidecars in `store`.
    computed: ComputedCells,
    size_tracker: BlobStoreSize,
}

type BlobStoreSnapshot =
    (Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, Vec<(B256, Arc<BlobTransactionCellSidecar>)>);

impl InMemoryBlobStoreInner {
    // Returns the sidecar of `tx`, rebuilding it from cells if needed.
    fn get(&self, tx: &B256) -> Option<Arc<BlobTransactionSidecarVariant>> {
        let cells = {
            // Held across both lookups, so a move from cells to full is not missed.
            let store = self.store.read();
            if let Some(sidecar) = store.get(tx) {
                return Some(Arc::clone(sidecar))
            }
            self.cells.read().get(tx).cloned()?
        };
        self.rebuilt.get_or_rebuild(*tx, &cells)
    }

    // Holds `store` while reading `cells`, so a promotion between the two maps is not missed.
    fn snapshot(&self) -> BlobStoreSnapshot {
        let store = self.store.read();
        let sidecars = store.iter().map(|(tx, sidecar)| (*tx, Arc::clone(sidecar))).collect();
        let cells = self.cells.read().iter().map(|(tx, cells)| (*tx, Arc::clone(cells))).collect();
        (sidecars, cells)
    }

    // Removes the cell sidecar of `tx` and returns its size.
    fn remove_cells(
        &self,
        cells: &mut B256Map<Arc<BlobTransactionCellSidecar>>,
        tx: &B256,
    ) -> usize {
        self.rebuilt.remove(tx);
        cells.remove(tx).map(|cells| cells.size()).unwrap_or_default()
    }
}

impl PartialEq for InMemoryBlobStoreInner {
    fn eq(&self, other: &Self) -> bool {
        self.store.read().eq(&*other.store.read()) && self.cells.read().eq(&*other.cells.read())
    }
}

impl BlobStore for InMemoryBlobStore {
    fn insert(&self, tx: B256, mut data: PooledBlobSidecar) -> Result<(), BlobStoreError> {
        if let Some(cells) = data.take_computed_cells() {
            self.inner.computed.insert(tx, cells);
        }
        let mut store = self.inner.store.write();
        let mut cells = self.inner.cells.write();
        let sub = self.inner.remove_cells(&mut cells, &tx);
        self.inner.size_tracker.sub_size(sub);
        self.inner.size_tracker.add_size(insert_size(&mut store, tx, data.into_sidecar()));
        self.inner.size_tracker.update_len(store.len() + cells.len());
        Ok(())
    }

    fn insert_all(&self, txs: Vec<(B256, PooledBlobSidecar)>) -> Result<(), BlobStoreError> {
        if txs.is_empty() {
            return Ok(())
        }
        let mut store = self.inner.store.write();
        let mut cells = self.inner.cells.write();
        let mut total_add = 0;
        let mut total_sub = 0;
        for (tx, mut data) in txs {
            if let Some(computed) = data.take_computed_cells() {
                self.inner.computed.insert(tx, computed);
            }
            total_sub += self.inner.remove_cells(&mut cells, &tx);
            let add = insert_size(&mut store, tx, data.into_sidecar());
            total_add += add;
        }
        self.inner.size_tracker.sub_size(total_sub);
        self.inner.size_tracker.add_size(total_add);
        self.inner.size_tracker.update_len(store.len() + cells.len());
        Ok(())
    }

    fn insert_cells(
        &self,
        tx: B256,
        data: BlobTransactionCellSidecar,
    ) -> Result<(), BlobStoreError> {
        let store = self.inner.store.read();
        // A full sidecar holds every cell, so only an earlier sample is replaced.
        if store.contains_key(&tx) {
            return Ok(())
        }
        let mut cells = self.inner.cells.write();
        self.inner.size_tracker.add_size(data.size());
        if let Some(old) = cells.insert(tx, Arc::new(data)) {
            self.inner.size_tracker.sub_size(old.size());
            self.inner.rebuilt.remove(&tx);
        }
        self.inner.size_tracker.update_len(store.len() + cells.len());
        Ok(())
    }

    fn delete(&self, tx: B256) -> Result<(), BlobStoreError> {
        let mut store = self.inner.store.write();
        let mut cells = self.inner.cells.write();
        let sub = remove_size(&mut store, &tx) + self.inner.remove_cells(&mut cells, &tx);
        self.inner.computed.remove(&tx);
        self.inner.size_tracker.sub_size(sub);
        self.inner.size_tracker.update_len(store.len() + cells.len());
        Ok(())
    }

    fn delete_all(&self, txs: Vec<B256>) -> Result<(), BlobStoreError> {
        if txs.is_empty() {
            return Ok(())
        }
        let mut store = self.inner.store.write();
        let mut cells = self.inner.cells.write();
        let mut total_sub = 0;
        for tx in txs {
            total_sub += remove_size(&mut store, &tx) + self.inner.remove_cells(&mut cells, &tx);
            self.inner.computed.remove(&tx);
        }
        self.inner.size_tracker.sub_size(total_sub);
        self.inner.size_tracker.update_len(store.len() + cells.len());
        Ok(())
    }

    fn cleanup(&self) -> BlobStoreCleanupStat {
        BlobStoreCleanupStat::default()
    }

    // Retrieves the decoded blob data for the given transaction hash.
    fn get(&self, tx: B256) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        Ok(self.inner.get(&tx))
    }

    fn get_cell_sidecar(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionCellSidecar>, BlobStoreError> {
        let cells = self.inner.cells.read().get(&tx).cloned();
        Ok(cells.map(Arc::unwrap_or_clone))
    }

    fn get_without_blobs(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionSidecarEip7594>, BlobStoreError> {
        let cells = {
            // Hold the guard across both lookups so a move from cells to full is not missed.
            let store = self.inner.store.read();
            if let Some(sidecar) = store.get(&tx).cloned() {
                drop(store);
                return Ok(sidecar.as_eip7594().map(without_blobs))
            }
            self.inner.cells.read().get(&tx).cloned()
        };
        Ok(cells.map(|cells| cells.without_blobs()))
    }

    fn contains(&self, tx: B256) -> Result<bool, BlobStoreError> {
        Ok(self.inner.store.read().contains_key(&tx) || self.inner.cells.read().contains_key(&tx))
    }

    fn get_all(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        Ok(txs.into_iter().filter_map(|tx| self.inner.get(&tx).map(|item| (tx, item))).collect())
    }

    fn get_exact(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        if txs.is_empty() {
            return Ok(Vec::new());
        }
        txs.into_iter()
            .map(|tx| self.inner.get(&tx).ok_or(BlobStoreError::MissingSidecar(tx)))
            .collect()
    }

    fn get_by_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError> {
        let mut result = vec![None; versioned_hashes.len()];
        if result.is_empty() {
            return Ok(result)
        }
        let blob_sidecars = self.inner.store.read().values().cloned().collect::<Vec<_>>();
        for blob_sidecar in blob_sidecars {
            if let Some(blob_sidecar) = blob_sidecar.as_eip4844() {
                for (hash_idx, match_result) in
                    blob_sidecar.match_versioned_hashes(versioned_hashes)
                {
                    result[hash_idx] = Some(match_result);
                }
            }

            // Return early if all blobs are found.
            if result.iter().all(|blob| blob.is_some()) {
                break;
            }
        }
        Ok(result)
    }

    fn get_by_versioned_hashes_v2(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError> {
        let result = self.get_by_versioned_hashes_eip7594(versioned_hashes);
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
        Ok(self.get_by_versioned_hashes_eip7594(versioned_hashes))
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
        if result.is_empty() {
            return Ok(result)
        }
        let (blob_sidecars, cells) = self.inner.snapshot();
        for (_, blob_sidecar) in blob_sidecars {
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
        // Only blobs that can be rebuilt from their cells count as available.
        for (_, cells) in cells.into_iter().filter(|(_, cells)| cells.is_recoverable()) {
            for available_hash in cells.versioned_hashes() {
                for (idx, requested_hash) in versioned_hashes.iter().enumerate() {
                    if *requested_hash == available_hash {
                        result[idx] = true;
                    }
                }
            }
        }
        Ok(result)
    }

    fn get_cells(
        &self,
        tx: B256,
        cell_mask: BlobCellMask,
    ) -> Result<Option<Vec<Cell>>, BlobStoreError> {
        let Some(sidecar) = self.inner.store.read().get(&tx).cloned() else {
            return Ok(self
                .inner
                .cells
                .read()
                .get(&tx)
                .and_then(|cells| cells.matching_cells(cell_mask)))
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

/// Removes the given blob from the store and returns the size of the blob that was removed.
#[inline]
fn remove_size(store: &mut B256Map<Arc<BlobTransactionSidecarVariant>>, tx: &B256) -> usize {
    store.remove(tx).map(|rem| rem.size()).unwrap_or_default()
}

/// Inserts the given blob into the store and returns the size of the blob that was added.
///
/// We don't need to handle the size updates for replacements because transactions are unique.
#[inline]
fn insert_size(
    store: &mut B256Map<Arc<BlobTransactionSidecarVariant>>,
    tx: B256,
    blob: BlobTransactionSidecarVariant,
) -> usize {
    let add = blob.size();
    store.insert(tx, Arc::new(blob));
    add
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        blobstore::cells::tests::{fixture, subset},
        test_utils::{custom_kzg_settings, OkValidator},
        CoinbaseTipOrdering, EthPooledTransaction, Pool,
    };
    use alloy_consensus::BlobTransactionSidecar;
    use alloy_eips::{
        eip4844::{kzg_to_versioned_hash, Blob, BlobAndProofV2, Bytes48},
        eip7594::{
            BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, CELLS_PER_EXT_BLOB,
        },
    };
    use std::{sync::mpsc, thread, time::Duration};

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

    fn eip4844_single_blob_sidecar() -> (BlobTransactionSidecarVariant, B256) {
        let blob = Blob::default();
        let commitment = Bytes48::repeat_byte(1u8);
        let proof = Bytes48::default();
        let versioned_hash = kzg_to_versioned_hash(commitment.as_slice());
        let sidecar = BlobTransactionSidecar {
            blobs: vec![blob],
            commitments: vec![commitment],
            proofs: vec![proof],
        };

        (BlobTransactionSidecarVariant::Eip4844(sidecar), versioned_hash)
    }

    #[reth_concurrency::test]
    fn mem_has_blobs_returns_ordered_availability() {
        let store = InMemoryBlobStore::default();

        let (eip7594_sidecar, eip7594_hash, _) = eip7594_single_blob_sidecar();
        let (eip4844_sidecar, eip4844_hash) = eip4844_single_blob_sidecar();
        store.insert(B256::random(), eip7594_sidecar.into()).unwrap();
        store.insert(B256::random(), eip4844_sidecar.into()).unwrap();

        let request = vec![eip7594_hash, B256::ZERO, eip4844_hash, eip7594_hash];
        assert_eq!(store.has_versioned_hashes(&request).unwrap(), vec![true, false, true, true]);
    }

    #[reth_concurrency::test]
    fn mem_get_blobs_v3_returns_partial_results() {
        let store = InMemoryBlobStore::default();
        let (sidecar, hash, expected) = eip7594_single_blob_sidecar();
        let (older, older_hash) = eip4844_single_blob_sidecar();
        store.insert(B256::random(), sidecar.into()).unwrap();
        store.insert(B256::random(), older.into()).unwrap();

        let request = [B256::ZERO, hash, older_hash, hash];
        assert_eq!(store.get_by_versioned_hashes_v2(&request).unwrap(), None);
        assert_eq!(
            store.get_by_versioned_hashes_v3(&request).unwrap(),
            vec![None, Some(expected.clone()), None, Some(expected.clone())]
        );
        assert_eq!(
            store.get_by_versioned_hashes_v2(&[hash, hash]).unwrap(),
            Some(vec![expected.clone(), expected])
        );
    }

    #[reth_concurrency::test]
    fn mem_get_blobs_v4_returns_requested_cells() {
        let store = InMemoryBlobStore::default();

        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(B256::random(), sidecar.into()).unwrap();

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

        // Parity columns are served as alloy computes them, from the cells kept by validation if
        // the store has them. Without them, nothing is cached.
        let (full, all) = fixture();
        let cell_mask = BlobCellMask::from_bits(1 | 1 << 100 | 1 << 127);
        let mut request = full.versioned_hashes().collect::<Vec<_>>();
        request.reverse();
        let mut expected = vec![None; request.len()];
        for (idx, found) in full.match_versioned_hashes_cells(&request, cell_mask).unwrap() {
            expected[idx] = Some(found);
        }
        let plain = B256::random();
        store.insert(plain, BlobTransactionSidecarVariant::Eip7594(full.clone()).into()).unwrap();
        assert_eq!(store.get_by_versioned_hashes_v4(&request, cell_mask).unwrap(), expected);
        assert!(!store.inner.computed.cache.lock().cells.contains(&plain));

        let tx = B256::random();
        let mut pooled =
            PooledBlobSidecar::from(BlobTransactionSidecarVariant::Eip7594(full.clone()));
        pooled.set_computed_cells(all.cells().to_vec());
        store.insert(tx, pooled).unwrap();
        assert!(store.inner.computed.cache.lock().cells.contains(&tx));
        assert_eq!(store.get_by_versioned_hashes_v4(&request, cell_mask).unwrap(), expected);
    }

    #[reth_concurrency::test]
    fn mem_get_cells_returns_requested_cells() {
        let store = InMemoryBlobStore::default();

        let tx_hash = B256::random();
        let (sidecar, versioned_hash, _) = eip7594_single_blob_sidecar();
        store.insert(tx_hash, sidecar.into()).unwrap();

        let cell_mask = BlobCellMask::from_bits((1u128 << 0) | (1u128 << 7));
        let expected = store
            .get_by_versioned_hashes_v4(&[versioned_hash], cell_mask)
            .unwrap()
            .pop()
            .unwrap()
            .unwrap()
            .blob_cells
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .unwrap();

        assert_eq!(store.get_cells(tx_hash, cell_mask).unwrap(), Some(expected));
    }

    #[reth_concurrency::test]
    fn mem_deletes_drop_computed_cells() {
        let store = InMemoryBlobStore::default();
        let (sidecar, _, _) = eip7594_single_blob_sidecar();
        let (first, second) = (B256::random(), B256::random());
        store.insert_all(vec![(first, sidecar.clone().into()), (second, sidecar.into())]).unwrap();

        // A parity column, so the cells are computed and cached.
        let mask = BlobCellMask::from_bits(1 << 100);
        store.get_cells(first, mask).unwrap().unwrap();
        store.get_cells(second, mask).unwrap().unwrap();
        assert_eq!(store.inner.computed.cache.lock().cells.len(), 2);

        store.delete(first).unwrap();
        assert!(!store.inner.computed.cache.lock().cells.contains(&first));
        store.delete_all(vec![second]).unwrap();
        assert!(store.inner.computed.cache.lock().cells.is_empty());
    }

    #[reth_concurrency::test]
    fn mem_get_blobs_v3_rebuilds_a_shared_blob_once() {
        let store = InMemoryBlobStore::default();
        let (_, all) = fixture();
        let hash = all.versioned_hashes().next().unwrap();
        let half = subset(BlobCellMask::from_bits(u128::MAX / 3));
        store.insert_cells(B256::random(), half.clone()).unwrap();
        store.insert_cells(B256::random(), half).unwrap();

        assert!(store.get_by_versioned_hashes_v3(&[hash]).unwrap()[0].is_some());
        assert_eq!(store.inner.rebuilt.cache.lock().sidecars.len(), 1);
    }

    #[reth_concurrency::test]
    fn mem_get_blobs_v1_preserves_order_and_duplicates() {
        let store = InMemoryBlobStore::default();
        let (sidecar, hash) = eip4844_single_blob_sidecar();
        let (newer, newer_hash, _) = eip7594_single_blob_sidecar();
        store.insert(B256::random(), sidecar.into()).unwrap();
        store.insert(B256::random(), newer.into()).unwrap();

        let expected =
            BlobAndProofV1 { blob: Box::new(Blob::default()), proof: Bytes48::default() };
        let request = [B256::ZERO, hash, newer_hash, hash];
        assert_eq!(
            store.get_by_versioned_hashes_v1(&request).unwrap(),
            vec![None, Some(expected.clone()), None, Some(expected)]
        );
    }

    #[reth_concurrency::test]
    fn mem_empty_lookups_do_not_lock_the_store() {
        let store = InMemoryBlobStore::default();
        let store_guard = store.inner.store.write();
        let cells_guard = store.inner.cells.write();

        let (sender, receiver) = mpsc::channel();
        let reader = store.clone();
        let lookup = thread::spawn(move || {
            assert_eq!(reader.get_by_versioned_hashes_v1(&[]).unwrap(), Vec::new());
            assert_eq!(reader.get_by_versioned_hashes_v2(&[]).unwrap(), Some(Vec::new()));
            assert_eq!(reader.get_by_versioned_hashes_v3(&[]).unwrap(), Vec::new());
            assert_eq!(reader.has_versioned_hashes(&[]).unwrap(), Vec::<bool>::new());
            assert_eq!(
                reader.get_by_versioned_hashes_v4(&[], BlobCellMask::from_bits(1)).unwrap(),
                Vec::new()
            );
            sender.send(()).unwrap();
        });
        let completed = receiver.recv_timeout(Duration::from_secs(5));
        drop(cells_guard);
        drop(store_guard);
        lookup.join().unwrap();
        completed.unwrap();
    }

    // Relies on parking_lot's timed write lock, which the simulated lock does not provide.
    #[cfg(not(all(feature = "fuzz", dst)))]
    #[test]
    fn mem_snapshot_keeps_promoted_cells() {
        let store = InMemoryBlobStore::default();
        let (full, _) = fixture();
        let tx = B256::random();
        let half = subset(BlobCellMask::from_bits(u128::MAX / 3));
        store.insert_cells(tx, half.clone()).unwrap();
        let other = B256::random();
        let (sidecar, _) = eip4844_single_blob_sidecar();
        store.insert(other, sidecar.into()).unwrap();
        let sidecar = store.get(other).unwrap().unwrap();
        let references = Arc::strong_count(&sidecar);

        // Block cell capture after the full-sidecar handles have been cloned.
        let cells_guard = store.inner.cells.write();
        let reader = store.clone();
        let lookup = thread::spawn(move || reader.inner.snapshot());
        let start = std::time::Instant::now();
        while Arc::strong_count(&sidecar) == references && start.elapsed() < Duration::from_secs(5)
        {
            thread::yield_now();
        }
        let cloned = Arc::strong_count(&sidecar) > references;
        let store_guard = store.inner.store.try_write_for(Duration::from_millis(100));
        let promotion_blocked = store_guard.is_none();
        drop(store_guard);
        drop(cells_guard);
        let (sidecars, mut cells) = lookup.join().unwrap();

        assert!(cloned, "snapshot did not capture the full sidecar");
        assert!(promotion_blocked, "store guard was released before cells were captured");
        store.insert(tx, BlobTransactionSidecarVariant::Eip7594(full.clone()).into()).unwrap();
        assert!(store.inner.cells.read().is_empty());
        assert_eq!(sidecars.len(), 1);
        assert_eq!(cells.len(), 1);
        let (captured_tx, captured_cells) = cells.pop().unwrap();
        assert_eq!(captured_tx, tx);
        assert_eq!(&*captured_cells, &half);
    }

    #[reth_concurrency::test]
    fn mem_new_sample_replaces_earlier_cells() {
        let store = InMemoryBlobStore::default();
        let tx = B256::random();
        let (old_mask, new_mask) = (BlobCellMask::from_bits(1), BlobCellMask::from_bits(2 | 4));
        let sample = subset(new_mask);
        let (expected, expected_size) = (sample.matching_cells(new_mask).unwrap(), sample.size());

        store.insert_cells(tx, subset(old_mask)).unwrap();
        store.insert_cells(tx, sample).unwrap();

        assert_eq!(store.get_cells(tx, old_mask).unwrap(), None);
        assert_eq!(store.get_cells(tx, new_mask).unwrap(), Some(expected));
        assert_eq!(store.get_cell_sidecar(tx).unwrap().map(|cells| cells.mask()), Some(new_mask));
        assert_eq!(store.blobs_len(), 1);
        assert_eq!(store.data_size_hint(), Some(expected_size));
    }

    #[reth_concurrency::test]
    fn pool_rebuilds_blobs_with_validator_kzg_settings() {
        let settings = custom_kzg_settings();
        let mut blob = Blob::default();
        blob[31] = 1;
        let full =
            BlobTransactionSidecarEip7594::try_from_blobs_with_settings(vec![blob], settings.get())
                .unwrap();
        let all = BlobTransactionCellSidecar::try_from_sidecar(&full, settings.get()).unwrap();
        // Every other column, so the blobs and proofs must be rebuilt.
        let mask = BlobCellMask::from_bits(u128::MAX / 3);
        let half = BlobTransactionCellSidecar::new(
            all.commitments().to_vec(),
            all.proofs().to_vec(),
            all.matching_cells(mask).unwrap(),
            mask,
        )
        .unwrap();
        let store = InMemoryBlobStore::default();
        let tx = B256::random();
        store.insert_cells(tx, half).unwrap();
        let validator =
            OkValidator::<EthPooledTransaction>::default().with_kzg_settings(settings.clone());
        let _pool =
            Pool::new(validator, CoinbaseTipOrdering::default(), store.clone(), Default::default());
        assert_eq!(store.kzg_settings(), settings);
        assert_eq!(
            store.get(tx).unwrap().unwrap(),
            Arc::new(BlobTransactionSidecarVariant::Eip7594(full))
        );
    }
}
