//! Shared blob cell custody state.

use alloy_eips::eip7594::BlobCellMask;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
    Arc,
};

/// Shared blob cell custody bitmap for [EIP-8070] sparse blobpool sampling.
///
/// This stores the latest `custodyColumns` value received from
/// `engine_forkchoiceUpdatedV4`, with the data columns once [`Self::latch_data_columns`] is called,
/// so network components can align blob cell sampling with the consensus client's custody set. The
/// value is a lightweight hint for sampling decisions, not a consensus-critical guard.
///
/// [EIP-8070]: https://eips.ethereum.org/EIPS/eip-8070
#[derive(Debug, Clone, Default)]
pub struct CellCustody {
    inner: Arc<CellCustodyInner>,
}

impl CellCustody {
    /// Returns the currently configured blob cell custody bitmap.
    ///
    /// Reads are intentionally cheap and eventually consistent. Concurrent custom-to-custom
    /// updates may briefly expose an in-flight bitmap, which is acceptable because custody is only
    /// used to steer future sampling requests.
    pub fn get(&self) -> BlobCellMask {
        let custody = match self.inner.state.load(Ordering::Relaxed) {
            CELL_CUSTODY_NONE => BlobCellMask::default(),
            CELL_CUSTODY_FULL => BlobCellMask::ALL,
            _ => {
                let high = self.inner.high.load(Ordering::Relaxed) as u128;
                let low = self.inner.low.load(Ordering::Relaxed) as u128;
                BlobCellMask::from_bits((high << 64) | low)
            }
        };
        if self.inner.latched.load(Ordering::Relaxed) {
            return custody.union(BlobCellMask::DATA_COLUMNS)
        }
        custody
    }

    /// Updates the blob cell custody bitmap, which keeps the data columns once
    /// [`Self::latch_data_columns`] was called.
    pub fn set(&self, custody_columns: BlobCellMask) {
        let state = match custody_columns.bits() {
            0 => CELL_CUSTODY_NONE,
            u128::MAX => CELL_CUSTODY_FULL,
            custody_columns => {
                self.inner.high.store((custody_columns >> 64) as u64, Ordering::Relaxed);
                self.inner.low.store(custody_columns as u64, Ordering::Relaxed);
                CELL_CUSTODY_CUSTOM
            }
        };
        self.inner.state.store(state, Ordering::Relaxed);
    }

    /// Adds the data columns to the custody for good, whatever [`Self::set`] stores later.
    /// Called once the consensus client asks the node to build a payload, as EIP-8070 has block
    /// builders fetch every blob transaction in full: the data columns hold the blobs, which peers
    /// serve without computing parity cells.
    pub fn latch_data_columns(&self) {
        self.inner.latched.store(true, Ordering::Relaxed);
    }
}

const CELL_CUSTODY_NONE: u8 = 0;
const CELL_CUSTODY_FULL: u8 = 1;
const CELL_CUSTODY_CUSTOM: u8 = 2;

#[derive(Debug, Default)]
struct CellCustodyInner {
    state: AtomicU8,
    high: AtomicU64,
    low: AtomicU64,
    // Whether the data columns are added to the stored custody.
    latched: AtomicBool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_empty_full_and_partial_masks() {
        let custody = CellCustody::default();
        for mask in [BlobCellMask::from_bits(0b1010), BlobCellMask::ALL, BlobCellMask::default()] {
            custody.set(mask);
            assert_eq!(custody.get(), mask);
        }
    }

    #[test]
    fn latched_custody_keeps_the_data_columns() {
        let custody = CellCustody::default();
        custody.latch_data_columns();
        // A later parity column still counts, with the data columns kept.
        let parity = BlobCellMask::ALL.difference(BlobCellMask::DATA_COLUMNS).first(1);
        custody.set(parity);
        assert_eq!(custody.get(), parity.union(BlobCellMask::DATA_COLUMNS));
    }
}
