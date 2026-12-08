//! The [EIP-8070](https://eips.ethereum.org/EIPS/eip-8070) role of an eth/72 blob transaction:
//! fetched in full, or sampled at the custody columns.

use super::fetcher::MAX_PROVIDERS_PER_TRANSACTION;
use alloy_eips::eip7594::BlobCellMask;
use rand::Rng;

// Most custody columns sampled, so a retry to each provider still fits an extra column in the
// data columns the body is charged for.
const MAX_SAMPLED_CUSTODY: usize =
    BlobCellMask::DATA_COLUMNS.count() - 1 - MAX_PROVIDERS_PER_TRANSACTION;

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
            Self::Provider => BlobCellMask::DATA_COLUMNS,
            Self::Sampler { custody, extra, .. } => custody.union(extra),
        }
    }

    /// Returns the columns kept once checked.
    pub(super) const fn keep(self) -> BlobCellMask {
        match self {
            Self::Provider => BlobCellMask::DATA_COLUMNS,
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

    /// Adds a random column outside the custody and `held` to a sample's custody-only request to a
    /// peer with every column, as EIP-8070 asks, unless it exceeds the charged data columns.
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
            held.union(requested).count() >= BlobCellMask::DATA_COLUMNS.count()
        {
            return requested
        }
        requested.union(random_free_column(custody.union(held), rng))
    }

    /// Returns the role once the custody gains the `gained` columns: a sample adds them to its own
    /// and redraws its extra column if they cover it. It's fetched in full past
    /// [`MAX_SAMPLED_CUSTODY`] columns, or once its target and the `held` columns no longer fit in
    /// the data columns the body is charged for. A provider, or a sample that gains no columns,
    /// stays as it is.
    pub(super) fn add_custody(
        self,
        gained: BlobCellMask,
        held: BlobCellMask,
        rng: &mut impl Rng,
    ) -> Self {
        let Self::Sampler { custody, extra, available } = self else { return self };
        if gained.is_subset_of(custody) {
            return self
        }
        let custody = custody.union(gained);
        if custody.count() > MAX_SAMPLED_CUSTODY {
            return Self::Provider
        }
        let extra =
            if extra.is_subset_of(custody) { random_free_column(custody, rng) } else { extra };
        // Leaves room for an extra column in flight, as `with_extra` does.
        if held.union(custody).union(extra).count() >= BlobCellMask::DATA_COLUMNS.count() {
            return Self::Provider
        }
        Self::Sampler { custody, extra, available }
    }
}

/// Returns a provider with `fetch_probability` percent, or for no custody or more than
/// [`MAX_SAMPLED_CUSTODY`] columns, and otherwise a sampler with one random extra column.
pub(super) fn fetch_role(custody: BlobCellMask, fetch_probability: u8, rng: &mut impl Rng) -> Role {
    if custody.count() == 0 ||
        custody.count() > MAX_SAMPLED_CUSTODY ||
        rng.random_range(0..100) < fetch_probability
    {
        return Role::Provider
    }
    Role::Sampler { custody, extra: random_free_column(custody, rng), available: false }
}

// Returns a random column outside `taken`. Callers bound `taken` by `MAX_SAMPLED_CUSTODY` custody
// columns and fewer than `BlobCellMask::DATA_COLUMNS` held ones, which leaves a column free.
fn random_free_column(taken: BlobCellMask, rng: &mut impl Rng) -> BlobCellMask {
    let others = BlobCellMask::ALL.difference(taken);
    let index = rng.random_range(0..others.count());
    others.first(index + 1).difference(others.first(index))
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
        let filled =
            BlobCellMask::ALL.first(BlobCellMask::DATA_COLUMNS.count() - requested.count());
        assert_eq!(role.with_extra(requested, BlobCellMask::ALL, filled, &mut rng), requested);
    }

    #[test]
    fn samples_add_new_custody_columns() {
        let mut rng = StdRng::seed_from_u64(1);
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        let role = Role::Sampler { custody, extra: BlobCellMask::from_bits(1), available: true };
        // New columns join the sample's own, and narrowing removes none.
        let added = BlobCellMask::from_bits(0b11 << 80);
        let widened = Role::Sampler {
            custody: custody.union(added),
            extra: BlobCellMask::from_bits(1),
            available: true,
        };
        assert_eq!(role.add_custody(added, custody, &mut rng), widened);
        assert_eq!(role.add_custody(BlobCellMask::default(), custody, &mut rng), role);
        // Gaining no columns keeps the sample, even with every charged column held.
        let full = BlobCellMask::ALL.first(BlobCellMask::DATA_COLUMNS.count()).union(custody);
        assert_eq!(role.add_custody(custody.first(2), full, &mut rng), role);
        // An extra column the custody gains is redrawn outside it.
        let Role::Sampler { custody: sampled, extra, available: true } =
            role.add_custody(BlobCellMask::from_bits(1), custody, &mut rng)
        else {
            panic!("expected a sample")
        };
        assert_eq!(sampled, custody.union(BlobCellMask::from_bits(1)));
        assert_eq!((extra.count(), extra.intersection(sampled).count()), (1, 0));
        // Extra columns held must leave room for the gained ones, and one more in flight, in the
        // data columns the body is charged for.
        let held = BlobCellMask::ALL.first(BlobCellMask::DATA_COLUMNS.count() - 7);
        assert_eq!(role.add_custody(added, held.union(custody), &mut rng), widened);
        let held = BlobCellMask::ALL.first(BlobCellMask::DATA_COLUMNS.count() - 6);
        assert_eq!(role.add_custody(added, held.union(custody), &mut rng), Role::Provider);
        // Past the sampled custody bound it's fetched in full, and a provider stays one.
        let past = BlobCellMask::ALL.first(MAX_SAMPLED_CUSTODY + 1);
        assert_eq!(role.add_custody(past, custody, &mut rng), Role::Provider);
        assert_eq!(Role::Provider.add_custody(custody, custody, &mut rng), Role::Provider);
    }
}
