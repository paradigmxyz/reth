//! The [EIP-8070](https://eips.ethereum.org/EIPS/eip-8070) role of an eth/72 blob transaction:
//! fetched in full, or sampled at the custody columns.

use super::fetcher::MAX_PROVIDERS_PER_TRANSACTION;
use alloy_eips::eip7594::BlobCellMask;
use rand::Rng;
use reth_transaction_pool::blobstore::DATA_COLUMNS;

/// Most custody columns sampled. Larger custody is fetched in full, so the target and an extra
/// column for a retry to each provider fit in the data columns the body is charged for.
const MAX_SAMPLED_CUSTODY: usize = DATA_COLUMNS.count() - 1 - MAX_PROVIDERS_PER_TRANSACTION;

/// Whether a transaction's cells are fetched in full or sampled, chosen when it's first announced.
/// A sample that doesn't become available in time is fetched in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    /// Fetches the data columns, which hold the blobs.
    Provider,
    /// Fetches the `custody` columns and the `extra` one, which is checked and dropped. It starts
    /// once `available`, set when enough peers announced every column.
    Sampler { custody: BlobCellMask, extra: BlobCellMask, available: bool },
}

impl Role {
    /// Returns the columns to fetch.
    pub(super) const fn target(self) -> BlobCellMask {
        match self {
            Self::Provider => DATA_COLUMNS,
            Self::Sampler { custody, extra, .. } => custody.union(extra),
        }
    }

    /// Returns the columns kept once checked.
    pub(super) const fn keep(self) -> BlobCellMask {
        match self {
            Self::Provider => DATA_COLUMNS,
            Self::Sampler { custody, .. } => custody,
        }
    }

    /// Returns the columns that can be asked from a peer that announced `announced`. A sample's
    /// extra column is only asked from peers with every column, so it probes one, as EIP-8070 asks.
    pub(super) fn requestable(self, announced: BlobCellMask) -> BlobCellMask {
        match self {
            Self::Sampler { extra, .. } if announced != BlobCellMask::ALL => {
                announced.difference(extra)
            }
            _ => announced,
        }
    }

    /// Returns `requested` with a random column outside the custody and the `held` ones when a
    /// sample asks a peer that `announced` every column for custody cells alone, since EIP-8070
    /// wants one in each such request. None is added past the data columns the body was charged
    /// for.
    pub(super) fn with_extra(
        self,
        requested: BlobCellMask,
        announced: BlobCellMask,
        held: BlobCellMask,
        rng: &mut impl Rng,
    ) -> BlobCellMask {
        let Self::Sampler { custody, .. } = self else { return requested };
        if announced != BlobCellMask::ALL ||
            !requested.is_subset_of(custody) ||
            held.union(requested).count() >= DATA_COLUMNS.count()
        {
            return requested
        }
        let others = BlobCellMask::ALL.difference(custody.union(held));
        others
            .selected_indices()
            .nth(rng.random_range(0..others.count()))
            .map_or(requested, |extra| requested.union(BlobCellMask::from_bits(1 << extra)))
    }
}

/// Returns the role of a new transaction with the `custody` columns: a provider with
/// `fetch_probability` percent, or always with no custody or more than [`MAX_SAMPLED_CUSTODY`]
/// columns, and otherwise a sampler with one random extra column.
pub(super) fn fetch_role(custody: BlobCellMask, fetch_probability: u8, rng: &mut impl Rng) -> Role {
    if custody.count() == 0 ||
        custody.count() > MAX_SAMPLED_CUSTODY ||
        rng.random_range(0..100) < fetch_probability
    {
        return Role::Provider
    }
    let others = BlobCellMask::ALL.difference(custody);
    others.selected_indices().nth(rng.random_range(0..others.count())).map_or(
        Role::Provider,
        |extra| Role::Sampler {
            custody,
            extra: BlobCellMask::from_bits(1 << extra),
            available: false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transactions::constants::tx_manager::MIN_BLOB_FETCH_PROBABILITY;
    use rand::{rngs::StdRng, SeedableRng};

    #[test]
    fn samples_most_transactions_with_their_custody_and_one_other_column() {
        let mut rng = StdRng::seed_from_u64(1);
        // No custody, or too many columns to leave room for extra ones, fetches in full.
        for custody in [BlobCellMask::default(), BlobCellMask::ALL.first(MAX_SAMPLED_CUSTODY + 1)] {
            assert_eq!(fetch_role(custody, MIN_BLOB_FETCH_PROBABILITY, &mut rng), Role::Provider);
        }
        let largest = BlobCellMask::ALL.first(MAX_SAMPLED_CUSTODY);
        assert!(matches!(fetch_role(largest, 0, &mut rng), Role::Sampler { .. }));

        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let mut full = 0;
        for _ in 0..1000 {
            match fetch_role(custody, MIN_BLOB_FETCH_PROBABILITY, &mut rng) {
                Role::Provider => full += 1,
                Role::Sampler { custody: sampled, extra, available } => {
                    assert_eq!((sampled, extra.count(), available), (custody, 1, false));
                    assert!(!extra.is_subset_of(custody));
                }
            }
        }
        assert!((100..200).contains(&full), "{full} of 1000 fetched in full");
    }

    #[test]
    fn requests_to_peers_with_every_column_carry_an_extra_column() {
        let mut rng = StdRng::seed_from_u64(1);
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let role = Role::Sampler { custody, extra: BlobCellMask::from_bits(1), available: true };
        let (held, requested) =
            (BlobCellMask::from_bits(1 | 0b11 << 70), BlobCellMask::from_bits(0b11 << 72));
        // Custody cells alone asked from a peer with every column add one column not held.
        let added =
            role.with_extra(requested, BlobCellMask::ALL, held, &mut rng).difference(requested);
        assert_eq!(added.count(), 1);
        assert!(!added.is_subset_of(custody.union(held)));
        // Nothing is added for a peer without every column, or a request with the extra one.
        assert_eq!(role.with_extra(requested, custody, held, &mut rng), requested);
        let with_extra = requested.union(BlobCellMask::from_bits(1));
        assert_eq!(role.with_extra(with_extra, BlobCellMask::ALL, custody, &mut rng), with_extra);
        // Nor once they would exceed the data columns the body was charged for.
        let filled = BlobCellMask::ALL.first(DATA_COLUMNS.count() - requested.count());
        assert_eq!(role.with_extra(requested, BlobCellMask::ALL, filled, &mut rng), requested);
    }
}
