//! This module contains helpful utilities related to populating changesets tables.

use reth_concurrency::sync::rayon::prelude::ParallelSliceMut;

mod state_reverts;
pub use state_reverts::StorageRevertsIter;

/// Stably sort changesets in parallel outside simulation. In DST, sort indices instead
/// to avoid address-dependent branches in scratch-buffer copies of large rows. Break
/// ties by input position to preserve the order of repeated storage writes.
pub(crate) fn par_sort_by_key<T: Send, K: Ord>(rows: &mut [T], key: impl Fn(&T) -> K + Sync) {
    if !cfg!(all(feature = "fuzz", dst)) {
        rows.par_sort_by_key(key);
        return;
    }

    let mut sources: Vec<_> = (0..rows.len()).collect();
    sources.sort_unstable_by_key(|&i| (key(&rows[i]), i));

    // Invert the permutation so each swap puts one row in its final position.
    let mut destinations = vec![0; rows.len()];
    for (dst, src) in sources.into_iter().enumerate() {
        destinations[src] = dst;
    }
    for i in 0..rows.len() {
        while destinations[i] != i {
            let dst = destinations[i];
            rows.swap(i, dst);
            destinations.swap(i, dst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_repeated_writes() {
        let mut rows = [(2, 0), (1, 1), (2, 2), (0, 3), (1, 4)];
        par_sort_by_key(&mut rows, |row| row.0);
        assert_eq!(rows, [(0, 3), (1, 1), (1, 4), (2, 0), (2, 2)]);
    }
}
