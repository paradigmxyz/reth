//! Shared blob cell custody state.

use alloy_eips::eip7594::BlobCellMask;
use std::sync::{
    atomic::{AtomicU64, AtomicU8, Ordering},
    Arc,
};

/// Shared blob cell custody bitmap for [EIP-8070] sparse blobpool sampling.
///
/// This stores the latest `custodyColumns` value received from
/// `engine_forkchoiceUpdatedV4`, so network components can align blob cell sampling with the
/// consensus client's custody set. The value is a lightweight hint for sampling decisions, not a
/// consensus-critical guard.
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
            _ => {
                let high = self.inner.high.load(Ordering::Relaxed) as u128;
                let low = self.inner.low.load(Ordering::Relaxed) as u128;
                BlobCellMask::from_bits((high << 64) | low)
            }
        }
    }

    /// Updates the blob cell custody bitmap.
    pub fn set(&self, custody_columns: BlobCellMask) {
        match custody_columns.bits() {
            0 => self.inner.state.store(CELL_CUSTODY_NONE, Ordering::Relaxed),
            u128::MAX => self.inner.state.store(CELL_CUSTODY_FULL, Ordering::Relaxed),
            custody_columns => {
                self.inner.high.store((custody_columns >> 64) as u64, Ordering::Relaxed);
                self.inner.low.store(custody_columns as u64, Ordering::Relaxed);
                self.inner.state.store(CELL_CUSTODY_CUSTOM, Ordering::Relaxed);
            }
        }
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
}
