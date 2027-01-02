use alloc::vec::Vec;
use core::cmp::Ordering;
use itertools::Itertools;

/// Accumulator for sorted slices belonging to a single key (e.g., one storage trie) during
/// batch merges. Avoids allocating a `Vec` for the common single-slice case.
pub(crate) enum SortedSlices<'a, T> {
    Single(&'a [T]),
    Multi(Vec<&'a [T]>),
}

impl<'a, T> SortedSlices<'a, T> {
    #[inline]
    pub(crate) const fn new(first: &'a [T]) -> Self {
        Self::Single(first)
    }

    #[inline]
    pub(crate) fn push(&mut self, slice: &'a [T]) {
        match self {
            Self::Single(first) => {
                let first = *first;
                *self = Self::Multi(alloc::vec![first, slice]);
            }
            Self::Multi(slices) => slices.push(slice),
        }
    }

    #[inline]
    pub(crate) const fn as_slice(&self) -> &[&'a [T]] {
        match self {
            Self::Single(s) => core::slice::from_ref(s),
            Self::Multi(v) => v.as_slice(),
        }
    }
}

impl<'a, K, V> SortedSlices<'a, (K, V)>
where
    K: Ord + Clone + 'a,
    V: Clone + 'a,
{
    #[inline]
    pub(crate) fn into_merged(self) -> Vec<(K, V)> {
        match self {
            Self::Single(s) => s.to_vec(),
            Self::Multi(slices) => kway_merge_sorted(slices),
        }
    }
}

/// Merge two non-empty sorted slices into a sorted `Vec`. `first` wins on duplicate keys.
fn merge_two_sorted_slices<K: Ord + Clone, V: Clone>(
    first: &[(K, V)],
    second: &[(K, V)],
) -> Vec<(K, V)> {
    // Fast paths for non-overlapping ranges.
    if first.last().unwrap().0 < second.first().unwrap().0 {
        let mut out = Vec::with_capacity(first.len() + second.len());
        out.extend_from_slice(first);
        out.extend_from_slice(second);
        return out;
    }
    if second.last().unwrap().0 < first.first().unwrap().0 {
        let mut out = Vec::with_capacity(first.len() + second.len());
        out.extend_from_slice(second);
        out.extend_from_slice(first);
        return out;
    }

    let mut out = Vec::with_capacity(first.len() + second.len());
    let mut i = 0;
    let mut j = 0;
    while i < first.len() && j < second.len() {
        match first[i].0.cmp(&second[j].0) {
            Ordering::Less => {
                out.push(first[i].clone());
                i += 1;
            }
            Ordering::Greater => {
                out.push(second[j].clone());
                j += 1;
            }
            Ordering::Equal => {
                out.push(first[i].clone());
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&first[i..]);
    out.extend_from_slice(&second[j..]);
    out
}

/// Merge sorted slices into a sorted `Vec`. First occurrence wins for duplicate keys.
///
/// Callers pass slices in priority order (index 0 = highest priority), so the first
/// slice's value for a key takes precedence over later slices.
pub(crate) fn kway_merge_sorted<'a, K, V>(
    slices: impl IntoIterator<Item = &'a [(K, V)]>,
) -> Vec<(K, V)>
where
    K: Ord + Clone + 'a,
    V: Clone + 'a,
{
    let mut iter = slices.into_iter().filter(|s| !s.is_empty());
    let Some(first) = iter.next() else {
        return Vec::new();
    };
    let Some(second) = iter.next() else {
        return first.to_vec();
    };
    let Some(third) = iter.next() else {
        return merge_two_sorted_slices(first, second);
    };

    let (lower, _) = iter.size_hint();
    let mut non_empty = Vec::with_capacity(lower + 3);
    non_empty.push(first);
    non_empty.push(second);
    non_empty.push(third);
    non_empty.extend(iter);

    let total_len: usize = non_empty.iter().map(|s| s.len()).sum();
    let mut out = Vec::with_capacity(total_len);
    out.extend(
        non_empty
            .into_iter()
            .enumerate()
            // Merge by reference: (priority, &K, &V) - avoids cloning all elements upfront
            .map(|(i, s)| s.iter().map(move |(k, v)| (i, k, v)))
            .kmerge_by(|(i1, k1, _), (i2, k2, _)| (k1, i1) < (k2, i2))
            .dedup_by(|(_, k1, _), (_, k2, _)| *k1 == *k2)
            // Clone only surviving elements after dedup
            .map(|(_, k, v)| (k.clone(), v.clone())),
    );
    out
}

/// Merge sorted left slices, excluding keys present in any right slice unless one of the right
/// values is equal to the selected left value.
/// Retained keys and values are cloned as the returned iterator is consumed.
///
/// Callers pass left slices in priority order (index 0 = highest priority), so the first
/// left slice's value for a key takes precedence over later slices. Right slice order is ignored.
pub(crate) fn kway_merge_disjoint_sorted<'a, K, V>(
    left_slices: impl IntoIterator<Item = &'a [(K, V)]>,
    right_slices: impl IntoIterator<Item = &'a [(K, V)]>,
) -> impl Iterator<Item = (K, V)>
where
    K: Ord + Clone + 'a,
    V: Clone + PartialEq + 'a,
{
    let mut right_entries = right_slices
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.iter())
        .kmerge_by(|(left_key, _), (right_key, _)| left_key < right_key)
        .peekable();

    left_slices
        .into_iter()
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, s)| s.iter().map(move |(k, v)| (i, k, v)))
        .kmerge_by(|(i1, k1, _), (i2, k2, _)| (k1, i1) < (k2, i2))
        .dedup_by(|(_, k1, _), (_, k2, _)| *k1 == *k2)
        .filter_map(move |(_, key, value)| {
            while let Some((right_key, _)) = right_entries.peek().copied() {
                if right_key >= key {
                    break;
                }
                right_entries.next();
            }

            let mut has_mask = false;
            let mut has_equal_mask = false;
            while let Some((right_key, right_value)) = right_entries.peek().copied() {
                if right_key != key {
                    break;
                }

                has_mask = true;
                if !has_equal_mask {
                    has_equal_mask = right_value == value;
                }
                right_entries.next();
            }

            if has_mask && !has_equal_mask {
                return None;
            }

            Some((key.clone(), value.clone()))
        })
}

/// Extend a sorted vector with another sorted vector using 2 pointer merge.
/// Values from `other` take precedence for duplicate keys.
pub(crate) fn extend_sorted_vec<K, V>(target: &mut Vec<(K, V)>, other: &[(K, V)])
where
    K: Clone + Ord,
    V: Clone,
{
    if other.is_empty() {
        return;
    }

    if target.is_empty() {
        target.extend_from_slice(other);
        return;
    }

    // Fast path: non-overlapping ranges - just append
    if target.last().map(|(k, _)| k) < other.first().map(|(k, _)| k) {
        target.extend_from_slice(other);
        return;
    }

    // Move ownership of target to avoid cloning owned elements
    let left = core::mem::take(target);
    let mut out = Vec::with_capacity(left.len() + other.len());

    let mut a = left.into_iter().peekable();
    let mut b = other.iter().peekable();

    while let (Some(aa), Some(bb)) = (a.peek(), b.peek()) {
        match aa.0.cmp(&bb.0) {
            Ordering::Less => {
                out.push(a.next().unwrap());
            }
            Ordering::Greater => {
                out.push(b.next().unwrap().clone());
            }
            Ordering::Equal => {
                // `other` takes precedence for duplicate keys - reuse key from `a`
                let (k, _) = a.next().unwrap();
                out.push((k, b.next().unwrap().1.clone()));
            }
        }
    }

    // Drain remaining: `a` moves, `b` clones
    out.extend(a);
    out.extend(b.cloned());

    *target = out;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::rc::Rc;
    use core::cell::Cell;

    #[derive(Debug)]
    struct CloneCounter {
        value: u8,
        count: Rc<Cell<usize>>,
    }

    impl Clone for CloneCounter {
        fn clone(&self) -> Self {
            self.count.set(self.count.get() + 1);
            Self { value: self.value, count: Rc::clone(&self.count) }
        }
    }

    impl PartialEq for CloneCounter {
        fn eq(&self, other: &Self) -> bool {
            self.value == other.value
        }
    }

    #[test]
    fn test_extend_sorted_vec() {
        let mut target = vec![(1, "a"), (3, "c")];
        let other = vec![(2, "b"), (3, "c_new")];
        extend_sorted_vec(&mut target, &other);
        assert_eq!(target, vec![(1, "a"), (2, "b"), (3, "c_new")]);
    }

    #[test]
    fn test_extend_sorted_vec_empty_target() {
        let mut target: Vec<(i32, &str)> = vec![];
        let other = vec![(1, "a"), (2, "b")];
        extend_sorted_vec(&mut target, &other);
        assert_eq!(target, vec![(1, "a"), (2, "b")]);
    }

    #[test]
    fn test_extend_sorted_vec_empty_other() {
        let mut target = vec![(1, "a"), (2, "b")];
        let other: Vec<(i32, &str)> = vec![];
        extend_sorted_vec(&mut target, &other);
        assert_eq!(target, vec![(1, "a"), (2, "b")]);
    }

    #[test]
    fn test_extend_sorted_vec_all_duplicates() {
        let mut target = vec![(1, "old1"), (2, "old2"), (3, "old3")];
        let other = vec![(1, "new1"), (2, "new2"), (3, "new3")];
        extend_sorted_vec(&mut target, &other);
        // other takes precedence
        assert_eq!(target, vec![(1, "new1"), (2, "new2"), (3, "new3")]);
    }

    #[test]
    fn test_extend_sorted_vec_interleaved() {
        let mut target = vec![(1, "a"), (3, "c"), (5, "e")];
        let other = vec![(2, "b"), (4, "d"), (6, "f")];
        extend_sorted_vec(&mut target, &other);
        assert_eq!(target, vec![(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e"), (6, "f")]);
    }

    #[test]
    fn test_extend_sorted_vec_other_all_smaller() {
        let mut target = vec![(5, "e"), (6, "f")];
        let other = vec![(1, "a"), (2, "b")];
        extend_sorted_vec(&mut target, &other);
        assert_eq!(target, vec![(1, "a"), (2, "b"), (5, "e"), (6, "f")]);
    }

    #[test]
    fn test_extend_sorted_vec_other_all_larger() {
        let mut target = vec![(1, "a"), (2, "b")];
        let other = vec![(5, "e"), (6, "f")];
        extend_sorted_vec(&mut target, &other);
        assert_eq!(target, vec![(1, "a"), (2, "b"), (5, "e"), (6, "f")]);
    }

    #[test]
    fn test_kway_merge_sorted_basic() {
        let slice1 = vec![(1, "a1"), (3, "c1")];
        let slice2 = vec![(2, "b2"), (3, "c2")];
        let slice3 = vec![(1, "a3"), (4, "d3")];

        let result = kway_merge_sorted([slice1.as_slice(), slice2.as_slice(), slice3.as_slice()]);
        // First occurrence wins: key 1 -> a1 (slice1), key 3 -> c1 (slice1)
        assert_eq!(result, vec![(1, "a1"), (2, "b2"), (3, "c1"), (4, "d3")]);
    }

    #[test]
    fn test_kway_merge_sorted_empty_slices() {
        let slice1: Vec<(i32, &str)> = vec![];
        let slice2 = vec![(1, "a")];
        let slice3: Vec<(i32, &str)> = vec![];

        let result = kway_merge_sorted([slice1.as_slice(), slice2.as_slice(), slice3.as_slice()]);
        assert_eq!(result, vec![(1, "a")]);
    }

    #[test]
    fn test_kway_merge_sorted_all_same_key() {
        let slice1 = vec![(5, "first")];
        let slice2 = vec![(5, "middle")];
        let slice3 = vec![(5, "last")];

        let result = kway_merge_sorted([slice1.as_slice(), slice2.as_slice(), slice3.as_slice()]);
        // First occurrence wins (slice1 has highest priority)
        assert_eq!(result, vec![(5, "first")]);
    }

    #[test]
    fn test_kway_merge_sorted_single_slice() {
        let slice = vec![(1, "a"), (2, "b"), (3, "c")];
        let result = kway_merge_sorted([slice.as_slice()]);
        assert_eq!(result, vec![(1, "a"), (2, "b"), (3, "c")]);
    }

    #[test]
    fn test_kway_merge_sorted_no_slices() {
        let result: Vec<(i32, &str)> = kway_merge_sorted(Vec::<&[(i32, &str)]>::new());
        assert!(result.is_empty());
    }

    #[test]
    fn test_kway_merge_disjoint_sorted() {
        let left_old = vec![(1, "old"), (2, "drop"), (4, "keep")];
        let left_new = vec![(1, "new"), (3, "new_only")];
        let right_a = vec![(2, "ignored"), (5, "ignored")];
        let right_b = vec![(3, "ignored")];

        let result = kway_merge_disjoint_sorted(
            [left_new.as_slice(), left_old.as_slice()],
            [right_a.as_slice(), right_b.as_slice()],
        )
        .collect::<Vec<_>>();

        assert_eq!(result, vec![(1, "new"), (4, "keep")]);
    }

    #[test]
    fn test_kway_merge_disjoint_sorted_keeps_equal_overlaps() {
        let left = vec![(1, "equal"), (2, "equal"), (3, "drop")];
        let right_a = vec![(1, "different"), (2, "equal"), (3, "different")];
        let right_b = vec![(1, "equal"), (2, "different")];

        let result =
            kway_merge_disjoint_sorted([left.as_slice()], [right_a.as_slice(), right_b.as_slice()])
                .collect::<Vec<_>>();
        let reversed =
            kway_merge_disjoint_sorted([left.as_slice()], [right_b.as_slice(), right_a.as_slice()])
                .collect::<Vec<_>>();

        assert_eq!(result, vec![(1, "equal"), (2, "equal")]);
        assert_eq!(reversed, result);
    }

    #[test]
    fn test_kway_merge_disjoint_sorted_clones_lazily() {
        let clone_count = Rc::new(Cell::new(0));
        let left = vec![
            (1, CloneCounter { value: 1, count: Rc::clone(&clone_count) }),
            (2, CloneCounter { value: 2, count: Rc::clone(&clone_count) }),
            (3, CloneCounter { value: 3, count: Rc::clone(&clone_count) }),
        ];
        let mut result = kway_merge_disjoint_sorted(
            [left.as_slice()],
            core::iter::empty::<&[(i32, CloneCounter)]>(),
        );

        assert_eq!(clone_count.get(), 0);
        assert_eq!(result.next().map(|(key, _)| key), Some(1));
        assert_eq!(clone_count.get(), 1);
        drop(result);
        assert_eq!(clone_count.get(), 1);
    }

    #[test]
    fn test_kway_merge_sorted_two_slices_non_overlapping() {
        let low = vec![(1, "a"), (2, "b")];
        let high = vec![(3, "c"), (4, "d")];

        assert_eq!(
            kway_merge_sorted([low.as_slice(), high.as_slice()]),
            vec![(1, "a"), (2, "b"), (3, "c"), (4, "d")]
        );
        assert_eq!(
            kway_merge_sorted([high.as_slice(), low.as_slice()]),
            vec![(1, "a"), (2, "b"), (3, "c"), (4, "d")]
        );
    }

    #[test]
    fn test_kway_merge_sorted_two_slices_overlapping_priority() {
        let first = vec![(1, "first1"), (3, "first3"), (5, "first5")];
        let second = vec![(2, "second2"), (3, "second3"), (4, "second4"), (5, "second5")];

        assert_eq!(
            kway_merge_sorted([first.as_slice(), second.as_slice()]),
            vec![(1, "first1"), (2, "second2"), (3, "first3"), (4, "second4"), (5, "first5"),]
        );
    }

    #[test]
    fn test_sorted_slices_single_and_multi() {
        let s1 = vec![(1, "a1"), (3, "c1")];
        let s2 = vec![(2, "b2"), (3, "c2")];
        let s3 = vec![(1, "a3"), (4, "d3")];

        let single = SortedSlices::new(s1.as_slice());
        assert_eq!(single.as_slice().len(), 1);
        assert_eq!(single.into_merged(), vec![(1, "a1"), (3, "c1")]);

        let mut multi = SortedSlices::new(s1.as_slice());
        multi.push(s2.as_slice());
        multi.push(s3.as_slice());
        assert_eq!(multi.as_slice().len(), 3);
        assert_eq!(multi.into_merged(), vec![(1, "a1"), (2, "b2"), (3, "c1"), (4, "d3")]);
    }
}
