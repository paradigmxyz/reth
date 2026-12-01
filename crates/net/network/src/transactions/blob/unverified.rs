//! Collects the body and separately fetched cells of an eth/72 blob transaction until they can
//! be verified.

use super::error::StoreError;
use alloy_eips::{
    eip4844::env_settings::EnvKzgSettings,
    eip7594::{BlobCellMask, Cell, CELLS_PER_EXT_BLOB, MAX_BLOBS_PER_TX_FUSAKA},
};
use alloy_rlp::Encodable;
use reth_network_peers::PeerId;
use reth_transaction_pool::{
    blobstore::{BlobTxCellSidecar, PooledBlobSidecar},
    validate::DEFAULT_MAX_TX_INPUT_BYTES,
    PoolTransaction,
};

/// The body and cells received for one eth/72 blob transaction, whose body arrives without blobs.
///
/// Cells are only checked by [`UnverifiedBlobTx::verify`], once the needed columns arrived.
#[derive(Debug)]
pub(super) struct UnverifiedBlobTx<T> {
    // The first body received and its sender.
    body: Option<(PeerId, T)>,
    // Cells received, with disjoint masks.
    replies: Vec<CellReply>,
    // Columns of all replies.
    mask: BlobCellMask,
    // Bytes of the body and the cells.
    bytes: usize,
}

impl<T> Default for UnverifiedBlobTx<T> {
    fn default() -> Self {
        Self { body: None, replies: Vec::new(), mask: BlobCellMask::default(), bytes: 0 }
    }
}

impl<T: PoolTransaction> UnverifiedBlobTx<T> {
    /// Returns the bytes of the body and cells stored.
    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Returns the columns stored.
    pub(super) const fn columns(&self) -> BlobCellMask {
        self.mask
    }

    /// Returns the blob count of the stored body, or `None` before the body arrives.
    pub(super) fn blobs(&self) -> Option<usize> {
        self.body.as_ref().and_then(|(_, tx)| tx.blob_versioned_hashes()).map(<[_]>::len)
    }

    /// Returns whether the body and every column in `target` are stored.
    pub(super) const fn is_ready(&self, target: BlobCellMask) -> bool {
        self.body.is_some() &&
            target.count() > 0 &&
            self.mask.bits() & target.bits() == target.bits()
    }

    /// Stores the body of `tx` sent by `peer` if it fits in `room` bytes, keeping the first body.
    pub(super) fn body(&mut self, peer: PeerId, tx: T, room: usize) -> Result<(), StoreError> {
        let Some(sidecar) = tx.blob_sidecar().and_then(|sidecar| sidecar.as_eip7594()) else {
            return Err(StoreError::Invalid)
        };
        let Some(hashes) = tx.blob_versioned_hashes() else { return Err(StoreError::Invalid) };
        // The commitments are bound to the transaction hash through the versioned hashes, while
        // the proofs are only checked against the cells.
        // Cells can't cover more blobs than a transaction carries, so such a body never finishes.
        if !sidecar.blobs.is_empty() ||
            hashes.is_empty() ||
            hashes.len() > MAX_BLOBS_PER_TX_FUSAKA as usize ||
            sidecar.cell_proofs.len() != hashes.len() * CELLS_PER_EXT_BLOB ||
            !sidecar.versioned_hashes().eq(hashes.iter().copied())
        {
            return Err(StoreError::Invalid)
        }
        // The pool refuses larger blob transactions by default, measured as it does, so such a body
        // would only take room. It isn't malformed, since a pool can be set to accept it.
        let input = tx.input().len().saturating_add(
            tx.access_list().map(|access_list| access_list.length()).unwrap_or_default(),
        );
        if input > DEFAULT_MAX_TX_INPUT_BYTES {
            return Err(StoreError::TooLarge)
        }
        if self.body.is_some() {
            return Err(StoreError::Duplicate)
        }
        // The transaction size leaves out the sidecar, whose proofs are most of the body.
        let size = tx.size() + sidecar.size();
        if size > room {
            return Err(StoreError::NoRoom)
        }
        self.body = Some((peer, tx));
        self.bytes += size;
        Ok(())
    }

    /// Stores the `cells` at the columns in `mask` if they fit in `room` bytes. They must match the
    /// stored body.
    ///
    /// Cells overlapping stored columns are duplicates, which only a stale reply can be since
    /// requests ask for missing columns.
    pub(super) fn cells(
        &mut self,
        mask: BlobCellMask,
        mut cells: Vec<Cell>,
        room: usize,
    ) -> Result<(), StoreError> {
        let Some(blobs) = self.blobs() else { return Err(StoreError::Invalid) };
        if mask.count() == 0 || cells.len() != mask.count() * blobs {
            return Err(StoreError::Invalid)
        }
        if self.mask.bits() & mask.bits() != 0 {
            return Err(StoreError::Duplicate)
        }
        // Decoding can leave spare capacity, which the fetcher doesn't count when it checks that a
        // request fits.
        cells.shrink_to_fit();
        let size = cells.capacity() * size_of::<Cell>();
        if size > room {
            return Err(StoreError::NoRoom)
        }
        self.mask = BlobCellMask::from_bits(self.mask.bits() | mask.bits());
        self.replies.push(CellReply { mask, cells });
        self.bytes += size;
        Ok(())
    }

    /// Checks the cells against the body's commitments and proofs, and attaches them to it.
    ///
    /// Returns the body's sender and the transaction, or `None` if the body is missing or the
    /// cells or the body's proofs are invalid. This runs KZG checks, so it must run off the async
    /// threads.
    pub(super) fn verify(self) -> Option<(PeerId, T)> {
        let (peer, mut transaction) = self.body?;
        // `body` only stores bodies with an EIP-7594 sidecar.
        let metadata = transaction.blob_sidecar()?.as_eip7594()?;
        let hashes = transaction.blob_versioned_hashes()?;
        // Cells are laid out blob by blob, and each column has one reply, see `cells`.
        let mut cells = Vec::with_capacity(metadata.commitments.len() * self.mask.count());
        for blob in 0..metadata.commitments.len() {
            for column in self.mask.selected_indices() {
                let reply = self.replies.iter().find(|reply| reply.mask.contains(column))?;
                let position = reply.mask.selected_indices().position(|index| index == column)?;
                cells.push(*reply.cells.get(blob * reply.mask.count() + position)?);
            }
        }
        let sidecar = BlobTxCellSidecar::new(
            metadata.commitments.clone(),
            metadata.cell_proofs.clone(),
            cells,
            self.mask,
        )?;
        sidecar.validate(hashes, EnvKzgSettings::Default.get()).ok()?;
        transaction.set_blob_sidecar(PooledBlobSidecar::from_cells(sidecar)).then_some(())?;
        Some((peer, transaction))
    }
}

#[cfg(test)]
impl<T> UnverifiedBlobTx<T> {
    // Returns a transaction without body or cells that counts `bytes`, to fill the buffer.
    pub(super) fn filler(bytes: usize) -> Self {
        Self { bytes, ..Default::default() }
    }
}

// The cells of one `Cells` reply, for every blob at the columns in `mask`.
#[derive(Debug)]
struct CellReply {
    mask: BlobCellMask,
    cells: Vec<Cell>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transactions::blob::fetcher::DATA_COLUMNS;
    use alloy_eips::{
        eip4844::Blob,
        eip7594::{BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant},
    };
    use reth_transaction_pool::{test_utils::blob_tx_without_blobs, EthPooledTransaction};

    #[test]
    fn body_and_cells_are_verified() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let peer = PeerId::random();
        let mut unverified = UnverifiedBlobTx::default();
        assert_eq!(unverified.body(peer, tx, usize::MAX), Ok(()));
        assert!(!unverified.is_ready(DATA_COLUMNS));
        let data = cells.get_cells(DATA_COLUMNS).unwrap();
        assert_eq!(unverified.cells(DATA_COLUMNS, data, usize::MAX), Ok(()));
        assert!(unverified.is_ready(DATA_COLUMNS));
        let (sender, tx) = unverified.verify().unwrap();
        assert_eq!(sender, peer);
        assert_eq!(tx.blob_cell_availability().unwrap().get(), DATA_COLUMNS);
    }

    #[test]
    fn cells_of_several_blobs_from_several_replies_are_merged() {
        let (tx, cells) = blob_tx_without_blobs(3);
        let mut unverified = UnverifiedBlobTx::default();
        assert_eq!(unverified.body(PeerId::random(), tx, usize::MAX), Ok(()));
        let (low, high) = (BlobCellMask::from_bits(0b0011), BlobCellMask::from_bits(0b1100));
        assert_eq!(unverified.cells(high, cells.get_cells(high).unwrap(), usize::MAX), Ok(()));
        assert_eq!(unverified.cells(low, cells.get_cells(low).unwrap(), usize::MAX), Ok(()));
        let both = BlobCellMask::from_bits(0b1111);
        assert!(unverified.is_ready(both));
        let (_, tx) = unverified.verify().unwrap();
        let sidecar = tx.blob_sidecar().and_then(PooledBlobSidecar::cells).unwrap();
        assert_eq!(sidecar.cells(), cells.get_cells(both).unwrap());
    }

    #[test]
    fn malformed_bodies_are_rejected() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let mut unverified = UnverifiedBlobTx::default();
        // A body with its blobs isn't an eth/72 body.
        let mut with_blobs = tx.clone();
        let full = BlobTransactionSidecarEip7594::try_from_blobs(vec![Blob::default()]).unwrap();
        assert!(with_blobs.set_blob_sidecar(PooledBlobSidecar::from(
            BlobTransactionSidecarVariant::Eip7594(full)
        )));
        assert_eq!(
            unverified.body(PeerId::random(), with_blobs, usize::MAX),
            Err(StoreError::Invalid)
        );
        // Commitments must match the versioned hashes.
        let mut wrong_commitment = tx;
        let mut sidecar = cells.without_blobs();
        sidecar.commitments[0] = Default::default();
        assert!(wrong_commitment.set_blob_sidecar(PooledBlobSidecar::from(
            BlobTransactionSidecarVariant::Eip7594(sidecar)
        )));
        assert_eq!(
            unverified.body(PeerId::random(), wrong_commitment, usize::MAX),
            Err(StoreError::Invalid)
        );
        // A body with more blobs than a transaction can carry.
        let (too_many, _) = blob_tx_without_blobs(MAX_BLOBS_PER_TX_FUSAKA as u8 + 1);
        assert_eq!(
            unverified.body(PeerId::random(), too_many, usize::MAX),
            Err(StoreError::Invalid)
        );
        assert_eq!(unverified.blobs(), None);
    }

    #[test]
    fn only_the_first_body_is_kept() {
        let (tx, _) = blob_tx_without_blobs(1);
        let (first, second) = (PeerId::random(), PeerId::random());
        let mut unverified = UnverifiedBlobTx::default();
        assert_eq!(unverified.body(first, tx.clone(), usize::MAX), Ok(()));
        assert_eq!(unverified.body(second, tx, usize::MAX), Err(StoreError::Duplicate));
        assert_eq!(unverified.body.unwrap().0, first);
    }

    #[test]
    fn overlapping_cells_are_redundant() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let mask = BlobCellMask::from_bits(1);
        let mut unverified = UnverifiedBlobTx::default();
        assert_eq!(unverified.body(PeerId::random(), tx, usize::MAX), Ok(()));
        assert_eq!(unverified.cells(mask, cells.get_cells(mask).unwrap(), usize::MAX), Ok(()));
        assert_eq!(
            unverified.cells(mask, cells.get_cells(mask).unwrap(), usize::MAX),
            Err(StoreError::Duplicate)
        );
        assert_eq!(unverified.replies.len(), 1);
    }

    #[test]
    fn cells_must_match_the_body() {
        let (tx, cells) = blob_tx_without_blobs(2);
        let (_, single) = blob_tx_without_blobs(1);
        let mask = BlobCellMask::from_bits(1);
        let mut unverified = UnverifiedBlobTx::<EthPooledTransaction>::default();
        // Cells are only stored once the body shows the blob count.
        assert_eq!(
            unverified.cells(mask, cells.get_cells(mask).unwrap(), usize::MAX),
            Err(StoreError::Invalid)
        );
        assert_eq!(unverified.body(PeerId::random(), tx, usize::MAX), Ok(()));
        assert_eq!(
            unverified.cells(mask, single.get_cells(mask).unwrap(), usize::MAX),
            Err(StoreError::Invalid)
        );
        assert_eq!(unverified.cells(mask, cells.get_cells(mask).unwrap(), usize::MAX), Ok(()));
        assert_eq!(unverified.columns(), mask);
    }

    #[test]
    fn parts_larger_than_the_room_are_not_stored() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let mask = BlobCellMask::from_bits(1);
        let mut unverified = UnverifiedBlobTx::default();
        assert_eq!(unverified.body(PeerId::random(), tx.clone(), 0), Err(StoreError::NoRoom));
        assert_eq!(unverified.bytes(), 0);
        assert_eq!(unverified.body(PeerId::random(), tx, usize::MAX), Ok(()));
        let body = unverified.bytes();
        let kept = cells.get_cells(mask).unwrap();
        assert_eq!(unverified.cells(mask, kept.clone(), 0), Err(StoreError::NoRoom));
        assert_eq!(unverified.bytes(), body);

        // Cells that fit by their count are stored, even with the spare capacity decoding leaves.
        let size = kept.len() * size_of::<Cell>();
        let mut decoded = Vec::with_capacity(2 * kept.len());
        decoded.extend(kept);
        assert_eq!(unverified.cells(mask, decoded, size), Ok(()));
        assert_eq!(unverified.bytes(), body + size);
    }
}
