//! Indirect sorting of large elements through order-preserving `u64` key prefixes.

use crate::Nibbles;
use alloc::vec::Vec;
use alloy_primitives::B256;
use core::cmp::Ordering;

/// Below this length, sorting the elements directly is faster than sorting keys indirectly.
const INDIRECT_SORT_THRESHOLD: usize = 32;

/// Returns the first 8 bytes of `key` as a big-endian `u64`, which orders like `key` itself
/// whenever the prefixes differ.
#[inline(always)]
pub(crate) fn b256_prefix(key: &B256) -> u64 {
    u64::from_be_bytes(key.0[..8].try_into().unwrap())
}

/// Returns an order-preserving `u64` prefix of `nibbles`: the first 15 nibbles in the top 60 bits
/// and `min(len, 15)` in the low 4 bits.
///
/// Two different paths share a prefix only when both are at least 15 nibbles long and agree on
/// the first 15 nibbles.
#[inline(always)]
pub(crate) fn nibbles_prefix(mut nibbles: Nibbles) -> u64 {
    let len = nibbles.len().min(15) as u64;
    (nibbles.as_mut_uint_unchecked().as_limbs()[3] & !0xF) | len
}

/// Sorts `v` by `cmp`, using `prefix` to order most elements without calling `cmp`.
///
/// `prefix` must be order-preserving: `prefix(a) < prefix(b)` implies `a < b` under `cmp`.
/// Instead of moving the (often large) elements on every comparison, this sorts compact
/// `(prefix, index)` pairs, breaks prefix ties with `cmp`, and then moves each element once.
pub(crate) fn sort_unstable_by_prefix<T>(
    v: &mut [T],
    prefix: impl Fn(&T) -> u64,
    cmp: impl Fn(&T, &T) -> Ordering,
) {
    if v.len() < INDIRECT_SORT_THRESHOLD || v.len() > u32::MAX as usize {
        v.sort_unstable_by(cmp);
        return;
    }

    let mut keys: Vec<(u64, u32)> =
        v.iter().enumerate().map(|(idx, item)| (prefix(item), idx as u32)).collect();
    keys.sort_unstable_by_key(|&(prefix, _)| prefix);
    for run in keys.chunk_by_mut(|a, b| a.0 == b.0) {
        if run.len() > 1 {
            run.sort_unstable_by(|a, b| cmp(&v[a.1 as usize], &v[b.1 as usize]));
        }
    }

    // `keys[i].1` is the index of the element that belongs at `i`. Walk each permutation cycle,
    // swapping elements into place and marking visited positions as fixed points.
    for start in 0..keys.len() {
        let mut current = start;
        loop {
            let source = keys[current].1 as usize;
            keys[current].1 = current as u32;
            if source == start {
                break;
            }
            v.swap(current, source);
            current = source;
        }
    }
}

/// Sorts `(B256, V)` entries by key.
///
/// Hashed keys almost always differ in their first 8 bytes, so comparing those as one `u64`
/// avoids a 32-byte `memcmp` per comparison. Entries are small enough to sort directly.
#[inline]
pub(crate) fn sort_b256_entries<V>(entries: &mut [(B256, V)]) {
    entries.sort_unstable_by(|a, b| {
        b256_prefix(&a.0).cmp(&b256_prefix(&b.0)).then_with(|| a.0.cmp(&b.0))
    });
}

/// Sorts `(Nibbles, V)` entries by path.
#[inline]
pub(crate) fn sort_nibbles_entries<V>(entries: &mut [(Nibbles, V)]) {
    sort_unstable_by_prefix(entries, |(path, _)| nibbles_prefix(*path), |a, b| a.0.cmp(&b.0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn sort_by_prefix_matches_std_sort() {
        // Paths sharing long prefixes and differing only in length or in late nibbles.
        let mut paths = vec![];
        for len in 0..=20u8 {
            for last in 0..16u8 {
                let mut nibbles = vec![0xa; len as usize];
                nibbles.push(last);
                paths.push((Nibbles::from_nibbles(&nibbles), len));
            }
        }
        paths.reverse();
        let mut expected = paths.clone();
        expected.sort_unstable_by_key(|a| a.0);
        sort_nibbles_entries(&mut paths);
        assert_eq!(paths, expected);

        let mut keys: Vec<(B256, u64)> = (0..500u64)
            .map(|i| {
                let mut key = B256::with_last_byte(i as u8);
                key.0[0] = (i * 7 % 3) as u8;
                (key, i)
            })
            .collect();
        let mut expected = keys.clone();
        expected.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        keys.sort_unstable_by_key(|a| core::cmp::Reverse(a.1));
        sort_unstable_by_prefix(
            &mut keys,
            |(key, _)| b256_prefix(key),
            |a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)),
        );
        assert_eq!(keys, expected);
    }
}
