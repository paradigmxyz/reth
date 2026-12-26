use crate::Nibbles;
use alloc::{sync::Arc, vec::Vec};
use alloy_primitives::{
    map::{B256Map, B256Set},
    B256,
};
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
/// `PrefixSet` via `freeze()`. The immutable `PrefixSet` provides `contains` and relies on the
/// sorted and unique keys produced by `freeze()`; it does not perform additional sorting or
/// deduplication.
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
#[derive(PartialEq, Eq, Clone, Default, Debug)]
pub struct PrefixSetMut {
    /// Flag indicating that any entry should be considered changed.
    /// If set, the keys will be discarded.
    all: bool,
    keys: Vec<Nibbles>,
}

impl<I> From<I> for PrefixSetMut
where
    I: IntoIterator<Item = Nibbles>,
{
    fn from(value: I) -> Self {
        Self { all: false, keys: value.into_iter().collect() }
    }
}

impl PrefixSetMut {
    /// Create [`PrefixSetMut`] with pre-allocated capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self { all: false, keys: Vec::with_capacity(capacity) }
    }

    /// Create [`PrefixSetMut`] that considers all key changed.
    pub const fn all() -> Self {
        Self { all: true, keys: Vec::new() }
    }

    /// Inserts the given `nibbles` into the set.
    pub fn insert(&mut self, nibbles: Nibbles) {
        self.keys.push(nibbles);
    }

    /// Extend prefix set with contents of another prefix set.
    pub fn extend(&mut self, other: Self) {
        self.all |= other.all;
        self.keys.extend(other.keys);
    }

    /// Extend prefix set with contents of another prefix set by reference.
    pub fn extend_ref(&mut self, other: &Self) {
        self.all |= other.all;
        self.keys.extend(other.keys.iter().copied());
    }

    /// Appends prefix set keys from another mutable prefix set, leaving it empty.
    pub fn append(&mut self, other: &mut Self) {
        self.all |= other.all;
        other.all = false;
        self.keys.append(&mut other.keys);
    }

    /// Extend prefix set keys with contents of provided iterator.
    pub fn extend_keys<I>(&mut self, keys: I)
    where
        I: IntoIterator<Item = Nibbles>,
    {
        self.keys.extend(keys);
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
        self.keys.clear();
    }

    /// Returns a `PrefixSet` with the same elements as this set.
    ///
    /// If not yet sorted, the elements will be sorted and deduplicated.
    pub fn freeze(mut self) -> PrefixSet {
        if !self.all {
            self.keys.sort_unstable();
            self.keys.dedup();
            // Shrink after deduplication to release unused capacity.
            self.keys.shrink_to_fit();
        }
        PrefixSet::new(self.all, self.keys)
    }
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
    #[inline]
    pub fn contains(&mut self, prefix: &Nibbles) -> bool {
        if self.all {
            return true
        }

        let keys = self.keys.as_deref().map(Vec::as_slice).unwrap_or_default();
        let len = keys.len();
        if len <= 1 {
            return keys.first().is_some_and(|k| k.starts_with(prefix));
        }

        let cur = self.index;
        if cur < len {
            let key = &keys[cur];
            if key < prefix {
                // Check immediate successor (`cur + 1`) with `starts_with` directly, then scan
                // up to `LINEAR_LOOKAHEAD` using a single `<` comparison per skipped key (half
                // the per-key comparisons of upstream's `starts_with` + `>`) before falling back
                // to out-of-line exponential galloping.
                let mut idx = cur + 1;
                if idx < len {
                    let candidate = &keys[idx];
                    if candidate.starts_with(prefix) {
                        self.index = idx;
                        return true;
                    }
                    if candidate > prefix {
                        self.index = idx;
                        return false;
                    }
                    idx += 1;
                }
                let linear_hi = (cur + Self::LINEAR_LOOKAHEAD).min(len);
                while idx < linear_hi && &keys[idx] < prefix {
                    idx += 1;
                }
                if idx < linear_hi {
                    self.index = idx;
                    return keys[idx].starts_with(prefix);
                }
                if idx == len {
                    self.index = len;
                    return false;
                }
                let idx = Self::gallop_forward(keys, idx, prefix);
                self.index = idx;
                return idx < len && keys[idx].starts_with(prefix);
            }
            if key.starts_with(prefix) {
                return true;
            }
            if cur == 0 || &keys[cur - 1] < prefix {
                return false;
            }
            let idx = Self::gallop_backward(keys, cur - 1, prefix);
            self.index = idx;
            return keys[idx].starts_with(prefix);
        }

        // Cursor is past the end (`cur >= len`): O(1) check against the final key.
        if &keys[len - 1] < prefix {
            return false;
        }
        let idx = Self::gallop_backward(keys, len - 1, prefix);
        self.index = idx;
        keys[idx].starts_with(prefix)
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

        let keys = self.keys.as_deref().map(Vec::as_slice).unwrap_or_default();
        let len = keys.len();
        if len <= 1 {
            return keys.first().is_some_and(|k| k >= range.start && k < range.end);
        }

        let cur = self.index;
        if cur < len {
            let key = &keys[cur];
            if key < range.start {
                let linear_hi = (cur + Self::LINEAR_LOOKAHEAD).min(len);
                let mut idx = cur + 1;
                while idx < linear_hi {
                    if &keys[idx] >= range.start {
                        self.index = idx;
                        return &keys[idx] < range.end;
                    }
                    idx += 1;
                }
                if idx == len {
                    self.index = len;
                    return false;
                }
                let idx = Self::gallop_forward(keys, idx, range.start);
                self.index = idx;
                return idx < len && &keys[idx] < range.end;
            }
            if key < range.end {
                return true;
            }
            if cur == 0 || &keys[cur - 1] < range.start {
                return false;
            }
            let idx = Self::gallop_backward(keys, cur - 1, range.start);
            self.index = idx;
            return &keys[idx] < range.end;
        }

        if &keys[len - 1] < range.start {
            return false;
        }
        let idx = Self::gallop_backward(keys, len - 1, range.start);
        self.index = idx;
        &keys[idx] < range.end
    }

    /// Returns `true` if any key in the set is at or after `start`.
    #[inline]
    pub fn contains_from(&mut self, start: &Nibbles) -> bool {
        if self.all {
            return true
        }

        let keys = self.keys.as_deref().map(Vec::as_slice).unwrap_or_default();
        keys.last().is_some_and(|last| last >= start)
    }

    const LINEAR_LOOKAHEAD: usize = 32;
    const LINEAR_BACKWARD: usize = 8;

    /// Exponential forward galloping search for the first index `i >= start` with
    /// `keys[i] >= target`, returning `keys.len()` if none exists.
    ///
    /// Kept out-of-line so hot sequential trie traversals in [`Self::contains`] and
    /// [`Self::contains_range`] remain compact in instruction cache. Doubling starts at
    /// `step = 2` immediately past `start` to avoid any slowdown cliff at `LINEAR_LOOKAHEAD + 1`.
    #[inline(never)]
    fn gallop_forward(keys: &[Nibbles], start: usize, target: &Nibbles) -> usize {
        let len = keys.len();
        if start >= len {
            return len;
        }
        if &keys[start] >= target {
            return start;
        }
        let mut step = 2usize;
        let mut lo = start + 1;
        let mut hi = (lo + step).min(len);
        while hi < len && &keys[hi] < target {
            lo = hi + 1;
            step <<= 1;
            hi = (lo + step).min(len);
        }
        lo + keys[lo..hi].partition_point(|k| k < target)
    }

    /// Bounded backward linear lookback followed by exponential backward galloping search
    /// for the first index `i <= hi_inclusive` with `keys[i] >= target`.
    ///
    /// Caller guarantees `hi_inclusive < keys.len()` and `&keys[hi_inclusive] >= target`.
    #[inline(never)]
    fn gallop_backward(keys: &[Nibbles], hi_inclusive: usize, target: &Nibbles) -> usize {
        let linear_lo = hi_inclusive.saturating_sub(Self::LINEAR_BACKWARD);
        let mut idx = hi_inclusive;
        while idx > linear_lo && &keys[idx - 1] >= target {
            idx -= 1;
        }
        if idx == 0 || &keys[idx - 1] < target {
            return idx;
        }
        let mut step = 2usize;
        let mut hi = idx;
        let mut lo = hi.saturating_sub(step);
        while lo > 0 && &keys[lo] >= target {
            hi = lo;
            step <<= 1;
            lo = hi.saturating_sub(step);
        }
        lo + keys[lo..hi].partition_point(|k| k < target)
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

    #[test]
    fn test_prefix_set_past_end_strides_and_oscillating_equivalence() {
        let keys: Vec<Nibbles> = (0u64..128)
            .map(|i| {
                let mut bytes = [0u8; 32];
                bytes[0] = ((i * 2) & 0xef) as u8;
                bytes[1] = (i.wrapping_mul(37) & 0xff) as u8;
                bytes[31] = i as u8;
                Nibbles::unpack(B256::from(bytes))
            })
            .collect();
        let mut ps = PrefixSetMut::from(keys).freeze();
        let sorted = ps.slice().to_vec();

        // Forward and backward strides crossing LINEAR_BACKWARD (8) and LINEAR_LOOKAHEAD (32)
        for step in [1usize, 2, 3, 4, 6, 8, 12, 13, 31, 32, 33, 34, 64] {
            let mut walk = ps.clone();
            for i in (0..sorted.len()).step_by(step) {
                let p = sorted[i].slice(..6);
                assert!(walk.contains(&p));
                let next_p = if i + 1 < sorted.len() {
                    sorted[i + 1]
                } else {
                    Nibbles::from_nibbles([0xf, 0xf])
                };
                assert_eq!(
                    walk.contains_range(&p..&next_p),
                    sorted.iter().any(|k| k >= &p && k < &next_p)
                );
            }
            for i in (0..sorted.len()).step_by(step).rev() {
                let p = sorted[i].slice(..6);
                assert!(walk.contains(&p));
            }
        }

        // Repeated past-end queries advance cursor to len and stay O(1) without breaking later
        // rewinds
        let past_a = Nibbles::from_nibbles([0xf, 0x0]);
        let past_b = Nibbles::from_nibbles([0xf, 0xf]);
        assert!(!ps.contains(&past_a));
        assert_eq!(ps.index, sorted.len());
        assert!(!ps.contains(&past_b));
        assert!(!ps.contains_from(&past_a));
        assert!(!ps.contains_range(&past_a..&past_b));

        // Oscillate between beginning, middle, end, past-end, empty prefix, and degenerate ranges
        let probes = [
            Nibbles::default(),
            sorted[0].slice(..2),
            sorted[sorted.len() - 1].slice(..3),
            past_a,
            sorted[17].slice(..4),
            sorted[16].slice(..4),
            sorted[99].slice(..6),
            Nibbles::from_nibbles([0x0, 0x0, 0x0]),
            past_b,
            sorted[1].slice(..1),
        ];
        for p in &probes {
            let expected = sorted.iter().any(|k| k.starts_with(p));
            assert_eq!(ps.contains(p), expected, "contains mismatch for {p:?}");
            let expected_from = sorted.iter().any(|k| k >= p);
            assert_eq!(ps.contains_from(p), expected_from, "contains_from mismatch for {p:?}");
        }
        for s in &probes {
            for e in &probes {
                let expected_range = sorted.iter().any(|k| k >= s && k < e);
                assert_eq!(
                    ps.contains_range(s..e),
                    expected_range,
                    "contains_range mismatch for {s:?}..{e:?}"
                );
            }
        }

        // Singleton (P=1) fast path equivalence
        let single_key = sorted[17];
        let mut single = PrefixSetMut::from([single_key]).freeze();
        for p in &probes {
            assert_eq!(single.contains(p), single_key.starts_with(p));
            assert_eq!(single.contains_from(p), single_key >= *p);
        }
        for s in &probes {
            for e in &probes {
                assert_eq!(single.contains_range(s..e), single_key >= *s && single_key < *e);
            }
        }

        // Empty set and all_paths edge cases (including start >= end)
        let mut empty = PrefixSet::default();
        assert!(!empty.contains(&Nibbles::default()));
        assert!(!empty.contains_from(&Nibbles::default()));
        assert!(!empty.contains_range(&past_a..&past_b));

        let mut all = PrefixSet::all_paths();
        assert!(all.contains(&past_b));
        assert!(all.contains_from(&past_b));
        assert!(all.contains_range(&past_b..&past_a));
    }
}
