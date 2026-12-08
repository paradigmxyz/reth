//! A blob store that counts its reads.

use crate::blobstore::{
    BlobStore, BlobStoreCleanupStat, BlobStoreError, BlobTransactionCellSidecar, InMemoryBlobStore,
    PooledBlobSidecar,
};
use alloy_eips::{
    eip4844::{BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1},
    eip7594::{BlobCellMask, BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, Cell},
};
use alloy_primitives::B256;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

// An `InMemoryBlobStore` that counts `BlobStore::get_without_blobs` calls.
#[derive(Debug, Default)]
pub(crate) struct CountingBlobStore {
    inner: InMemoryBlobStore,
    get_without_blobs_calls: AtomicUsize,
}

impl CountingBlobStore {
    // Returns the number of `BlobStore::get_without_blobs` calls so far.
    pub(crate) fn get_without_blobs_calls(&self) -> usize {
        self.get_without_blobs_calls.load(Ordering::Relaxed)
    }
}

impl BlobStore for CountingBlobStore {
    fn insert(&self, tx: B256, data: PooledBlobSidecar) -> Result<(), BlobStoreError> {
        self.inner.insert(tx, data)
    }

    fn insert_all(&self, txs: Vec<(B256, PooledBlobSidecar)>) -> Result<(), BlobStoreError> {
        self.inner.insert_all(txs)
    }

    fn insert_cells(
        &self,
        tx: B256,
        data: BlobTransactionCellSidecar,
    ) -> Result<(), BlobStoreError> {
        self.inner.insert_cells(tx, data)
    }

    fn delete(&self, tx: B256) -> Result<(), BlobStoreError> {
        self.inner.delete(tx)
    }

    fn delete_all(&self, txs: Vec<B256>) -> Result<(), BlobStoreError> {
        self.inner.delete_all(txs)
    }

    fn cleanup(&self) -> BlobStoreCleanupStat {
        self.inner.cleanup()
    }

    fn get(&self, tx: B256) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        self.inner.get(tx)
    }

    fn get_cell_sidecar(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionCellSidecar>, BlobStoreError> {
        self.inner.get_cell_sidecar(tx)
    }

    fn get_without_blobs(
        &self,
        tx: B256,
    ) -> Result<Option<BlobTransactionSidecarEip7594>, BlobStoreError> {
        self.get_without_blobs_calls.fetch_add(1, Ordering::Relaxed);
        self.inner.get_without_blobs(tx)
    }

    fn contains(&self, tx: B256) -> Result<bool, BlobStoreError> {
        self.inner.contains(tx)
    }

    fn get_all(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<(B256, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError> {
        self.inner.get_all(txs)
    }

    fn get_exact(
        &self,
        txs: Vec<B256>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError> {
        self.inner.get_exact(txs)
    }

    fn get_by_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError> {
        self.inner.get_by_versioned_hashes_v1(versioned_hashes)
    }

    fn get_by_versioned_hashes_v2(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError> {
        self.inner.get_by_versioned_hashes_v2(versioned_hashes)
    }

    fn get_by_versioned_hashes_v3(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError> {
        self.inner.get_by_versioned_hashes_v3(versioned_hashes)
    }

    fn get_by_versioned_hashes_v4(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError> {
        self.inner.get_by_versioned_hashes_v4(versioned_hashes, cell_mask)
    }

    fn has_versioned_hashes(&self, versioned_hashes: &[B256]) -> Result<Vec<bool>, BlobStoreError> {
        self.inner.has_versioned_hashes(versioned_hashes)
    }

    fn get_cells(
        &self,
        tx: B256,
        cell_mask: BlobCellMask,
    ) -> Result<Option<Vec<Cell>>, BlobStoreError> {
        self.inner.get_cells(tx, cell_mask)
    }

    fn data_size_hint(&self) -> Option<usize> {
        self.inner.data_size_hint()
    }

    fn blobs_len(&self) -> usize {
        self.inner.blobs_len()
    }
}
