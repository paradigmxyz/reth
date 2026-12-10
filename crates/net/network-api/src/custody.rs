//! Shared blob cell custody state.

use alloy_eips::eip7594::BlobCellMask;
use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    Arc,
};

/// Shared blob cell custody bitmap for [EIP-8070] sparse blobpool sampling.
///
/// This stores the latest `custodyColumns` value received from
/// `engine_forkchoiceUpdatedV4`, or the data columns once [`Self::latch_data_columns`] is called,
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
        match self.inner.state.load(Ordering::Relaxed) {
            CELL_CUSTODY_NONE => BlobCellMask::default(),
            CELL_CUSTODY_FULL => BlobCellMask::ALL,
            CELL_CUSTODY_LATCHED => BlobCellMask::DATA_COLUMNS,
            _ => {
                let high = self.inner.high.load(Ordering::Relaxed) as u128;
                let low = self.inner.low.load(Ordering::Relaxed) as u128;
                BlobCellMask::from_bits((high << 64) | low)
            }
        }
    }

    /// Updates the blob cell custody bitmap, unless [`Self::latch_data_columns`] was called.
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
        // Swapped on the state alone, so a latch is never overwritten, whatever the order.
        let _ = self.inner.state.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            (current != CELL_CUSTODY_LATCHED).then_some(state)
        });
    }

    /// Sets the custody to the data columns for good, so later [`Self::set`] calls don't change it.
    /// Called once the consensus client asks the node to build a payload, as EIP-8070 has block
    /// builders fetch every blob transaction in full: the data columns hold the blobs, which peers
    /// serve without computing parity cells.
    pub fn latch_data_columns(&self) {
        self.inner.state.store(CELL_CUSTODY_LATCHED, Ordering::Relaxed);
    }
}

const CELL_CUSTODY_NONE: u8 = 0;
const CELL_CUSTODY_FULL: u8 = 1;
const CELL_CUSTODY_CUSTOM: u8 = 2;
const CELL_CUSTODY_LATCHED: u8 = 3;

#[derive(Debug, Default)]
struct CellCustodyInner {
    state: AtomicU8,
    high: AtomicU64,
    low: AtomicU64,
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
        custody.set(BlobCellMask::from_bits(0b1010));
        assert_eq!(custody.get(), BlobCellMask::DATA_COLUMNS);
    }
}
