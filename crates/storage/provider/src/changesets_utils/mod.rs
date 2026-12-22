//! This module contains helpful utilities related to populating changesets tables.

mod state_reverts;
pub use state_reverts::StorageRevertsIter;

/// Stable sort for simulation. Sorting large rows directly can take different branches in
/// the standard library's scratch-buffer copies depending on allocation addresses. Sort
/// indices instead, using input position to preserve the order of repeated storage writes.
#[cfg(all(feature = "fuzz", dst))]
pub(crate) fn sort_by_key_for_dst<T, K: Ord>(rows: &mut [T], key: impl Fn(&T) -> K) {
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

#[cfg(all(test, feature = "fuzz", dst))]
mod tests {
    use super::*;

    #[test]
    fn preserves_repeated_writes() {
        let mut rows = [(2, 0), (1, 1), (2, 2), (0, 3), (1, 4)];
        sort_by_key_for_dst(&mut rows, |row| row.0);
        assert_eq!(rows, [(0, 3), (1, 1), (1, 4), (2, 0), (2, 2)]);
    }
}
