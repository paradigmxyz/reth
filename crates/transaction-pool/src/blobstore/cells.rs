//! Helpers for blob stores that hold [`BlobTransactionCellSidecar`]s, which keep only some of
//! each blob's cells.

use crate::blobstore::{BlobStoreError, DATA_COLUMNS};
use alloy_eips::{
    eip4844::{env_settings::KzgSettings, BlobCellsAndProofsV1, BlobTransactionValidationError},
    eip7594::{
        blob_from_data_cells, BlobCellMask, BlobCellRecoveryError, BlobTransactionCellSidecar,
        BlobTransactionSidecarEip7594, Cell, BYTES_PER_CELL, CELLS_PER_EXT_BLOB,
    },
};
use alloy_primitives::{map::B256Set, B256};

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
pub(crate) fn to_full_sidecar(
    cells: &BlobTransactionCellSidecar,
    settings: &KzgSettings,
) -> Result<BlobTransactionSidecarEip7594, BlobTransactionValidationError> {
    let blobs = if DATA_COLUMNS.is_subset_of(cells.mask()) {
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

// Matches `versioned_hashes` against a full sidecar and returns the cells and proofs at
// `cell_mask`. Data cells are copied from the blobs; any parity cell computes every cell.
pub(crate) fn match_full_sidecar_cells(
    sidecar: &BlobTransactionSidecarEip7594,
    versioned_hashes: &[B256],
    cell_mask: BlobCellMask,
) -> Result<Vec<(usize, BlobCellsAndProofsV1)>, BlobStoreError> {
    if !cell_mask.is_subset_of(DATA_COLUMNS) {
        return sidecar
            .match_versioned_hashes_cells(versioned_hashes, cell_mask)
            .map(Iterator::collect)
            .map_err(|err| BlobStoreError::Other(Box::new(err)))
    }
    let mut matches = Vec::new();
    for (blob_index, blob_hash) in sidecar.versioned_hashes().enumerate() {
        let proof_start = blob_index * CELLS_PER_EXT_BLOB;
        if let Some(blob) = sidecar.blobs.get(blob_index) &&
            let Some(proofs) =
                sidecar.cell_proofs.get(proof_start..proof_start + CELLS_PER_EXT_BLOB)
        {
            let data = blob.as_chunks::<BYTES_PER_CELL>().0;
            for (hash_idx, _) in
                versioned_hashes.iter().enumerate().filter(|(_, hash)| **hash == blob_hash)
            {
                let cells_and_proofs = BlobCellsAndProofsV1 {
                    blob_cells: cell_mask
                        .selected_indices()
                        .map(|index| Some(Cell::from(data[index])))
                        .collect(),
                    proofs: cell_mask.selected_indices().map(|index| Some(proofs[index])).collect(),
                };
                matches.push((hash_idx, cells_and_proofs));
            }
        }
    }
    Ok(matches)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_eips::eip4844::{env_settings::EnvKzgSettings, Blob};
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

    #[test]
    fn full_sidecar_cells_match_computed_cells() {
        let (full, _) = fixture();
        // Requests each blob twice, in reverse order, plus a hash the sidecar lacks.
        let mut hashes = full.versioned_hashes().collect::<Vec<_>>();
        hashes.reverse();
        hashes.extend(hashes.clone());
        hashes.push(B256::ZERO);

        for mask in [
            BlobCellMask::from_bits(0),
            DATA_COLUMNS,
            BlobCellMask::from_bits(0b1011),
            BlobCellMask::from_bits(0b1011 << 60),
            BlobCellMask::ALL,
        ] {
            let expected =
                full.match_versioned_hashes_cells(&hashes, mask).unwrap().collect::<Vec<_>>();
            assert_eq!(match_full_sidecar_cells(full, &hashes, mask).unwrap(), expected);
        }
    }
}
