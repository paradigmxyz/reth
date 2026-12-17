//! Shared archive wire types, checksums, codecs, and allocation instrumentation.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod alloc;
pub mod ans;
mod checksum;
pub mod fuse;
pub mod lz4;
pub mod mphf;
mod pool;
pub mod posting;
mod prng;
mod wire;

pub use alloc::{AlignedBuf, AllocGuard, AllocStats, CountingAllocator};
pub use checksum::{
    crc32c, crc32c_update, fast_hash_addr, fast_hash_b256, fast_hash_slot, fast_hash64,
    keyed_hash64,
};
pub use pool::WorkerPool;
pub use prng::Prng;

pub const SECTOR_SIZE: usize = 512;
pub const PAGE_SIZE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Address(pub [u8; 20]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct B256(pub [u8; 32]);

pub type BlockNumber = u64;
pub type TxNumber = u64;
pub type EpochId = u32;

/// Stable on-disk discriminants. Do not renumber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum SegmentKind {
    Headers = 0,
    Transactions = 1,
    Receipts = 2,
    TransactionSenders = 3,
    AccountChangeSets = 4,
    StorageChangeSets = 5,
    BlockAccessLists = 6,
}

impl SegmentKind {
    pub const ALL: [Self; 7] = [
        Self::Headers,
        Self::Transactions,
        Self::Receipts,
        Self::TransactionSenders,
        Self::AccountChangeSets,
        Self::StorageChangeSets,
        Self::BlockAccessLists,
    ];

    pub const fn from_u8(value: u8) -> Option<Self> {
        if (value as usize) < Self::ALL.len() {
            Some(Self::ALL[value as usize])
        } else {
            None
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Headers => "headers",
            Self::Transactions => "transactions",
            Self::Receipts => "receipts",
            Self::TransactionSenders => "transaction-senders",
            Self::AccountChangeSets => "account-change-sets",
            Self::StorageChangeSets => "storage-change-sets",
            Self::BlockAccessLists => "block-access-lists",
        }
    }

    pub const fn is_fixed_width(self) -> bool {
        matches!(self, Self::TransactionSenders)
    }

    pub const fn is_change_based(self) -> bool {
        matches!(self, Self::AccountChangeSets | Self::StorageChangeSets)
    }

    pub const fn is_tx_based(self) -> bool {
        matches!(
            self,
            Self::Transactions | Self::Receipts | Self::TransactionSenders
        )
    }

    pub const fn is_block_based(self) -> bool {
        matches!(self, Self::Headers | Self::BlockAccessLists)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryInfo {
    NotYetWritten,
    InChangeset(BlockNumber),
    InPlainState,
    MaybeInPlainState,
}

impl HistoryInfo {
    /// Resolve a lookup in an existing history shard, as in Reth's historical
    /// provider. Before the first retained write, pruning can hide an earlier
    /// value. A missing *shard* with pruning is MaybeInPlainState, handled by
    /// the caller, not by this function.
    pub const fn from_lookup(
        found_block: Option<u64>,
        is_before_first_write: bool,
        lowest_available: Option<BlockNumber>,
    ) -> Self {
        match (is_before_first_write, lowest_available, found_block) {
            (true, None, _) | (true, _, None) => Self::NotYetWritten,
            (_, _, Some(block)) => Self::InChangeset(block),
            (false, _, None) => Self::InPlainState,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Full {
        resource: &'static str,
        capacity: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Io { errno: i32, context: &'static str },
    Corrupt(&'static str),
    ChecksumMismatch { expected: u32, actual: u32 },
    InvalidInput(&'static str),
    InvalidConfig(&'static str),
    Refusal(Refusal),
    NotFound,
    Unsupported(&'static str),
}

pub type Result<T> = core::result::Result<T, Error>;

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        Self::Refusal(refusal)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_tags_and_row_keys() {
        for kind in SegmentKind::ALL {
            assert_eq!(SegmentKind::from_u8(kind as u8), Some(kind));
            assert_eq!(
                kind.is_tx_based() as u8
                    + kind.is_block_based() as u8
                    + kind.is_change_based() as u8,
                1
            );
        }
        assert_eq!(SegmentKind::from_u8(7), None);
        assert_eq!(SegmentKind::from_u8(255), None);
    }

    #[test]
    fn reth_existing_shard_lookup_truth_table() {
        use HistoryInfo::*;
        for boundary in [None, Some(0), Some(5), Some(10), Some(u64::MAX)] {
            assert_eq!(
                HistoryInfo::from_lookup(None, true, boundary),
                NotYetWritten
            );
            assert_eq!(
                HistoryInfo::from_lookup(None, false, boundary),
                InPlainState
            );
            assert_eq!(
                HistoryInfo::from_lookup(Some(10), false, boundary),
                InChangeset(10)
            );
            assert_eq!(
                HistoryInfo::from_lookup(Some(10), true, boundary),
                if boundary.is_some() {
                    InChangeset(10)
                } else {
                    NotYetWritten
                }
            );
        }
    }
}
