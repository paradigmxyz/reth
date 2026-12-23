//! Checks which columns of a sample's cells match its proofs.

use alloy_eips::{eip4844::env_settings::KzgSettings, eip7594::BlobCellMask};
use alloy_primitives::B256;
use reth_transaction_pool::blobstore::BlobTransactionCellSidecar;

// Checks the cells a peer sent for one sample.
pub(super) struct CellVerifier<'a> {
    // The peer's cells with the sample's stored proofs.
    received: BlobTransactionCellSidecar,
    versioned_hashes: Vec<B256>,
    settings: &'a KzgSettings,
    // Extra checks left to isolate failing columns.
    checks_left: usize,
}

impl<'a> CellVerifier<'a> {
    pub(super) fn new(
        received: BlobTransactionCellSidecar,
        settings: &'a KzgSettings,
        checks_left: usize,
    ) -> Self {
        let versioned_hashes = received.versioned_hashes().collect();
        Self { received, versioned_hashes, settings, checks_left }
    }

    pub(super) const fn checks_left(&self) -> usize {
        self.checks_left
    }

    // Returns the columns that pass the check, splitting failing groups while checks are left. A
    // wrong stored proof fails every peer's cells, so it must not keep the other columns out.
    pub(super) fn passing_columns(&mut self) -> BlobCellMask {
        let all = self.received.mask();
        if self.received.validate(&self.versioned_hashes, self.settings).is_ok() {
            return all
        }
        let mut passing = BlobCellMask::default();
        // Groups known to have a failing column.
        let mut failing = vec![all];
        while let Some(group) = failing.pop() {
            if group.count() == 1 {
                continue
            }
            let half = group.first(group.count() / 2);
            let rest = group.difference(half);
            let Some(half_passes) = self.passes(half) else { break };
            if half_passes {
                // So the other half has the failing column, and needs no check.
                passing = passing.union(half);
                failing.push(rest);
                continue
            }
            failing.push(half);
            let Some(rest_passes) = self.passes(rest) else { break };
            if rest_passes {
                passing = passing.union(rest);
            } else {
                failing.push(rest);
            }
        }
        passing
    }

    // Returns the cells at `columns`, or `None` if there are none.
    pub(super) fn cells_at(&self, columns: BlobCellMask) -> Option<BlobTransactionCellSidecar> {
        BlobTransactionCellSidecar::new(
            self.received.commitments().to_vec(),
            self.received.proofs().to_vec(),
            self.received.matching_cells(columns)?,
            columns,
        )
    }

    // Spends a check on `columns`. Returns `None` if none is left.
    fn passes(&mut self, columns: BlobCellMask) -> Option<bool> {
        self.checks_left = self.checks_left.checked_sub(1)?;
        let cells = self.cells_at(columns)?;
        Some(cells.validate(&self.versioned_hashes, self.settings).is_ok())
    }
}
