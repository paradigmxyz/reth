//! Helpers for blob stores that hold [`BlobTransactionCellSidecar`]s, which keep only some of
//! each blob's cells.

use super::BlobStoreError;
use alloy_eips::{
    eip4844::BlobCellsAndProofsV1,
    eip7594::{BlobCellMask, BlobTransactionCellSidecar, BlobTransactionSidecarEip7594, Cell},
};
use alloy_primitives::{map::B256Set, B256};

#[cfg(feature = "c-kzg")]
use alloy_eips::{
    eip4844::{
        env_settings::{EnvKzgSettings, KzgSettings},
        BlobTransactionValidationError,
    },
    eip7594::{blob_from_data_cells, BlobCellRecoveryError},
};

/// Rebuilds the full sidecar from at least half of each blob's cells.
#[cfg(feature = "c-kzg")]
pub(crate) fn recover(
    cells: &BlobTransactionCellSidecar,
) -> Result<BlobTransactionSidecarEip7594, BlobStoreError> {
    cells.recover(EnvKzgSettings::Default.get()).map_err(|err| BlobStoreError::Other(Box::new(err)))
}

/// Rebuilding blobs needs KZG, so it always fails without it.
#[cfg(not(feature = "c-kzg"))]
pub(crate) fn recover(
    _cells: &BlobTransactionCellSidecar,
) -> Result<BlobTransactionSidecarEip7594, BlobStoreError> {
    Err(kzg_disabled())
}

/// Computes the cells of every blob of a full sidecar.
#[cfg(feature = "c-kzg")]
pub(crate) fn compute_cells(
    sidecar: &BlobTransactionSidecarEip7594,
) -> Result<Vec<Cell>, BlobStoreError> {
    sidecar.compute_cells().map_err(|err| BlobStoreError::Other(Box::new(err)))
}

/// Computing cells needs KZG, so it always fails without it.
#[cfg(not(feature = "c-kzg"))]
pub(crate) fn compute_cells(
    _sidecar: &BlobTransactionSidecarEip7594,
) -> Result<Vec<Cell>, BlobStoreError> {
    Err(kzg_disabled())
}

/// Returns the cells at `mask` of every blob of a full sidecar listed in `versioned_hashes`, with
/// its index there.
#[cfg(feature = "c-kzg")]
pub(crate) fn match_versioned_hashes_cells<'a>(
    sidecar: &'a BlobTransactionSidecarEip7594,
    versioned_hashes: &'a [B256],
    mask: BlobCellMask,
) -> Result<impl Iterator<Item = (usize, BlobCellsAndProofsV1)> + 'a, BlobStoreError> {
    sidecar
        .match_versioned_hashes_cells(versioned_hashes, mask)
        .map_err(|err| BlobStoreError::Other(Box::new(err)))
}

/// Computing cells needs KZG, so it always fails without it.
#[cfg(not(feature = "c-kzg"))]
pub(crate) fn match_versioned_hashes_cells<'a>(
    _sidecar: &'a BlobTransactionSidecarEip7594,
    _versioned_hashes: &'a [B256],
    _mask: BlobCellMask,
) -> Result<impl Iterator<Item = (usize, BlobCellsAndProofsV1)> + 'a, BlobStoreError> {
    Err::<core::iter::Empty<_>, _>(kzg_disabled())
}

#[cfg(not(feature = "c-kzg"))]
fn kzg_disabled() -> BlobStoreError {
    BlobStoreError::Other("KZG support is disabled".into())
}

// Fills the cells and proofs that `slot` lacks from `found`, since sidecars of different
// transactions may keep different cells of the same blob.
pub(crate) fn merge_cells(slot: &mut Option<BlobCellsAndProofsV1>, found: BlobCellsAndProofsV1) {
    let Some(slot) = slot else {
        *slot = Some(found);
        return
    };
    let cells = slot.blob_cells.iter_mut().zip(&mut slot.proofs);
    for ((cell, proof), (found_cell, found_proof)) in
        cells.zip(found.blob_cells.into_iter().zip(found.proofs))
    {
        if cell.is_none() {
            *cell = found_cell;
            *proof = found_proof;
        }
    }
}

// Returns the requested versioned hashes not found yet.
pub(crate) fn missing_hashes<T>(versioned_hashes: &[B256], result: &[Option<T>]) -> B256Set {
    versioned_hashes
        .iter()
        .zip(result)
        .filter_map(|(hash, found)| found.is_none().then_some(*hash))
        .collect()
}

// Rebuilds the blobs and returns them with the sidecar's commitments and proofs, which must then
// be validated like any full sidecar. Joins the data columns when kept, else recovers the blobs.
#[cfg(feature = "c-kzg")]
pub(crate) fn to_full_sidecar(
    cells: &BlobTransactionCellSidecar,
    settings: &KzgSettings,
) -> Result<BlobTransactionSidecarEip7594, BlobTransactionValidationError> {
    let blobs = if BlobCellMask::DATA_COLUMNS.is_subset_of(cells.mask()) {
        // Every blob keeps at least the data columns, so joining them always succeeds.
        cells.cells().chunks_exact(cells.mask().count()).filter_map(blob_from_data_cells).collect()
    } else {
        match cells.recover(settings) {
            Ok(sidecar) => sidecar.blobs,
            Err(BlobCellRecoveryError::Kzg(err)) => return Err(err.into()),
            // The rebuilt blobs don't match their commitments.
            Err(_) => return Err(BlobTransactionValidationError::InvalidProof),
        }
    };
    Ok(BlobTransactionSidecarEip7594::new(
        blobs,
        cells.commitments().to_vec(),
        cells.proofs().to_vec(),
    ))
}

// Adds the columns of `added` that `stored` lacks, both cells of the same transaction. Returns
// `None` if they belong to other blobs, were checked against other proofs, or bring no new column.
pub(crate) fn add_columns(
    stored: &BlobTransactionCellSidecar,
    added: &BlobTransactionCellSidecar,
) -> Option<BlobTransactionCellSidecar> {
    let (kept, new) = (stored.mask(), added.mask().difference(stored.mask()));
    if new.count() == 0 ||
        stored.commitments() != added.commitments() ||
        stored.proofs() != added.proofs()
    {
        return None
    }
    let columns = kept.union(new);
    let new_cells = added.matching_cells(new)?;
    let blobs = stored.commitments().len();
    let mut cells = Vec::with_capacity(blobs * columns.count());
    for blob in 0..blobs {
        let mut old = stored.cells().get(blob * kept.count()..)?.iter();
        let mut new = new_cells.get(blob * new.count()..)?.iter();
        for column in columns.selected_indices() {
            cells.push(*if kept.contains(column) { old.next() } else { new.next() }?);
        }
    }
    BlobTransactionCellSidecar::new(
        stored.commitments().to_vec(),
        stored.proofs().to_vec(),
        cells,
        columns,
    )
}

#[cfg(all(test, feature = "c-kzg"))]
pub(crate) mod tests {
    use alloy_eips::{
        eip4844::{env_settings::EnvKzgSettings, Blob},
        eip7594::{BlobCellMask, BlobTransactionCellSidecar, BlobTransactionSidecarEip7594},
    };
    use std::sync::OnceLock;

    // A full sidecar with two different blobs, and all of its cells.
    pub(crate) fn fixture() -> &'static (BlobTransactionSidecarEip7594, BlobTransactionCellSidecar)
    {
        static FIXTURE: OnceLock<(BlobTransactionSidecarEip7594, BlobTransactionCellSidecar)> =
            OnceLock::new();
        FIXTURE.get_or_init(|| {
            let mut second = Blob::default();
            second[31] = 1;
            let full = BlobTransactionSidecarEip7594::try_from_blobs(vec![Blob::default(), second])
                .unwrap();
            let cells =
                BlobTransactionCellSidecar::try_from_sidecar(&full, EnvKzgSettings::Default.get())
                    .unwrap();
            (full, cells)
        })
    }

    // Keeps only the cells at `mask`.
    pub(crate) fn subset(mask: BlobCellMask) -> BlobTransactionCellSidecar {
        let (_, all) = fixture();
        BlobTransactionCellSidecar::new(
            all.commitments().to_vec(),
            all.proofs().to_vec(),
            all.matching_cells(mask).unwrap(),
            mask,
        )
        .unwrap()
    }
}
