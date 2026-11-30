//! Collects the body and separately fetched cells of an eth/72 blob transaction until they can
//! be verified.

use alloy_eips::{
    eip4844::env_settings::EnvKzgSettings,
    eip7594::{BlobCellMask, Cell, CELLS_PER_EXT_BLOB, MAX_BLOBS_PER_TX_FUSAKA},
};
use reth_network_peers::PeerId;
use reth_transaction_pool::{
    blobstore::{BlobTxCellSidecar, PooledBlobSidecar},
    PoolTransaction,
};

/// The body and cells received for one eth/72 blob transaction, whose body arrives without blobs.
///
/// Cells may arrive before the body. They are only checked by [`UnverifiedBlobTx::verify`], once
/// the needed columns arrived.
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
    ///
    /// Cells stored for another blob count are dropped, so their columns are requested again.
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
        if self.body.is_some() {
            return Err(StoreError::Duplicate)
        }
        // The transaction size leaves out the sidecar, whose proofs are most of the body.
        let size = tx.size() + sidecar.size();
        if size > room {
            return Err(StoreError::NoRoom)
        }
        let blobs = hashes.len();
        self.body = Some((peer, tx));
        self.replies.retain(|reply| reply.cells.len() == reply.mask.count() * blobs);
        self.mask = BlobCellMask::from_bits(
            self.replies.iter().fold(0, |mask, reply| mask | reply.mask.bits()),
        );
        self.bytes = size + self.replies.iter().map(CellReply::size).sum::<usize>();
        Ok(())
    }

    /// Stores the `cells` at the columns in `mask` if they fit in `room` bytes.
    ///
    /// Cells overlapping stored columns are duplicates, which only a stale reply can be since
    /// requests ask for missing columns.
    pub(super) fn cells(
        &mut self,
        mask: BlobCellMask,
        cells: Vec<Cell>,
        room: usize,
    ) -> Result<(), StoreError> {
        let mut reply = CellReply { mask, cells };
        let len = reply.cells.len();
        let blobs = self.blobs();
        if mask.count() == 0 ||
            len == 0 ||
            !len.is_multiple_of(mask.count()) ||
            len > mask.count() * MAX_BLOBS_PER_TX_FUSAKA as usize ||
            blobs.is_some_and(|blobs| len != mask.count() * blobs)
        {
            return Err(StoreError::Invalid)
        }
        if self.mask.bits() & mask.bits() != 0 {
            return Err(StoreError::Duplicate)
        }
        // Decoding can leave spare capacity, which the fetcher doesn't count when it checks that a
        // request fits.
        reply.cells.shrink_to_fit();
        let size = reply.size();
        if size > room {
            return Err(StoreError::NoRoom)
        }
        self.mask = BlobCellMask::from_bits(self.mask.bits() | mask.bits());
        self.replies.push(reply);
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

/// Why a body or cells weren't stored in a [`UnverifiedBlobTx`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StoreError {
    /// A body is already stored, or the cells overlap stored columns.
    Duplicate,
    /// They don't fit in the room left.
    NoRoom,
    /// They can't belong to an eth/72 blob transaction or to the stored body.
    Invalid,
}

// The cells of one `Cells` reply, for every blob at the columns in `mask`.
#[derive(Debug)]
struct CellReply {
    mask: BlobCellMask,
    cells: Vec<Cell>,
}

impl CellReply {
    // Bytes held by the cells.
    const fn size(&self) -> usize {
        self.cells.capacity() * size_of::<Cell>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_utils::transactions::blob_tx_without_blobs, transactions::blob::fetcher::DATA_COLUMNS,
    };
    use alloy_eips::{
        eip4844::Blob,
        eip7594::{BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant},
    };
    use reth_primitives_traits::InMemorySize;
    use reth_transaction_pool::EthPooledTransaction;

    #[test]
    fn body_and_cells_meet_in_either_order() {
        for body_first in [true, false] {
            let (tx, cells) = blob_tx_without_blobs(1);
            let peer = PeerId::random();
            let mut unverified = UnverifiedBlobTx::default();
            if body_first {
                assert_eq!(unverified.body(peer, tx.clone(), usize::MAX), Ok(()));
                let sidecar = tx.blob_sidecar().unwrap().sidecar().size();
                assert_eq!(unverified.bytes(), tx.size() + sidecar);
            }
            let data = cells.get_cells(DATA_COLUMNS).unwrap();
            assert_eq!(unverified.cells(DATA_COLUMNS, data, usize::MAX), Ok(()));
            if !body_first {
                assert!(!unverified.is_ready(DATA_COLUMNS));
                assert_eq!(unverified.body(peer, tx, usize::MAX), Ok(()));
            }
            assert!(unverified.is_ready(DATA_COLUMNS));
            let (sender, tx) = unverified.verify().unwrap();
            assert_eq!(sender, peer);
            assert_eq!(tx.blob_cell_availability().unwrap().get(), DATA_COLUMNS);
        }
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
        assert_eq!(unverified.bytes(), 0);
    }

    #[test]
    fn only_the_first_body_is_kept() {
        let (tx, _) = blob_tx_without_blobs(1);
        let (first, second) = (PeerId::random(), PeerId::random());
        let mut unverified = UnverifiedBlobTx::default();
        assert_eq!(unverified.body(first, tx.clone(), usize::MAX), Ok(()));
        let bytes = unverified.bytes();
        assert_eq!(unverified.body(second, tx, usize::MAX), Err(StoreError::Duplicate));
        assert_eq!(unverified.bytes(), bytes);
    }

    #[test]
    fn overlapping_cells_are_redundant() {
        let (_, cells) = blob_tx_without_blobs(1);
        let mask = BlobCellMask::from_bits(1);
        let mut unverified = UnverifiedBlobTx::<EthPooledTransaction>::default();
        assert_eq!(unverified.cells(mask, cells.get_cells(mask).unwrap(), usize::MAX), Ok(()));
        let bytes = unverified.bytes();
        assert_eq!(
            unverified.cells(mask, cells.get_cells(mask).unwrap(), usize::MAX),
            Err(StoreError::Duplicate)
        );
        assert_eq!(unverified.bytes(), bytes);
    }

    #[test]
    fn cells_for_too_many_blobs_are_malformed() {
        let mask = BlobCellMask::from_bits(1);
        let oversized = vec![Cell::ZERO; MAX_BLOBS_PER_TX_FUSAKA as usize + 1];
        let mut unverified = UnverifiedBlobTx::<EthPooledTransaction>::default();
        assert_eq!(unverified.cells(mask, oversized, usize::MAX), Err(StoreError::Invalid));
        assert_eq!(unverified.columns(), BlobCellMask::default());
    }

    #[test]
    fn cells_for_another_blob_count_are_malformed() {
        let (tx, cells) = blob_tx_without_blobs(2);
        let (_, single) = blob_tx_without_blobs(1);
        let mask = BlobCellMask::from_bits(1);
        let mut unverified = UnverifiedBlobTx::default();
        // Cells stored before the body are dropped once it shows the blob count differs.
        assert_eq!(unverified.cells(mask, single.get_cells(mask).unwrap(), usize::MAX), Ok(()));
        assert_eq!(unverified.body(PeerId::random(), tx, usize::MAX), Ok(()));
        assert_eq!(unverified.columns(), BlobCellMask::default());
        // Cells received after the body are checked against it.
        assert_eq!(
            unverified.cells(mask, single.get_cells(mask).unwrap(), usize::MAX),
            Err(StoreError::Invalid)
        );
        assert_eq!(unverified.cells(mask, cells.get_cells(mask).unwrap(), usize::MAX), Ok(()));
    }

    #[test]
    fn parts_larger_than_the_room_are_not_stored() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let mask = BlobCellMask::from_bits(1);
        let mut unverified = UnverifiedBlobTx::default();
        assert_eq!(unverified.body(PeerId::random(), tx, 0), Err(StoreError::NoRoom));
        assert_eq!(
            unverified.cells(mask, cells.get_cells(mask).unwrap(), 0),
            Err(StoreError::NoRoom)
        );
        assert_eq!(unverified.bytes(), 0);

        // Cells that fit by their count are stored, even with the spare capacity decoding leaves.
        let size = cells.get_cells(mask).unwrap().len() * size_of::<Cell>();
        let mut decoded = Vec::with_capacity(2 * size / size_of::<Cell>());
        decoded.extend(cells.get_cells(mask).unwrap());
        assert_eq!(unverified.cells(mask, decoded, size), Ok(()));
        assert_eq!(unverified.bytes(), size);
        assert!(unverified.verify().is_none());
    }
}
