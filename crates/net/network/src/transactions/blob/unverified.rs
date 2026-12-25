//! Collects the body and separately fetched cells of an eth/72 blob transaction until they can
//! be verified.

use super::error::StoreError;
use alloy_eips::{
    eip4844::{
        c_kzg::{self, CkzgError},
        env_settings::KzgSettings,
        BlobTransactionValidationError, BYTES_PER_COMMITMENT, BYTES_PER_PROOF,
    },
    eip7594::{
        BlobCellMask, BlobTransactionSidecarEip7594, Cell, BYTES_PER_CELL, CELLS_PER_EXT_BLOB,
        MAX_BLOBS_PER_TX_FUSAKA,
    },
};
use alloy_rlp::Encodable;
use reth_network_peers::PeerId;
use reth_transaction_pool::{
    blobstore::{BlobTransactionCellSidecar, PooledBlobSidecar},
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
    // Bytes of the body and of its data columns' cells, charged when the body is stored.
    bytes: usize,
}

impl<T> Default for UnverifiedBlobTx<T> {
    fn default() -> Self {
        Self { body: None, replies: Vec::new(), mask: BlobCellMask::default(), bytes: 0 }
    }
}

impl<T: PoolTransaction> UnverifiedBlobTx<T> {
    /// Returns the bytes charged for the body and its data columns' cells, or 0 before the body.
    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }

    /// Returns the peer that sent the stored body, or `None` before the body arrives.
    pub(super) fn sender(&self) -> Option<PeerId> {
        self.body.as_ref().map(|(peer, _)| *peer)
    }

    /// Returns the columns stored.
    pub(super) const fn columns(&self) -> BlobCellMask {
        self.mask
    }

    /// Returns the columns of the replies that lie entirely within `keep`.
    pub(super) fn columns_within(&self, keep: BlobCellMask) -> BlobCellMask {
        self.replies
            .iter()
            .filter(|reply| reply.mask.is_subset_of(keep))
            .fold(BlobCellMask::default(), |mask, reply| mask.union(reply.mask))
    }

    /// Drops the replies with columns outside `keep`, so those columns can be asked again.
    pub(super) fn retain(&mut self, keep: BlobCellMask) {
        self.replies.retain(|reply| reply.mask.is_subset_of(keep));
        self.mask = self.columns_within(keep);
    }

    /// Returns the blob count of the stored body, or `None` before the body arrives.
    pub(super) fn blobs(&self) -> Option<usize> {
        self.body.as_ref().and_then(|(_, tx)| tx.blob_versioned_hashes()).map(<[_]>::len)
    }

    /// Returns whether the body and every column in `target` are stored.
    pub(super) const fn is_ready(&self, target: BlobCellMask) -> bool {
        self.body.is_some() && target.count() > 0 && target.is_subset_of(self.mask)
    }

    /// Stores the body of `tx` sent by `peer` if it and its data columns' cells fit in `room`
    /// bytes and its input in `max_input_bytes`, keeping the first body. Returns the bytes charged.
    pub(super) fn body(
        &mut self,
        peer: PeerId,
        tx: T,
        room: usize,
        max_input_bytes: usize,
    ) -> Result<usize, StoreError> {
        let Some(sidecar) = tx.blob_sidecar() else { return Err(StoreError::Unsupported) };
        let Some(sidecar) = sidecar.as_eip7594() else { return Err(StoreError::Invalid) };
        let Some(hashes) = tx.blob_versioned_hashes() else { return Err(StoreError::Invalid) };
        // Cells can't cover more blobs than a transaction carries, so such a body never finishes.
        if !sidecar.blobs.is_empty() ||
            hashes.is_empty() ||
            hashes.len() > MAX_BLOBS_PER_TX_FUSAKA as usize
        {
            return Err(StoreError::Invalid)
        }
        // Charging the cells up front means a stored body can always get them. The sidecar is
        // charged by blob count, so a padded mismatched one can't inflate the room its retry needs.
        let size = tx.size() +
            hashes.len() *
                (BYTES_PER_COMMITMENT +
                    CELLS_PER_EXT_BLOB * BYTES_PER_PROOF +
                    BlobCellMask::DATA_COLUMNS.count() * BYTES_PER_CELL);
        // The commitments are bound to the transaction hash through the versioned hashes, while
        // the proofs are only checked against the cells.
        if sidecar.cell_proofs.len() != hashes.len() * CELLS_PER_EXT_BLOB ||
            !sidecar.versioned_hashes().eq(hashes.iter().copied())
        {
            return Err(StoreError::Mismatched(size))
        }
        // The pool refuses larger blob transactions, measured as it does, so such a body would only
        // take room. It isn't malformed, since another pool can be set to accept it.
        let input = tx.input().len().saturating_add(
            tx.access_list().map(|access_list| access_list.length()).unwrap_or_default(),
        );
        if input > max_input_bytes {
            return Err(StoreError::TooLarge)
        }
        if self.body.is_some() {
            return Err(StoreError::Duplicate)
        }
        if size > room {
            return Err(StoreError::NoRoom(size))
        }
        self.body = Some((peer, tx));
        self.bytes = size;
        Ok(size)
    }

    /// Stores the `cells` at the columns in `mask`, which must match the stored body.
    ///
    /// Cells overlapping stored columns are duplicates, which only a stale reply can be since
    /// requests ask for missing columns.
    pub(super) fn cells(
        &mut self,
        peer: PeerId,
        mask: BlobCellMask,
        mut cells: Vec<Cell>,
    ) -> Result<(), StoreError> {
        let Some(blobs) = self.blobs() else { return Err(StoreError::Invalid) };
        if mask.count() == 0 || cells.len() != mask.count() * blobs {
            return Err(StoreError::Invalid)
        }
        if self.mask.intersection(mask).count() > 0 {
            return Err(StoreError::Duplicate)
        }
        // Decoding can leave spare capacity beyond the cells the body was charged for.
        cells.shrink_to_fit();
        self.mask = self.mask.union(mask);
        self.replies.push(CellReply { peer, mask, cells });
        Ok(())
    }

    /// Checks the cells against the body's commitments and proofs with `settings`, and attaches
    /// those at the `keep` columns to it.
    ///
    /// Returns the body's sender and the transaction, or on failure the body's sender if its own
    /// cells fail. This runs KZG checks, so it must run off the async threads.
    pub(super) fn verify(
        mut self,
        keep: BlobCellMask,
        settings: &KzgSettings,
    ) -> Result<(PeerId, T), Option<PeerId>> {
        let Some((peer, mut transaction)) = self.body.take() else { return Err(None) };
        let invalid = match self.checked_sidecar(&transaction, keep, settings) {
            Ok(sidecar) => {
                if transaction.set_blob_sidecar(PooledBlobSidecar::from_cells(sidecar)) {
                    return Ok((peer, transaction))
                }
                false
            }
            Err(invalid) => invalid,
        };
        // If the body's sender sent every cell, the check above was of its own cells.
        let invalid = if self.replies.iter().all(|reply| reply.peer == peer) {
            invalid
        } else {
            self.sent_invalid_cells(peer, &transaction, settings)
        };
        Err(invalid.then_some(peer))
    }

    // Checks all cells at once, returning those at the `keep` columns, or on failure whether the
    // cells were at fault.
    fn checked_sidecar(
        &self,
        transaction: &T,
        keep: BlobCellMask,
        settings: &KzgSettings,
    ) -> Result<BlobTransactionCellSidecar, bool> {
        // `body` only stores bodies with an EIP-7594 sidecar.
        let metadata = transaction.blob_sidecar().and_then(|sidecar| sidecar.as_eip7594());
        let (Some(metadata), Some(hashes)) = (metadata, transaction.blob_versioned_hashes()) else {
            return Err(false)
        };
        let sidecar = self.merged(metadata, None).ok_or(false)?;
        sidecar.validate(hashes, settings).map_err(|err| is_peer_fault(Err(err)))?;
        // A sample drops its random columns once checked, so they're never announced.
        let sidecar = if keep == self.mask {
            sidecar
        } else {
            BlobTransactionCellSidecar::new(
                metadata.commitments.clone(),
                metadata.cell_proofs.clone(),
                sidecar.matching_cells(keep).ok_or(false)?,
                keep,
            )
            .ok_or(false)?
        };
        Ok(sidecar)
    }

    // Merges the cells of `peer`'s replies, or of all replies, into one sidecar. Cells are laid
    // out blob by blob, and each column has one reply, see `cells`.
    fn merged(
        &self,
        metadata: &BlobTransactionSidecarEip7594,
        peer: Option<PeerId>,
    ) -> Option<BlobTransactionCellSidecar> {
        let replies =
            || self.replies.iter().filter(move |reply| peer.is_none_or(|p| reply.peer == p));
        let mask = replies().fold(BlobCellMask::default(), |mask, reply| mask.union(reply.mask));
        let mut cells = Vec::with_capacity(metadata.commitments.len() * mask.count());
        for blob in 0..metadata.commitments.len() {
            for column in mask.selected_indices() {
                let reply = replies().find(|reply| reply.mask.contains(column))?;
                let position = reply.mask.selected_indices().position(|index| index == column)?;
                cells.push(*reply.cells.get(blob * reply.mask.count() + position)?);
            }
        }
        BlobTransactionCellSidecar::new(
            metadata.commitments.clone(),
            metadata.cell_proofs.clone(),
            cells,
            mask,
        )
    }

    // Whether cells `peer` sent fail against its own body, checked in one batch as a peer can
    // split them over many replies. Cells from other peers may only fail because of the body's
    // proofs, so their senders aren't certainly at fault.
    fn sent_invalid_cells(&self, peer: PeerId, transaction: &T, settings: &KzgSettings) -> bool {
        let Some(metadata) = transaction.blob_sidecar().and_then(|sidecar| sidecar.as_eip7594())
        else {
            return false
        };
        let Some(hashes) = transaction.blob_versioned_hashes() else { return false };
        self.replies.iter().any(|reply| reply.peer == peer) &&
            self.merged(metadata, Some(peer))
                .is_some_and(|sidecar| is_peer_fault(sidecar.validate(hashes, settings)))
    }
}

// Returns whether a check failed because of the data checked, not of the KZG library itself.
fn is_peer_fault(result: Result<(), BlobTransactionValidationError>) -> bool {
    !matches!(
        result,
        Ok(()) |
            Err(BlobTransactionValidationError::KZGError(c_kzg::Error::CError(
                CkzgError::C_KZG_MALLOC | CkzgError::C_KZG_ERROR
            )))
    )
}

// The cells of one `Cells` reply, for every blob at the columns in `mask`.
#[derive(Debug)]
struct CellReply {
    peer: PeerId,
    mask: BlobCellMask,
    cells: Vec<Cell>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::{
        eip4844::{env_settings::EnvKzgSettings, Blob},
        eip7594::{BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant},
    };
    use reth_transaction_pool::{
        test_utils::{
            blob_tx_without_blobs, blob_tx_without_blobs_with_settings, custom_kzg_settings,
        },
        EthPooledTransaction,
    };

    #[reth_concurrency::test]
    fn body_and_cells_are_verified() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let peer = PeerId::random();
        let mut unverified = UnverifiedBlobTx::default();
        unverified.body(peer, tx, usize::MAX, usize::MAX).unwrap();
        assert!(!unverified.is_ready(BlobCellMask::DATA_COLUMNS));
        let data = cells.matching_cells(BlobCellMask::DATA_COLUMNS).unwrap();
        assert_eq!(unverified.cells(PeerId::random(), BlobCellMask::DATA_COLUMNS, data), Ok(()));
        assert!(unverified.is_ready(BlobCellMask::DATA_COLUMNS));
        let (sender, tx) =
            unverified.verify(BlobCellMask::DATA_COLUMNS, EnvKzgSettings::Default.get()).unwrap();
        assert_eq!(sender, peer);
        assert_eq!(tx.blob_cell_availability().unwrap().get(), BlobCellMask::DATA_COLUMNS);
    }

    #[reth_concurrency::test]
    fn dropped_columns_are_still_checked() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let (kept, dropped) = (BlobCellMask::from_bits(0b0011), BlobCellMask::from_bits(0b0100));
        let body_sender = PeerId::random();
        let verify = |sender, dropped_cells| {
            let mut unverified = UnverifiedBlobTx::default();
            unverified.body(body_sender, tx.clone(), usize::MAX, usize::MAX).unwrap();
            unverified.cells(body_sender, kept, cells.matching_cells(kept).unwrap()).unwrap();
            unverified.cells(sender, dropped, dropped_cells).unwrap();
            unverified.verify(kept, EnvKzgSettings::Default.get())
        };
        let (_, sampled) =
            verify(PeerId::random(), cells.matching_cells(dropped).unwrap()).unwrap();
        assert_eq!(sampled.blob_cell_availability().unwrap().get(), kept);
        // The body's sender is at fault for its own invalid cells, while another peer's may fail
        // because of the body's proofs.
        let invalid = vec![Cell::repeat_byte(1)];
        assert_eq!(verify(body_sender, invalid.clone()).unwrap_err(), Some(body_sender));
        assert_eq!(verify(PeerId::random(), invalid.clone()).unwrap_err(), None);
        // Among other peers' valid cells, the body's sender is at fault for its own.
        let mut unverified = UnverifiedBlobTx::default();
        unverified.body(body_sender, tx.clone(), usize::MAX, usize::MAX).unwrap();
        unverified.cells(body_sender, kept, vec![Cell::repeat_byte(1); 2]).unwrap();
        unverified
            .cells(PeerId::random(), dropped, cells.matching_cells(dropped).unwrap())
            .unwrap();
        assert_eq!(
            unverified.verify(kept, EnvKzgSettings::Default.get()).unwrap_err(),
            Some(body_sender)
        );
        // A body's sender that sent no cells isn't at fault for another peer's.
        let mut unverified = UnverifiedBlobTx::default();
        unverified.body(body_sender, tx, usize::MAX, usize::MAX).unwrap();
        unverified.cells(PeerId::random(), kept, cells.matching_cells(kept).unwrap()).unwrap();
        unverified.cells(PeerId::random(), dropped, invalid).unwrap();
        assert_eq!(unverified.verify(kept, EnvKzgSettings::Default.get()).unwrap_err(), None);
    }

    #[test]
    fn local_kzg_failures_are_not_the_peers_fault() {
        let local = |ret| Err(BlobTransactionValidationError::KZGError(c_kzg::Error::CError(ret)));
        assert!(!is_peer_fault(Ok(())));
        assert!(!is_peer_fault(local(CkzgError::C_KZG_MALLOC)));
        assert!(!is_peer_fault(local(CkzgError::C_KZG_ERROR)));
        assert!(is_peer_fault(local(CkzgError::C_KZG_BADARGS)));
        assert!(is_peer_fault(Err(BlobTransactionValidationError::InvalidProof)));
    }

    #[reth_concurrency::test]
    fn cells_of_several_blobs_from_several_replies_are_merged() {
        let (tx, cells) = blob_tx_without_blobs(3);
        let mut unverified = UnverifiedBlobTx::default();
        unverified.body(PeerId::random(), tx, usize::MAX, usize::MAX).unwrap();
        let (low, high) = (BlobCellMask::from_bits(0b0011), BlobCellMask::from_bits(0b1100));
        assert_eq!(
            unverified.cells(PeerId::random(), high, cells.matching_cells(high).unwrap()),
            Ok(())
        );
        assert_eq!(
            unverified.cells(PeerId::random(), low, cells.matching_cells(low).unwrap()),
            Ok(())
        );
        let both = BlobCellMask::from_bits(0b1111);
        assert!(unverified.is_ready(both));
        let (_, tx) = unverified.verify(low, EnvKzgSettings::Default.get()).unwrap();
        let sidecar = tx.blob_sidecar().and_then(PooledBlobSidecar::cells).unwrap();
        assert_eq!(sidecar.cells(), cells.matching_cells(low).unwrap());
        assert_eq!(tx.blob_cell_availability().unwrap().get(), low);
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
            unverified.body(PeerId::random(), with_blobs, usize::MAX, usize::MAX),
            Err(StoreError::Invalid)
        );
        // Commitments must match the versioned hashes, and the error holds what a valid body needs.
        let charged = UnverifiedBlobTx::default()
            .body(PeerId::random(), tx.clone(), usize::MAX, usize::MAX)
            .unwrap();
        // Extra proofs pad the body, but its retry is charged what a valid body needs.
        let mut extra_proofs = tx.clone();
        let mut sidecar = cells.without_blobs();
        sidecar.cell_proofs.extend_from_within(..);
        assert!(extra_proofs.set_blob_sidecar(PooledBlobSidecar::from(
            BlobTransactionSidecarVariant::Eip7594(sidecar)
        )));
        assert_eq!(
            unverified.body(PeerId::random(), extra_proofs, usize::MAX, usize::MAX),
            Err(StoreError::Mismatched(charged))
        );
        let mut wrong_commitment = tx;
        let mut sidecar = cells.without_blobs();
        sidecar.commitments[0] = Default::default();
        assert!(wrong_commitment.set_blob_sidecar(PooledBlobSidecar::from(
            BlobTransactionSidecarVariant::Eip7594(sidecar)
        )));
        assert_eq!(
            unverified.body(PeerId::random(), wrong_commitment, usize::MAX, usize::MAX),
            Err(StoreError::Mismatched(charged))
        );
        // A body with more blobs than a transaction can carry.
        let (too_many, _) = blob_tx_without_blobs(MAX_BLOBS_PER_TX_FUSAKA as u8 + 1);
        assert_eq!(
            unverified.body(PeerId::random(), too_many, usize::MAX, usize::MAX),
            Err(StoreError::Invalid)
        );
        assert_eq!(unverified.blobs(), None);
    }

    #[test]
    fn only_the_first_body_is_kept() {
        let (tx, _) = blob_tx_without_blobs(1);
        let (first, second) = (PeerId::random(), PeerId::random());
        let mut unverified = UnverifiedBlobTx::default();
        unverified.body(first, tx.clone(), usize::MAX, usize::MAX).unwrap();
        assert_eq!(unverified.body(second, tx, usize::MAX, usize::MAX), Err(StoreError::Duplicate));
        assert_eq!(unverified.body.unwrap().0, first);
    }

    #[test]
    fn overlapping_cells_are_redundant() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let mask = BlobCellMask::from_bits(1);
        let mut unverified = UnverifiedBlobTx::default();
        unverified.body(PeerId::random(), tx, usize::MAX, usize::MAX).unwrap();
        assert_eq!(
            unverified.cells(PeerId::random(), mask, cells.matching_cells(mask).unwrap()),
            Ok(())
        );
        assert_eq!(
            unverified.cells(PeerId::random(), mask, cells.matching_cells(mask).unwrap()),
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
            unverified.cells(PeerId::random(), mask, cells.matching_cells(mask).unwrap()),
            Err(StoreError::Invalid)
        );
        unverified.body(PeerId::random(), tx, usize::MAX, usize::MAX).unwrap();
        assert_eq!(
            unverified.cells(PeerId::random(), mask, single.matching_cells(mask).unwrap()),
            Err(StoreError::Invalid)
        );
        assert_eq!(
            unverified.cells(PeerId::random(), mask, cells.matching_cells(mask).unwrap()),
            Ok(())
        );
        assert_eq!(unverified.columns(), mask);
    }

    #[test]
    fn counts_the_bytes_of_the_body_and_its_cells() {
        let (tx, cells) = blob_tx_without_blobs(1);
        let mut unverified = UnverifiedBlobTx::default();
        // The body is charged with its data columns' cells up front, so it needs room for both.
        let size = UnverifiedBlobTx::default()
            .body(PeerId::random(), tx.clone(), usize::MAX, usize::MAX)
            .unwrap();
        assert!(size > BlobCellMask::DATA_COLUMNS.count() * BYTES_PER_CELL);
        assert_eq!(
            unverified.body(PeerId::random(), tx.clone(), size - 1, usize::MAX),
            Err(StoreError::NoRoom(size))
        );
        assert_eq!(unverified.bytes(), 0);
        assert_eq!(unverified.body(PeerId::random(), tx, size, usize::MAX), Ok(size));
        let mut data = cells.matching_cells(BlobCellMask::DATA_COLUMNS).unwrap();
        data.reserve(data.len());
        assert_eq!(unverified.cells(PeerId::random(), BlobCellMask::DATA_COLUMNS, data), Ok(()));
        assert_eq!(unverified.bytes(), size);
        // The stored reply holds no spare capacity.
        assert_eq!(unverified.replies[0].cells.capacity(), unverified.replies[0].cells.len());
    }

    #[reth_concurrency::test]
    fn peer_fault_is_checked_with_the_given_kzg_settings() {
        let settings = custom_kzg_settings();
        // Its proofs only pass `settings`, as the second blob isn't zero.
        let (tx, cells) = blob_tx_without_blobs_with_settings(2, 0, &settings);
        let (kept, dropped) = (BlobCellMask::from_bits(0b0011), BlobCellMask::from_bits(0b0100));
        let body_sender = PeerId::random();
        let mut unverified = UnverifiedBlobTx::default();
        unverified.body(body_sender, tx, usize::MAX, usize::MAX).unwrap();
        unverified.cells(body_sender, kept, cells.matching_cells(kept).unwrap()).unwrap();
        unverified.cells(PeerId::random(), dropped, vec![Cell::repeat_byte(1); 2]).unwrap();
        // The body's sender's own cells pass, so it isn't at fault for another peer's.
        assert_eq!(unverified.verify(kept, settings.get()).unwrap_err(), None);
    }
}
