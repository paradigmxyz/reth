use crate::{
    sort::{nibbles_prefix, sort_unstable_by_prefix},
    Nibbles,
};
use alloc::{sync::Arc, vec::Vec};
use alloy_primitives::{
    map::{B256Map, B256Set},
    B256,
};
use alloy_trie::TrieMask;
use core::ops::Range;

/// Collection of mutable prefix sets.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct TriePrefixSetsMut {
    /// A set of account prefixes that have changed.
    pub account_prefix_set: PrefixSetMut,
    /// A map containing storage changes with the hashed address as key and a set of storage key
    /// prefixes as the value.
    pub storage_prefix_sets: B256Map<PrefixSetMut>,
    /// A set of hashed addresses of destroyed accounts.
    pub destroyed_accounts: B256Set,
}

impl TriePrefixSetsMut {
    /// Returns `true` if all prefix sets are empty.
    pub fn is_empty(&self) -> bool {
        self.account_prefix_set.is_empty() &&
            self.storage_prefix_sets.is_empty() &&
            self.destroyed_accounts.is_empty()
    }

    /// Extends prefix sets with contents of another prefix set.
    pub fn extend(&mut self, other: Self) {
        self.account_prefix_set.extend(other.account_prefix_set);
        for (hashed_address, prefix_set) in other.storage_prefix_sets {
            self.storage_prefix_sets.entry(hashed_address).or_default().extend(prefix_set);
        }
        self.destroyed_accounts.extend(other.destroyed_accounts);
    }

    /// Extends prefix sets with contents of another prefix set by reference.
    pub fn extend_ref(&mut self, other: &Self) {
        self.account_prefix_set.extend_ref(&other.account_prefix_set);
        for (hashed_address, prefix_set) in &other.storage_prefix_sets {
            self.storage_prefix_sets.entry(*hashed_address).or_default().extend_ref(prefix_set);
        }
        self.destroyed_accounts.extend(other.destroyed_accounts.iter().copied());
    }

    /// Returns a `TriePrefixSets` with the same elements as these sets.
    ///
    /// If not yet sorted, the elements will be sorted and deduplicated.
    pub fn freeze(self) -> TriePrefixSets {
        TriePrefixSets {
            account_prefix_set: self.account_prefix_set.freeze(),
            storage_prefix_sets: self
                .storage_prefix_sets
                .into_iter()
                .map(|(hashed_address, prefix_set)| (hashed_address, prefix_set.freeze()))
                .collect(),
            destroyed_accounts: self.destroyed_accounts,
        }
    }

    /// Clears the prefix sets and destroyed accounts map.
    pub fn clear(&mut self) {
        self.destroyed_accounts.clear();
        self.storage_prefix_sets.clear();
        self.account_prefix_set.clear();
    }
}

/// Collection of trie prefix sets.
#[derive(Default, Debug, Clone)]
pub struct TriePrefixSets {
    /// A set of account prefixes that have changed.
    pub account_prefix_set: PrefixSet,
    /// A map containing storage changes with the hashed address as key and a set of storage key
    /// prefixes as the value.
    pub storage_prefix_sets: B256Map<PrefixSet>,
    /// A set of hashed addresses of destroyed accounts.
    pub destroyed_accounts: B256Set,
}

/// A container for efficiently storing and checking for the presence of key prefixes.
///
/// This data structure stores a set of `Nibbles` and provides methods to insert
/// new elements and check whether any existing element has a given prefix.
///
/// Internally, this implementation stores keys in an unsorted `Vec<Nibbles>` together with an
/// `all` flag. The `all` flag indicates that every entry should be considered changed and that
/// individual keys can be ignored.
///
/// Sorting and deduplication do not happen during insertion or membership checks on this mutable
/// structure. Instead, keys are sorted and deduplicated when converting into the immutable
/// `PrefixSet` via `freeze()`. Insertions track whether the keys are still strictly increasing,
/// so `freeze()` skips the sort when keys were added in order, e.g. from sorted state. The
/// immutable `PrefixSet` provides `contains` and relies on the sorted and unique keys produced by
/// `freeze()`; it does not perform additional sorting or deduplication.
///
/// This guarantees that a `PrefixSet` constructed from a `PrefixSetMut` is always sorted and
/// deduplicated.
/// # Examples
///
/// ```
/// use reth_trie_common::{prefix_set::PrefixSetMut, Nibbles};
///
/// let mut prefix_set_mut = PrefixSetMut::default();
/// prefix_set_mut.insert(Nibbles::from_nibbles_unchecked(&[0xa, 0xb]));
/// prefix_set_mut.insert(Nibbles::from_nibbles_unchecked(&[0xa, 0xb, 0xc]));
/// let mut prefix_set = prefix_set_mut.freeze();
/// assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([0xa, 0xb])));
/// assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([0xa, 0xb, 0xc])));
/// ```
#[derive(Clone, Debug)]
pub struct PrefixSetMut {
    /// Flag indicating that any entry should be considered changed.
    /// If set, the keys will be discarded.
    all: bool,
    /// Whether `keys` is strictly increasing, i.e. already sorted and deduplicated. Every
    /// mutation of `keys` keeps it up to date.
    sorted_unique: bool,
    keys: Vec<Nibbles>,
}

impl Default for PrefixSetMut {
    fn default() -> Self {
        Self { all: false, sorted_unique: true, keys: Vec::new() }
    }
}

impl PartialEq for PrefixSetMut {
    fn eq(&self, other: &Self) -> bool {
        // `sorted_unique` is derived from `keys`.
        self.all == other.all && self.keys == other.keys
    }
}

impl Eq for PrefixSetMut {}

impl<I> From<I> for PrefixSetMut
where
    I: IntoIterator<Item = Nibbles>,
{
    fn from(value: I) -> Self {
        let keys: Vec<Nibbles> = value.into_iter().collect();
        Self { all: false, sorted_unique: is_strictly_increasing(&keys), keys }
    }
}

impl PrefixSetMut {
    /// Create [`PrefixSetMut`] with pre-allocated capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self { all: false, sorted_unique: true, keys: Vec::with_capacity(capacity) }
    }

    /// Create [`PrefixSetMut`] that considers all key changed.
    pub const fn all() -> Self {
        Self { all: true, sorted_unique: true, keys: Vec::new() }
    }

    /// Inserts the given `nibbles` into the set.
    pub fn insert(&mut self, nibbles: Nibbles) {
        if self.sorted_unique {
            self.sorted_unique = self.keys.last().is_none_or(|last| *last < nibbles);
        }
        self.keys.push(nibbles);
    }

    /// Extend prefix set with contents of another prefix set.
    pub fn extend(&mut self, mut other: Self) {
        self.append(&mut other);
    }

    /// Extend prefix set with contents of another prefix set by reference.
    pub fn extend_ref(&mut self, other: &Self) {
        self.all |= other.all;
        self.sorted_unique = self.is_sorted_unique_with(other);
        self.keys.extend(other.keys.iter().copied());
    }

    /// Appends prefix set keys from another mutable prefix set, leaving it empty.
    pub fn append(&mut self, other: &mut Self) {
        self.all |= other.all;
        other.all = false;
        self.sorted_unique = self.is_sorted_unique_with(other);
        other.sorted_unique = true;
        self.keys.append(&mut other.keys);
    }

    /// Extend prefix set keys with contents of provided iterator.
    pub fn extend_keys<I>(&mut self, keys: I)
    where
        I: IntoIterator<Item = Nibbles>,
    {
        let keys = keys.into_iter();
        self.keys.reserve(keys.size_hint().0);
        for key in keys {
            self.insert(key);
        }
    }

    /// Returns whether `freeze` can skip sorting and deduplicating the keys.
    #[cfg(test)]
    pub(crate) const fn is_sorted_unique(&self) -> bool {
        self.sorted_unique
    }

    /// Returns whether the keys of `self` followed by the keys of `other` are strictly
    /// increasing.
    fn is_sorted_unique_with(&self, other: &Self) -> bool {
        match (self.keys.last(), other.keys.first()) {
            (_, None) => self.sorted_unique,
            (None, Some(_)) => other.sorted_unique,
            (Some(last), Some(first)) => self.sorted_unique && other.sorted_unique && last < first,
        }
    }

    /// Returns an iterator over all currently retained keys.
    pub fn iter(&self) -> core::slice::Iter<'_, Nibbles> {
        self.keys.iter()
    }

    /// Returns the number of elements in the set.
    pub const fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns `true` if the set is empty and `all` flag is not set.
    pub const fn is_empty(&self) -> bool {
        !self.all && self.keys.is_empty()
    }

    /// Clears the inner vec for reuse, setting `all` to `false`.
    pub fn clear(&mut self) {
        self.all = false;
        self.sorted_unique = true;
        self.keys.clear();
    }

    /// Returns a `PrefixSet` with the same elements as this set.
    ///
    /// If not yet sorted, the elements will be sorted and deduplicated.
    pub fn freeze(mut self) -> PrefixSet {
        if !self.all {
            // Keys are often already sorted and unique, e.g. when built from sorted state.
            if !self.sorted_unique && !self.keys.is_sorted_by(|a, b| a < b) {
                sort_unstable_by_prefix(&mut self.keys, |key| nibbles_prefix(*key), Ord::cmp);
                self.keys.dedup();
            }
            // Shrink after deduplication to release unused capacity.
            self.keys.shrink_to_fit();
        }
        PrefixSet::new(self.all, self.keys)
    }
}

/// Returns whether `keys` is strictly increasing, i.e. sorted and free of duplicates.
fn is_strictly_increasing(keys: &[Nibbles]) -> bool {
    keys.windows(2).all(|pair| pair[0] < pair[1])
}

impl<'a> IntoIterator for &'a PrefixSetMut {
    type Item = &'a Nibbles;
    type IntoIter = core::slice::Iter<'a, Nibbles>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// A sorted prefix set that has an immutable _sorted_ list of unique keys.
///
/// See also [`PrefixSetMut::freeze`].
#[derive(Debug, Clone)]
pub struct PrefixSet {
    /// Flag indicating that any entry should be considered changed.
    all: bool,
    index: usize,
    /// `None` for an empty set to avoid allocating an empty vector.
    keys: Option<Arc<Vec<Nibbles>>>,
}

impl Default for PrefixSet {
    fn default() -> Self {
        Self::new(false, Vec::new())
    }
}

impl<I> From<I> for PrefixSet
where
    I: Iterator<Item = B256>,
{
    fn from(keys: I) -> Self {
        let (lower_bound, upper_bound) = keys.size_hint();
        let mut unpacked = Vec::with_capacity(upper_bound.unwrap_or(lower_bound));
        let mut previous = None;

        for key in keys {
            debug_assert!(
                previous.is_none_or(|previous| previous <= key),
                "prefix set keys must be sorted"
            );
            if previous != Some(key) {
                unpacked.push(Nibbles::unpack(key));
            }
            previous = Some(key);
        }

        Self::new(false, unpacked)
    }
}

impl PrefixSet {
    fn new(all: bool, keys: Vec<Nibbles>) -> Self {
        Self { index: 0, all, keys: (!all && !keys.is_empty()).then(|| Arc::new(keys)) }
    }

    /// Creates a prefix set that considers every path changed.
    pub fn all_paths() -> Self {
        Self::new(true, Vec::new())
    }

    /// Returns `true` if any of the keys in the set has the given prefix
    ///
    /// # Note on Mutability
    ///
    /// This method requires `&mut self` (unlike typical `contains` methods) because it maintains an
    /// internal position tracker (`self.index`) between calls. This enables significant performance
    /// optimization for sequential lookups in sorted order, which is common during trie traversal.
    ///
    /// The `index` field allows subsequent searches to start where previous ones left off,
    /// avoiding repeated full scans of the prefix array when keys are accessed in nearby ranges.
    ///
    /// This optimization was inspired by Silkworm's implementation and significantly improves
    /// incremental state root calculation performance
    /// ([see PR #2417](https://github.com/paradigmxyz/reth/pull/2417)).
    /// Finds the first index in `keys` whose element is `>= target`, updating `self.index`.
    /// Uses a short sequential probe around `self.index` before binary searching.
    #[inline]
    fn seek_ge(index: &mut usize, keys: &[Nibbles], target: &Nibbles) -> usize {
        let len = keys.len();
        debug_assert!(len > 0);
        let idx = (*index).min(len - 1);
        if &keys[idx] < target {
            let next1 = idx + 1;
            if next1 >= len {
                *index = len - 1;
                return len;
            }
            if &keys[next1] >= target {
                *index = next1;
                return next1;
            }
            let next2 = next1 + 1;
            if next2 < len && &keys[next2] >= target {
                *index = next2;
                return next2;
            }
            let pos = next2 + keys[next2..].partition_point(|k| k < target);
            *index = pos.min(len - 1);
            pos
        } else {
            if idx == 0 || &keys[idx - 1] < target {
                *index = idx;
                return idx;
            }
            if idx >= 2 && &keys[idx - 2] < target {
                *index = idx - 1;
                return idx - 1;
            }
            let pos = keys[..idx].partition_point(|k| k < target);
            *index = pos;
            pos
        }
    }

    /// Returns `true` if any key in the set has the given prefix.
    #[inline]
    pub fn contains(&mut self, prefix: &Nibbles) -> bool {
        if self.all {
            return true
        }

        let Some(keys) = self.keys.as_deref() else { return false };
        let pos = Self::seek_ge(&mut self.index, keys, prefix);
        pos < keys.len() && keys[pos].starts_with(prefix)
    }

    /// Returns `(has_prefix, child_mask)`: whether any key starts with `prefix`, and the bitmask
    /// of child nibbles `n` for which any key starts with `prefix || n`.
    #[inline]
    pub fn dirty_children_mask(&mut self, prefix: &Nibbles) -> (bool, TrieMask) {
        if self.all {
            return (true, TrieMask::new(0xffff));
        }

        let Some(keys) = self.keys.as_deref() else {
            return (false, TrieMask::default());
        };
        let mut pos = Self::seek_ge(&mut self.index, keys, prefix);
        let len = keys.len();
        if pos >= len || !keys[pos].starts_with(prefix) {
            return (false, TrieMask::default());
        }

        let saved_idx = pos;
        let prefix_len = prefix.len();
        if keys[pos].len() == prefix_len {
            pos += 1;
        }

        let mut mask = TrieMask::default();
        if prefix_len < 64 {
            while pos < len && keys[pos].starts_with(prefix) {
                let nibble = keys[pos].get_unchecked(prefix_len);
                mask.set_bit(nibble);
                if nibble == 15 {
                    break;
                }
                let mut next_prefix = *prefix;
                next_prefix.push_unchecked(nibble + 1);
                pos += 1;
                if pos < len && keys[pos] < next_prefix {
                    if pos + 1 < len && keys[pos + 1] >= next_prefix {
                        pos += 1;
                    } else {
                        pos += 1 + keys[pos + 1..].partition_point(|k| k < &next_prefix);
                    }
                }
            }
        }

        self.index = saved_idx;
        (true, mask)
    }

    /// Returns `true` if any key in the set falls within the given half-open range
    /// `[start, end)`.
    ///
    /// Like [`Self::contains`], this method maintains the internal index for sequential access
    /// optimization.
    #[inline]
    pub fn contains_range(&mut self, range: Range<&Nibbles>) -> bool {
        if self.all {
            return true
        }
        if range.start >= range.end {
            return false
        }

        let Some(keys) = self.keys.as_deref() else { return false };
        let pos = Self::seek_ge(&mut self.index, keys, range.start);
        pos < keys.len() && &keys[pos] < range.end
    }

    /// Returns `true` if any key in the set is at or after `start`.
    #[inline]
    pub fn contains_from(&mut self, start: &Nibbles) -> bool {
        if self.all {
            return true
        }

        let Some(keys) = self.keys.as_deref() else { return false };
        keys.last().is_some_and(|last| last >= start)
    }

    /// Returns an iterator over reference to _all_ nibbles regardless of cursor position.
    pub fn iter(&self) -> core::slice::Iter<'_, Nibbles> {
        self.slice().iter()
    }

    /// Returns the underlying sorted prefix slice.
    pub fn slice(&self) -> &[Nibbles] {
        self.keys.as_deref().map(Vec::as_slice).unwrap_or_default()
    }

    /// Returns true if every entry should be considered changed.
    pub const fn all(&self) -> bool {
        self.all
    }

    /// Returns the number of elements in the set.
    pub fn len(&self) -> usize {
        self.slice().len()
    }

    /// Returns `true` if the set is empty and `all` flag is not set.
    pub const fn is_empty(&self) -> bool {
        !self.all && self.keys.is_none()
    }
}

impl<'a> IntoIterator for &'a PrefixSet {
    type Item = &'a Nibbles;
    type IntoIter = core::slice::Iter<'a, Nibbles>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;

    #[test]
    fn test_contains_with_multiple_inserts_and_duplicates() {
        let mut prefix_set_mut = PrefixSetMut::default();
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 3]));
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 4]));
        prefix_set_mut.insert(Nibbles::from_nibbles([4, 5, 6]));
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 3])); // Duplicate

        let mut prefix_set = prefix_set_mut.freeze();
        assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([1, 2])));
        assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([4, 5])));
        assert!(!prefix_set.contains(&Nibbles::from_nibbles_unchecked([7, 8])));
        assert_eq!(prefix_set.len(), 3); // Length should be 3 (excluding duplicate)
    }

    #[test]
    fn test_contains_from() {
        let first = Nibbles::from_nibbles([1, 2, 3]);
        let middle = Nibbles::from_nibbles([1, 2, 4]);
        let last = Nibbles::from_nibbles([4, 5, 6]);
        let mut prefix_set = PrefixSetMut::from([first, middle, last]).freeze();

        assert!(prefix_set.contains_range(&first..&middle));
        assert!(prefix_set.contains_from(&middle));
        assert!(prefix_set.contains_from(&last));
        assert!(!prefix_set.contains_from(&Nibbles::from_nibbles([5])));
    }

    #[test]
    fn test_from_sorted_b256_iterator_with_duplicates() {
        let first = B256::with_last_byte(1);
        let second = B256::with_last_byte(2);
        let prefix_set = PrefixSet::from([first, first, second].into_iter());

        assert_eq!(prefix_set.slice(), &[Nibbles::unpack(first), Nibbles::unpack(second)]);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "prefix set keys must be sorted")]
    fn test_from_unsorted_b256_iterator() {
        let _: PrefixSet = [B256::with_last_byte(2), B256::with_last_byte(1)].into_iter().into();
    }

    #[test]
    fn test_freeze_shrinks_capacity() {
        let mut prefix_set_mut = PrefixSetMut::default();
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 3]));
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 4]));
        prefix_set_mut.insert(Nibbles::from_nibbles([4, 5, 6]));
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 3])); // Duplicate

        assert_eq!(prefix_set_mut.keys.len(), 4); // Length is 4 (before deduplication)
        assert_eq!(prefix_set_mut.keys.capacity(), 4); // Capacity is 4 (before deduplication)

        let mut prefix_set = prefix_set_mut.freeze();
        assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([1, 2])));
        assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([4, 5])));
        assert!(!prefix_set.contains(&Nibbles::from_nibbles_unchecked([7, 8])));
        assert_eq!(prefix_set.slice().len(), 3); // Length should be 3 (excluding duplicate)
        assert_eq!(prefix_set.keys.as_ref().unwrap().capacity(), 3); // Capacity after shrinking
    }

    #[test]
    fn test_freeze_shrinks_existing_capacity() {
        // do the above test but with preallocated capacity
        let mut prefix_set_mut = PrefixSetMut::with_capacity(101);
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 3]));
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 4]));
        prefix_set_mut.insert(Nibbles::from_nibbles([4, 5, 6]));
        prefix_set_mut.insert(Nibbles::from_nibbles([1, 2, 3])); // Duplicate

        assert_eq!(prefix_set_mut.keys.len(), 4); // Length is 4 (before deduplication)
        assert_eq!(prefix_set_mut.keys.capacity(), 101); // Capacity is 101 (before deduplication)

        let mut prefix_set = prefix_set_mut.freeze();
        assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([1, 2])));
        assert!(prefix_set.contains(&Nibbles::from_nibbles_unchecked([4, 5])));
        assert!(!prefix_set.contains(&Nibbles::from_nibbles_unchecked([7, 8])));
        assert_eq!(prefix_set.slice().len(), 3); // Length should be 3 (excluding duplicate)
        assert_eq!(prefix_set.keys.as_ref().unwrap().capacity(), 3); // Capacity after shrinking
    }

    #[test]
    fn test_empty_prefix_sets_do_not_allocate() {
        assert!(PrefixSet::default().keys.is_none());
        assert!(PrefixSetMut::default().freeze().keys.is_none());
        assert!(PrefixSet::from(core::iter::empty()).keys.is_none());
        assert!(PrefixSet::all_paths().keys.is_none());
    }

    #[test]
    fn test_prefix_set_all_extend() {
        let mut prefix_set_mut = PrefixSetMut::default();
        prefix_set_mut.extend(PrefixSetMut::all());
        assert!(prefix_set_mut.all);
    }

    #[test]
    fn test_trie_prefix_sets_mut_extend_ref() {
        let account_path = Nibbles::from_nibbles([1, 2]);
        let storage_path = Nibbles::from_nibbles([3, 4]);
        let storage_account = B256::with_last_byte(1);
        let destroyed_account = B256::with_last_byte(2);
        let other = TriePrefixSetsMut {
            account_prefix_set: PrefixSetMut::from([account_path]),
            storage_prefix_sets: B256Map::from_iter([(
                storage_account,
                PrefixSetMut::from([storage_path]),
            )]),
            destroyed_accounts: B256Set::from_iter([destroyed_account]),
        };

        let mut prefix_sets = TriePrefixSetsMut::default();
        prefix_sets.extend_ref(&other);

        let frozen = prefix_sets.freeze();
        assert_eq!(frozen.account_prefix_set.slice(), &[account_path]);
        assert_eq!(frozen.storage_prefix_sets[&storage_account].slice(), &[storage_path]);
        assert!(frozen.destroyed_accounts.contains(&destroyed_account));
        assert_eq!(other.account_prefix_set.len(), 1);
    }

    /// Asserts that the sortedness flag is only set for strictly increasing keys, and that
    /// freezing yields the same keys as sorting and deduplicating them.
    fn assert_freezes_like_reference(set: &PrefixSetMut) {
        if set.sorted_unique {
            assert!(is_strictly_increasing(&set.keys), "keys flagged sorted: {:?}", set.keys);
        }
        let mut expected = set.keys.clone();
        expected.sort_unstable();
        expected.dedup();
        let frozen = set.clone().freeze();
        if set.all {
            assert!(frozen.all());
        } else {
            assert_eq!(frozen.slice(), expected.as_slice());
        }
    }

    #[test]
    fn test_sorted_insertions_skip_sort_and_unsorted_are_detected() {
        let a = Nibbles::from_nibbles([1]);
        let b = Nibbles::from_nibbles([1, 2]);
        let c = Nibbles::from_nibbles([2]);

        let mut set = PrefixSetMut::default();
        set.extend_keys([a, b, c]);
        assert!(set.sorted_unique);
        assert_freezes_like_reference(&set);

        set.insert(c);
        assert!(!set.sorted_unique, "duplicate must clear the flag");
        assert_freezes_like_reference(&set);

        assert!(PrefixSetMut::from([a, b, c]).sorted_unique);
        assert!(!PrefixSetMut::from([b, a]).sorted_unique);

        let mut sorted = PrefixSetMut::from([a, b]);
        sorted.extend_ref(&PrefixSetMut::from([c]));
        assert!(sorted.sorted_unique);
        sorted.extend_ref(&PrefixSetMut::from([c]));
        assert!(!sorted.sorted_unique, "overlapping extension must clear the flag");
        assert_freezes_like_reference(&sorted);

        let mut appended = PrefixSetMut::from([c]);
        let mut other = PrefixSetMut::from([a]);
        appended.append(&mut other);
        assert!(!appended.sorted_unique);
        assert!(other.sorted_unique && other.keys.is_empty());
        assert_freezes_like_reference(&appended);

        appended.clear();
        assert!(appended.sorted_unique);
        assert_eq!(appended, PrefixSetMut::default());
    }

    /// Small deterministic xorshift generator for the randomized test below.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % bound
        }

        /// Returns a key from a small domain, so duplicates and prefixes of other keys are common.
        fn key(&mut self) -> Nibbles {
            let len = 1 + self.below(3) as usize;
            Nibbles::from_nibbles_unchecked(
                (0..len).map(|_| self.below(3) as u8).collect::<Vec<_>>(),
            )
        }

        /// Returns sorted keys, with duplicates half of the time.
        fn sorted_keys(&mut self) -> Vec<Nibbles> {
            let mut keys = (0..self.below(5)).map(|_| self.key()).collect::<Vec<_>>();
            keys.sort_unstable();
            if self.below(2) == 0 {
                keys.dedup();
            }
            keys
        }
    }

    #[test]
    fn test_random_mutations_freeze_like_reference() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..500 {
            let mut set = PrefixSetMut::default();
            for _ in 0..rng.below(8) {
                match rng.below(8) {
                    0 => set.insert(rng.key()),
                    1 => set.extend_keys(rng.sorted_keys()),
                    2 => set.extend(PrefixSetMut::from(rng.sorted_keys())),
                    3 => set.extend_ref(&PrefixSetMut::from(rng.sorted_keys())),
                    4 => {
                        let mut other = PrefixSetMut::from(rng.sorted_keys());
                        set.append(&mut other);
                        assert!(other.is_empty() && other.sorted_unique);
                    }
                    5 => set = PrefixSetMut::from(rng.sorted_keys()),
                    6 => set.clear(),
                    _ => set.extend_keys(rng.sorted_keys().into_iter().rev()),
                }
                assert_freezes_like_reference(&set);
            }
        }
    }
}
