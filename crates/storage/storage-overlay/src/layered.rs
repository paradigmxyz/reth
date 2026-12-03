//! Zero-merge multi-layer state trie overlay and stacked overlay cursors.
//!
//! Instead of eagerly k-way merging every in-memory block's `TrieUpdatesSorted` and
//! `HashedPostStateSorted` (or cached single-block changesets) on overlay construction,
//! `LayeredTrieInput` retains the immutable sorted layers in precedence order (newest/highest
//! precedence first) and merges them lazily on the fly inside `LayeredTrieCursor` and
//! `LayeredHashedCursor`.

use alloy_primitives::{map::B256Map, B256, U256};
use reth_primitives_traits::Account;
use reth_storage_errors::db::DatabaseError;
use reth_trie::{
    hashed_cursor::{HashedCursor, HashedCursorFactory, HashedStorageCursor},
    prefix_set::TriePrefixSetsMut,
    trie_cursor::{TrieCursor, TrieCursorFactory, TrieStorageCursor},
    updates::TrieUpdatesSorted,
    BranchNodeCompact, HashedPostStateSorted, Nibbles, TrieInputSorted,
};
use std::{
    cmp::Ordering,
    fmt::Debug,
    ops::Bound,
    sync::{Arc, OnceLock},
};

/// Maximum number of unmerged layers tracked directly by a `u64` active bitmask.
pub(crate) const MAX_DIRECT_LAYERS: usize = 64;

/// Multi-layer state trie overlay holding immutable sorted layers ordered highest-precedence first.
#[derive(Debug)]
pub(crate) struct LayeredTrieInput {
    /// Non-empty trie node layers ordered highest-precedence first (index 0 wins ties).
    pub(crate) node_layers: Vec<Arc<TrieUpdatesSorted>>,
    /// Non-empty hashed state layers ordered highest-precedence first (index 0 wins ties).
    pub(crate) state_layers: Vec<Arc<HashedPostStateSorted>>,
    /// Prefix sets (empty whenever `trie_changesets == true` or no reverts are required).
    pub(crate) prefix_sets: TriePrefixSetsMut,
    /// Lazy per-contract presence bitmask across `node_layers` (populated on demand when many
    /// storage tries are queried).
    storage_trie_index: OnceLock<B256Map<u64>>,
    /// Lazy per-contract presence bitmask across `state_layers` (populated on demand when many
    /// storage cursors are queried).
    storage_state_index: OnceLock<B256Map<u64>>,
    /// Materialized flat `TrieInputSorted`, computed lazily only if a caller invokes
    /// `StateTrieOverlay::input()`.
    materialized: OnceLock<TrieInputSorted>,
}

impl Default for LayeredTrieInput {
    fn default() -> Self {
        Self {
            node_layers: Vec::new(),
            state_layers: Vec::new(),
            prefix_sets: TriePrefixSetsMut::default(),
            storage_trie_index: OnceLock::new(),
            storage_state_index: OnceLock::new(),
            materialized: OnceLock::new(),
        }
    }
}

impl LayeredTrieInput {
    /// Creates a layered input from highest-precedence-first layers, collapsing if > 64 layers.
    pub(crate) fn new(
        mut node_layers: Vec<Arc<TrieUpdatesSorted>>,
        mut state_layers: Vec<Arc<HashedPostStateSorted>>,
        prefix_sets: TriePrefixSetsMut,
    ) -> Self {
        node_layers.retain(|l| !l.is_empty());
        state_layers.retain(|l| !l.is_empty());
        if node_layers.len() > MAX_DIRECT_LAYERS {
            let merged = Arc::new(TrieUpdatesSorted::merge_slice(&node_layers));
            node_layers = if merged.is_empty() { Vec::new() } else { vec![merged] };
        }
        if state_layers.len() > MAX_DIRECT_LAYERS {
            let merged = Arc::new(HashedPostStateSorted::merge_slice(&state_layers));
            state_layers = if merged.is_empty() { Vec::new() } else { vec![merged] };
        }
        Self {
            node_layers,
            state_layers,
            prefix_sets,
            storage_trie_index: OnceLock::new(),
            storage_state_index: OnceLock::new(),
            materialized: OnceLock::new(),
        }
    }

    /// Wraps an already-materialized `TrieInputSorted` with zero extra work.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn from_flat(input: TrieInputSorted) -> Self {
        let mut node_layers = Vec::new();
        if !input.nodes.is_empty() {
            node_layers.push(Arc::clone(&input.nodes));
        }
        let mut state_layers = Vec::new();
        if !input.state.is_empty() {
            state_layers.push(Arc::clone(&input.state));
        }
        let prefix_sets = input.prefix_sets.clone();
        let materialized = OnceLock::new();
        let _ = materialized.set(input);
        Self {
            node_layers,
            state_layers,
            prefix_sets,
            storage_trie_index: OnceLock::new(),
            storage_state_index: OnceLock::new(),
            materialized,
        }
    }

    /// Returns a new `LayeredTrieInput` with `block_nodes` / `block_state` prepended as highest
    /// precedence (used for `ExtendCached`).
    pub(crate) fn prepend_block(
        &self,
        block_nodes: Arc<TrieUpdatesSorted>,
        block_state: Arc<HashedPostStateSorted>,
    ) -> Self {
        let mut node_layers = Vec::with_capacity(self.node_layers.len() + 1);
        if !block_nodes.is_empty() {
            node_layers.push(block_nodes);
        }
        node_layers.extend(self.node_layers.iter().cloned());

        let mut state_layers = Vec::with_capacity(self.state_layers.len() + 1);
        if !block_state.is_empty() {
            state_layers.push(block_state);
        }
        state_layers.extend(self.state_layers.iter().cloned());

        Self::new(node_layers, state_layers, self.prefix_sets.clone())
    }

    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn is_nodes_empty(&self) -> bool {
        self.node_layers.is_empty()
    }

    #[inline]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn is_state_empty(&self) -> bool {
        self.state_layers.is_empty()
    }

    #[inline]
    pub(crate) fn total_nodes_len(&self) -> usize {
        self.node_layers.iter().map(|n| n.total_len()).sum()
    }

    #[inline]
    pub(crate) fn total_state_len(&self) -> usize {
        self.state_layers.iter().map(|s| s.total_len()).sum()
    }

    /// Materializes the flat `TrieInputSorted` lazily on demand.
    pub(crate) fn materialize(&self) -> &TrieInputSorted {
        self.materialized.get_or_init(|| {
            let nodes = match self.node_layers.len() {
                0 => Arc::default(),
                1 => Arc::clone(&self.node_layers[0]),
                _ => Arc::new(TrieUpdatesSorted::merge_slice(&self.node_layers)),
            };
            let state = match self.state_layers.len() {
                0 => Arc::default(),
                1 => Arc::clone(&self.state_layers[0]),
                _ => Arc::new(HashedPostStateSorted::merge_slice(&self.state_layers)),
            };
            TrieInputSorted::new(nodes, state, self.prefix_sets.clone())
        })
    }

    /// Returns the lazily built bitmask index of `node_layers` per storage address.
    #[inline]
    pub(crate) fn storage_trie_index(&self) -> &B256Map<u64> {
        self.storage_trie_index.get_or_init(|| {
            let cap =
                self.node_layers.iter().map(|l| l.storage_tries_ref().len()).max().unwrap_or(0) * 2;
            let mut map = B256Map::with_capacity_and_hasher(cap, Default::default());
            for (i, layer) in self.node_layers.iter().enumerate() {
                let bit = 1u64 << i;
                for (&addr, s) in layer.storage_tries_ref() {
                    if !s.storage_nodes_ref().is_empty() {
                        *map.entry(addr).or_insert(0) |= bit;
                    }
                }
            }
            map
        })
    }

    /// Returns the lazily built bitmask index of `state_layers` per storage address.
    #[inline]
    pub(crate) fn storage_state_index(&self) -> &B256Map<u64> {
        self.storage_state_index.get_or_init(|| {
            let cap = self.state_layers.iter().map(|l| l.storages.len()).max().unwrap_or(0) * 2;
            let mut map = B256Map::with_capacity_and_hasher(cap, Default::default());
            for (i, layer) in self.state_layers.iter().enumerate() {
                let bit = 1u64 << i;
                for (&addr, s) in &layer.storages {
                    if !s.storage_slots_ref().is_empty() {
                        *map.entry(addr).or_insert(0) |= bit;
                    }
                }
            }
            map
        })
    }
}

/// Logical cursor position tracking, mirroring `reth_trie::cursor_position::CursorPosition`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorPosition<K> {
    Unseeked,
    Positioned { key: K, lower_bound: Bound<K> },
    NoCurrent { lower_bound: Bound<K> },
}

impl<K: Copy + Ord + Debug> CursorPosition<K> {
    #[inline]
    const fn key(&self) -> Option<K> {
        match self {
            Self::Positioned { key, .. } => Some(*key),
            Self::Unseeked | Self::NoCurrent { .. } => None,
        }
    }

    #[inline]
    const fn lower_bound(&self) -> Bound<K> {
        match self {
            Self::Unseeked => Bound::Unbounded,
            Self::Positioned { lower_bound, .. } | Self::NoCurrent { lower_bound } => *lower_bound,
        }
    }

    #[inline]
    const fn set_lower_bound(&mut self, lower_bound: Bound<K>) {
        *self = match self.key() {
            Some(key) => Self::Positioned { key, lower_bound },
            None => Self::NoCurrent { lower_bound },
        };
    }

    #[inline]
    const fn set_key(&mut self, key: Option<K>) {
        let lower_bound = self.lower_bound();
        *self = match key {
            Some(key) => Self::Positioned { key, lower_bound },
            None => Self::NoCurrent { lower_bound },
        };
    }

    #[inline]
    fn must_rewind(&self, key: K) -> bool {
        match self.lower_bound() {
            Bound::Included(lower) => key < lower,
            Bound::Excluded(lower) => key <= lower,
            Bound::Unbounded => false,
        }
    }
}

#[derive(Debug)]
enum DbCursorState<K, V> {
    NeedsPosition,
    Positioned((K, V)),
    Exhausted,
}

impl<K, V> DbCursorState<K, V> {
    #[inline]
    const fn entry(&self) -> Option<&(K, V)> {
        match self {
            Self::Positioned(entry) => Some(entry),
            Self::NeedsPosition | Self::Exhausted => None,
        }
    }

    #[inline]
    fn set_entry(&mut self, entry: Option<(K, V)>) {
        *self = match entry {
            Some(entry) => Self::Positioned(entry),
            None => Self::Exhausted,
        };
    }
}

// ============================================================================
// Nibbles multi-layer forward cursor
// ============================================================================

#[inline]
fn nibbles_prefix(n: &Nibbles) -> u64 {
    let mut copy = *n;
    let top = copy.as_mut_uint_unchecked().as_limbs()[3];
    (top & !0xFF) | (n.len().min(15) as u64)
}

#[inline]
fn cmp_nibbles_with_prefix(k: &Nibbles, target: &Nibbles, target_prefix: u64) -> Ordering {
    let kp = nibbles_prefix(k);
    if kp == target_prefix {
        if (kp & 0xF) == 15 {
            k.cmp(target)
        } else {
            Ordering::Equal
        }
    } else {
        kp.cmp(&target_prefix)
    }
}

#[inline]
fn cmp_nibbles_pair(a: &Nibbles, pa: u64, b: &Nibbles, pb: u64) -> Ordering {
    if pa == pb {
        if (pa & 0xF) == 15 {
            a.cmp(b)
        } else {
            Ordering::Equal
        }
    } else {
        pa.cmp(&pb)
    }
}

type TrieEntry = (Nibbles, Option<BranchNodeCompact>);

#[inline]
fn gallop_seek_nibbles(entries: &[TrieEntry], mut i: usize, key: &Nibbles, kp: u64) -> usize {
    let len = entries.len();
    let lin_end = (i + 4).min(len);
    i += 1;
    while i < lin_end {
        if cmp_nibbles_with_prefix(&entries[i].0, key, kp) != Ordering::Less {
            return i;
        }
        i += 1;
    }
    if i >= len {
        return len;
    }
    let mut step = 4usize;
    let mut lo = i;
    while i < len && cmp_nibbles_with_prefix(&entries[i].0, key, kp) == Ordering::Less {
        lo = i + 1;
        step <<= 1;
        i = i.saturating_add(step);
    }
    let hi = i.min(len);
    lo + entries[lo..hi]
        .partition_point(|(k, _)| cmp_nibbles_with_prefix(k, key, kp) == Ordering::Less)
}

#[inline]
fn gallop_first_after_nibbles(
    entries: &[TrieEntry],
    mut i: usize,
    key: &Nibbles,
    kp: u64,
) -> usize {
    let len = entries.len();
    let lin_end = (i + 4).min(len);
    i += 1;
    while i < lin_end {
        if cmp_nibbles_with_prefix(&entries[i].0, key, kp) == Ordering::Greater {
            return i;
        }
        i += 1;
    }
    if i >= len {
        return len;
    }
    let mut step = 4usize;
    let mut lo = i;
    while i < len && cmp_nibbles_with_prefix(&entries[i].0, key, kp) != Ordering::Greater {
        lo = i + 1;
        step <<= 1;
        i = i.saturating_add(step);
    }
    let hi = i.min(len);
    lo + entries[lo..hi]
        .partition_point(|(k, _)| cmp_nibbles_with_prefix(k, key, kp) != Ordering::Greater)
}

#[derive(Debug)]
struct PackedMultiNibbles<'a> {
    slices: [&'a [TrieEntry]; MAX_DIRECT_LAYERS],
    idxs: [usize; MAX_DIRECT_LAYERS],
    prefixes: [u64; MAX_DIRECT_LAYERS],
    active_mask: u64,
    len: u8,
    winner: u8,
}

impl<'a> PackedMultiNibbles<'a> {
    const fn new() -> Self {
        Self {
            slices: [&[]; MAX_DIRECT_LAYERS],
            idxs: [0; MAX_DIRECT_LAYERS],
            prefixes: [0; MAX_DIRECT_LAYERS],
            active_mask: 0,
            len: 0,
            winner: 0,
        }
    }

    #[inline]
    fn init_from_slices(&mut self, slices: impl IntoIterator<Item = &'a [TrieEntry]>) {
        self.len = 0;
        self.active_mask = 0;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        let mut has_best = false;
        for slice in slices {
            if slice.is_empty() {
                continue;
            }
            let i = self.len as usize;
            debug_assert!(i < MAX_DIRECT_LAYERS);
            self.slices[i] = slice;
            self.idxs[i] = 0;
            let p = nibbles_prefix(&slice[0].0);
            self.prefixes[i] = p;
            self.active_mask |= 1u64 << i;
            if !has_best ||
                p < best_p ||
                (p == best_p &&
                    (p & 0xF) == 15 &&
                    slice[0].0 < self.slices[best_i as usize][0].0)
            {
                has_best = true;
                best_p = p;
                best_i = i as u8;
            }
            self.len += 1;
        }
        self.winner = best_i;
    }

    #[inline]
    fn reset(&mut self) {
        let len = self.len as usize;
        self.active_mask = 0;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        for i in 0..len {
            self.idxs[i] = 0;
            let slice = self.slices[i];
            let p = nibbles_prefix(&slice[0].0);
            self.prefixes[i] = p;
            self.active_mask |= 1u64 << i;
            if i == 0 ||
                p < best_p ||
                (p == best_p &&
                    (p & 0xF) == 15 &&
                    slice[0].0 < self.slices[best_i as usize][0].0)
            {
                best_p = p;
                best_i = i as u8;
            }
        }
        self.winner = best_i;
    }

    #[inline]
    const fn current(&self) -> Option<&'a TrieEntry> {
        if self.active_mask == 0 {
            None
        } else {
            let w = self.winner as usize;
            Some(&self.slices[w][self.idxs[w]])
        }
    }

    #[inline]
    fn seek(&mut self, target: &Nibbles) -> Option<&'a TrieEntry> {
        if self.active_mask == 0 {
            return None;
        }
        let tp = nibbles_prefix(target);
        let w = self.winner as usize;
        if cmp_nibbles_pair(&self.slices[w][self.idxs[w]].0, self.prefixes[w], target, tp) !=
            Ordering::Less
        {
            return Some(&self.slices[w][self.idxs[w]]);
        }
        let mut m = self.active_mask;
        let mut new_mask = self.active_mask;
        let mut has_best = false;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        let tp_inexact = (tp & 0xF) == 15;
        while m != 0 {
            let i = m.trailing_zeros() as usize;
            m &= m - 1;
            let mut p = self.prefixes[i];
            let mut idx = self.idxs[i];
            let slice = self.slices[i];
            if p < tp || (p == tp && tp_inexact && slice[idx].0 < *target) {
                idx = gallop_seek_nibbles(slice, idx, target, tp);
                if idx >= slice.len() {
                    new_mask &= !(1u64 << i);
                    continue;
                }
                self.idxs[i] = idx;
                p = nibbles_prefix(&slice[idx].0);
                self.prefixes[i] = p;
            }
            if !has_best ||
                p < best_p ||
                (p == best_p &&
                    (p & 0xF) == 15 &&
                    slice[idx].0 < self.slices[best_i as usize][self.idxs[best_i as usize]].0)
            {
                has_best = true;
                best_p = p;
                best_i = i as u8;
            }
        }
        self.active_mask = new_mask;
        self.winner = best_i;
        if new_mask == 0 {
            None
        } else {
            Some(&self.slices[best_i as usize][self.idxs[best_i as usize]])
        }
    }

    #[inline]
    fn first_after(&mut self, target: &Nibbles) -> Option<&'a TrieEntry> {
        if self.active_mask == 0 {
            return None;
        }
        let tp = nibbles_prefix(target);
        let w = self.winner as usize;
        if cmp_nibbles_pair(&self.slices[w][self.idxs[w]].0, self.prefixes[w], target, tp) ==
            Ordering::Greater
        {
            return Some(&self.slices[w][self.idxs[w]]);
        }
        let mut m = self.active_mask;
        let mut new_mask = self.active_mask;
        let mut has_best = false;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        let tp_exact = (tp & 0xF) != 15;
        while m != 0 {
            let i = m.trailing_zeros() as usize;
            m &= m - 1;
            let mut p = self.prefixes[i];
            let mut idx = self.idxs[i];
            let slice = self.slices[i];
            if p < tp || (p == tp && (tp_exact || slice[idx].0 <= *target)) {
                idx = gallop_first_after_nibbles(slice, idx, target, tp);
                if idx >= slice.len() {
                    new_mask &= !(1u64 << i);
                    continue;
                }
                self.idxs[i] = idx;
                p = nibbles_prefix(&slice[idx].0);
                self.prefixes[i] = p;
            }
            if !has_best ||
                p < best_p ||
                (p == best_p &&
                    (p & 0xF) == 15 &&
                    slice[idx].0 < self.slices[best_i as usize][self.idxs[best_i as usize]].0)
            {
                has_best = true;
                best_p = p;
                best_i = i as u8;
            }
        }
        self.active_mask = new_mask;
        self.winner = best_i;
        if new_mask == 0 {
            None
        } else {
            Some(&self.slices[best_i as usize][self.idxs[best_i as usize]])
        }
    }
}

#[derive(Debug)]
enum MultiLayerNibblesCursor<'a> {
    Empty,
    Single { entries: &'a [TrieEntry], idx: usize },
    Multi(Box<PackedMultiNibbles<'a>>),
}

impl<'a> MultiLayerNibblesCursor<'a> {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Single { entries, .. } => entries.is_empty(),
            Self::Multi(m) => m.len == 0,
        }
    }

    #[inline]
    fn current(&self) -> Option<&'a TrieEntry> {
        match self {
            Self::Empty => None,
            Self::Single { entries, idx } => entries.get(*idx),
            Self::Multi(m) => m.current(),
        }
    }

    #[inline]
    fn reset(&mut self) {
        match self {
            Self::Empty => {}
            Self::Single { idx, .. } => *idx = 0,
            Self::Multi(m) => m.reset(),
        }
    }

    #[inline]
    fn seek(&mut self, key: &Nibbles) -> Option<&'a TrieEntry> {
        match self {
            Self::Empty => None,
            Self::Single { entries, idx } => {
                let len = entries.len();
                let i = *idx;
                if i >= len {
                    return None;
                }
                let kp = nibbles_prefix(key);
                if cmp_nibbles_with_prefix(&entries[i].0, key, kp) != Ordering::Less {
                    return Some(&entries[i]);
                }
                *idx = gallop_seek_nibbles(entries, i, key, kp);
                entries.get(*idx)
            }
            Self::Multi(m) => m.seek(key),
        }
    }

    #[inline]
    fn first_after(&mut self, key: &Nibbles) -> Option<&'a TrieEntry> {
        match self {
            Self::Empty => None,
            Self::Single { entries, idx } => {
                let len = entries.len();
                let i = *idx;
                if i >= len {
                    return None;
                }
                let kp = nibbles_prefix(key);
                if cmp_nibbles_with_prefix(&entries[i].0, key, kp) == Ordering::Greater {
                    return Some(&entries[i]);
                }
                *idx = gallop_first_after_nibbles(entries, i, key, kp);
                entries.get(*idx)
            }
            Self::Multi(m) => m.first_after(key),
        }
    }
}

// ============================================================================
// LayeredTrieCursorFactory & LayeredTrieCursor
// ============================================================================

/// Trie cursor factory layering a `LayeredTrieInput` on top of a database trie cursor factory.
#[derive(Clone, Debug)]
pub(crate) struct LayeredTrieCursorFactory<'a, T> {
    cursor_factory: T,
    layered: &'a LayeredTrieInput,
}

impl<'a, T> LayeredTrieCursorFactory<'a, T> {
    #[inline]
    pub(crate) const fn new(cursor_factory: T, layered: &'a LayeredTrieInput) -> Self {
        Self { cursor_factory, layered }
    }
}

impl<'a, T: TrieCursorFactory> TrieCursorFactory for LayeredTrieCursorFactory<'a, T> {
    type AccountTrieCursor<'cursor>
        = LayeredTrieCursor<'a, T::AccountTrieCursor<'cursor>>
    where
        Self: 'cursor;
    type StorageTrieCursor<'cursor>
        = LayeredTrieCursor<'a, T::StorageTrieCursor<'cursor>>
    where
        Self: 'cursor;

    fn account_trie_cursor(&self) -> Result<Self::AccountTrieCursor<'_>, DatabaseError> {
        let cursor = self.cursor_factory.account_trie_cursor()?;
        Ok(LayeredTrieCursor::new_account(cursor, self.layered))
    }

    fn storage_trie_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageTrieCursor<'_>, DatabaseError> {
        let cursor = self.cursor_factory.storage_trie_cursor(hashed_address)?;
        Ok(LayeredTrieCursor::new_storage(cursor, self.layered, hashed_address))
    }
}

const STORAGE_INDEX_THRESHOLD: u32 = 8;

/// Trie cursor merging `LayeredTrieInput` layers on the fly over a database `TrieCursor`.
#[derive(Debug)]
pub(crate) struct LayeredTrieCursor<'a, C> {
    cursor: C,
    db_cursor_state: DbCursorState<Nibbles, BranchNodeCompact>,
    in_memory_cursor: MultiLayerNibblesCursor<'a>,
    /// Reusable heap buffer for `Multi` mode across `set_hashed_address` calls.
    reusable_multi: Option<Box<PackedMultiNibbles<'a>>>,
    position: CursorPosition<Nibbles>,
    layered: &'a LayeredTrieInput,
    storage_lookups: u32,
}

impl<'a, C> LayeredTrieCursor<'a, C> {
    pub(crate) fn new_account(cursor: C, layered: &'a LayeredTrieInput) -> Self {
        let mut non_empty = [(&[][..]); MAX_DIRECT_LAYERS];
        let mut count = 0usize;
        for layer in &layered.node_layers {
            let s = layer.account_nodes_ref();
            if !s.is_empty() {
                non_empty[count] = s;
                count += 1;
            }
        }
        let in_memory_cursor = match count {
            0 => MultiLayerNibblesCursor::Empty,
            1 => MultiLayerNibblesCursor::Single { entries: non_empty[0], idx: 0 },
            _ => {
                let mut m = Box::new(PackedMultiNibbles::new());
                m.init_from_slices(non_empty[..count].iter().copied());
                MultiLayerNibblesCursor::Multi(m)
            }
        };
        Self {
            cursor,
            db_cursor_state: DbCursorState::NeedsPosition,
            in_memory_cursor,
            reusable_multi: None,
            position: CursorPosition::Unseeked,
            layered,
            storage_lookups: 0,
        }
    }

    pub(crate) fn new_storage(
        cursor: C,
        layered: &'a LayeredTrieInput,
        hashed_address: B256,
    ) -> Self {
        let mut this = Self {
            cursor,
            db_cursor_state: DbCursorState::NeedsPosition,
            in_memory_cursor: MultiLayerNibblesCursor::Empty,
            reusable_multi: None,
            position: CursorPosition::Unseeked,
            layered,
            storage_lookups: 0,
        };
        this.load_storage_overlay(hashed_address);
        this
    }

    #[inline]
    fn load_storage_overlay(&mut self, hashed_address: B256) {
        // Stash any existing Multi box for reuse so switching addresses never reallocates.
        let prev = std::mem::replace(&mut self.in_memory_cursor, MultiLayerNibblesCursor::Empty);
        if let MultiLayerNibblesCursor::Multi(b) = prev {
            self.reusable_multi = Some(b);
        }

        let layers = &self.layered.node_layers;
        let k = layers.len();
        if k == 0 {
            return;
        }
        if k == 1 {
            if let Some(s) = layers[0].storage_tries_ref().get(&hashed_address) {
                let nodes = s.storage_nodes_ref();
                if !nodes.is_empty() {
                    self.in_memory_cursor =
                        MultiLayerNibblesCursor::Single { entries: nodes, idx: 0 };
                }
            }
            return;
        }

        self.storage_lookups = self.storage_lookups.saturating_add(1);
        let mut non_empty = [(&[][..]); MAX_DIRECT_LAYERS];
        let mut count = 0usize;

        if self.storage_lookups >= STORAGE_INDEX_THRESHOLD ||
            self.layered.storage_trie_index.get().is_some()
        {
            let index = self.layered.storage_trie_index();
            let Some(&mask) = index.get(&hashed_address) else {
                return;
            };
            let mut m = mask;
            while m != 0 {
                let i = m.trailing_zeros() as usize;
                m &= m - 1;
                if let Some(s) = layers[i].storage_tries_ref().get(&hashed_address) {
                    let nodes = s.storage_nodes_ref();
                    if !nodes.is_empty() {
                        non_empty[count] = nodes;
                        count += 1;
                    }
                }
            }
        } else {
            for layer in layers {
                if let Some(s) = layer.storage_tries_ref().get(&hashed_address) {
                    let nodes = s.storage_nodes_ref();
                    if !nodes.is_empty() {
                        non_empty[count] = nodes;
                        count += 1;
                    }
                }
            }
        }

        match count {
            0 => {}
            1 => {
                self.in_memory_cursor =
                    MultiLayerNibblesCursor::Single { entries: non_empty[0], idx: 0 };
            }
            _ => {
                let mut m = self
                    .reusable_multi
                    .take()
                    .unwrap_or_else(|| Box::new(PackedMultiNibbles::new()));
                m.init_from_slices(non_empty[..count].iter().copied());
                self.in_memory_cursor = MultiLayerNibblesCursor::Multi(m);
            }
        }
    }
}

impl<C: TrieCursor> LayeredTrieCursor<'_, C> {
    fn cursor_seek(&mut self, key: Nibbles) -> Result<(), DatabaseError> {
        let should_seek = match &self.db_cursor_state {
            DbCursorState::NeedsPosition => true,
            DbCursorState::Positioned((entry_key, _)) => entry_key < &key,
            DbCursorState::Exhausted => false,
        };
        if should_seek {
            let entry = self.cursor.seek(key).inspect_err(|_| self.reset())?;
            self.db_cursor_state.set_entry(entry);
        }
        Ok(())
    }

    fn cursor_next(&mut self) -> Result<(), DatabaseError> {
        if matches!(self.db_cursor_state, DbCursorState::Positioned(_)) {
            let entry = self.cursor.next().inspect_err(|_| self.reset())?;
            self.db_cursor_state.set_entry(entry);
        }
        Ok(())
    }

    fn choose_next_entry(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        loop {
            let db_key = self.db_cursor_state.entry().map(|(k, _)| k);
            match self.in_memory_cursor.current() {
                Some((mem_key, None)) if db_key.is_none_or(|db_key| mem_key < db_key) => {
                    let mem_key = *mem_key;
                    self.in_memory_cursor.first_after(&mem_key);
                }
                Some((mem_key, None)) if db_key == Some(mem_key) => {
                    let mem_key = *mem_key;
                    self.in_memory_cursor.first_after(&mem_key);
                    self.cursor_next()?;
                }
                Some((mem_key, Some(node))) if db_key.is_none_or(|db_key| mem_key <= db_key) => {
                    return Ok(Some((*mem_key, node.clone())));
                }
                _ => return Ok(self.db_cursor_state.entry().cloned()),
            }
        }
    }

    #[inline]
    fn prepare_seek(&mut self, key: Nibbles) {
        if self.position.must_rewind(key) {
            self.reset();
        }
        self.position.set_lower_bound(Bound::Included(key));
    }
}

impl<C: TrieCursor> TrieCursor for LayeredTrieCursor<'_, C> {
    fn seek_exact(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.prepare_seek(key);
        if self.in_memory_cursor.is_empty() {
            self.cursor_seek(key)?;
            let entry = match self.db_cursor_state.entry() {
                Some((db_key, node)) if db_key == &key => Some((key, node.clone())),
                _ => None,
            };
            self.position.set_key(entry.as_ref().map(|e| e.0));
            return Ok(entry);
        }
        let mem_entry = self.in_memory_cursor.seek(&key);
        if let Some((mem_key, entry_inner)) = mem_entry &&
            *mem_key == key
        {
            if matches!(&self.db_cursor_state, DbCursorState::Positioned((db_key, _)) if db_key < &key)
            {
                self.db_cursor_state = DbCursorState::NeedsPosition;
            }
            let entry = entry_inner.clone().map(|node| (key, node));
            self.position.set_key(entry.as_ref().map(|e| e.0));
            return Ok(entry);
        }
        self.cursor_seek(key)?;
        let entry = match self.db_cursor_state.entry() {
            Some((db_key, node)) if db_key == &key => Some((key, node.clone())),
            _ => None,
        };
        self.position.set_key(entry.as_ref().map(|e| e.0));
        Ok(entry)
    }

    fn seek(
        &mut self,
        key: Nibbles,
    ) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        self.prepare_seek(key);
        if self.in_memory_cursor.is_empty() {
            self.cursor_seek(key)?;
            let entry = self.db_cursor_state.entry().cloned();
            self.position.set_key(entry.as_ref().map(|e| e.0));
            return Ok(entry);
        }
        let mem_entry = self.in_memory_cursor.seek(&key);
        if let Some((mem_key, Some(node))) = mem_entry &&
            *mem_key == key
        {
            if matches!(&self.db_cursor_state, DbCursorState::Positioned((db_key, _)) if db_key < &key)
            {
                self.db_cursor_state = DbCursorState::NeedsPosition;
            }
            let entry = Some((key, node.clone()));
            self.position.set_key(entry.as_ref().map(|e| e.0));
            return Ok(entry);
        }
        self.cursor_seek(key)?;
        let entry = self.choose_next_entry()?;
        self.position.set_key(entry.as_ref().map(|e| e.0));
        Ok(entry)
    }

    fn next(&mut self) -> Result<Option<(Nibbles, BranchNodeCompact)>, DatabaseError> {
        let Some(last_key) = self.position.key() else {
            return Ok(None);
        };
        self.position.set_lower_bound(Bound::Excluded(last_key));

        if let Some((key, _)) = self.in_memory_cursor.current() &&
            key == &last_key
        {
            self.in_memory_cursor.first_after(&last_key);
        }
        if matches!(self.db_cursor_state, DbCursorState::NeedsPosition) {
            self.cursor_seek(last_key)?;
        }
        if let Some((key, _)) = self.db_cursor_state.entry() &&
            key == &last_key
        {
            self.cursor_next()?;
        }

        let entry = self.choose_next_entry()?;
        self.position.set_key(entry.as_ref().map(|e| e.0));
        Ok(entry)
    }

    fn current(&mut self) -> Result<Option<Nibbles>, DatabaseError> {
        match self.position.key() {
            Some(key) => Ok(Some(key)),
            None => self.cursor.current(),
        }
    }

    fn reset(&mut self) {
        self.cursor.reset();
        self.in_memory_cursor.reset();
        self.db_cursor_state = DbCursorState::NeedsPosition;
        self.position = CursorPosition::Unseeked;
    }
}

impl<C: TrieStorageCursor> TrieStorageCursor for LayeredTrieCursor<'_, C> {
    fn set_hashed_address(&mut self, hashed_address: B256) {
        self.cursor.reset();
        self.cursor.set_hashed_address(hashed_address);
        self.load_storage_overlay(hashed_address);
        self.db_cursor_state = DbCursorState::NeedsPosition;
        self.position = CursorPosition::Unseeked;
    }
}

// ============================================================================
// B256 multi-layer forward cursor
// ============================================================================

#[inline]
const fn b256_prefix(k: &B256) -> u64 {
    u64::from_be_bytes([k.0[0], k.0[1], k.0[2], k.0[3], k.0[4], k.0[5], k.0[6], k.0[7]])
}

#[inline]
fn cmp_b256_with_prefix(k: &B256, target: &B256, target_prefix: u64) -> Ordering {
    let kp = b256_prefix(k);
    if kp == target_prefix {
        k.cmp(target)
    } else {
        kp.cmp(&target_prefix)
    }
}

#[inline]
fn cmp_b256_pair(a: &B256, pa: u64, b: &B256, pb: u64) -> Ordering {
    if pa == pb {
        a.cmp(b)
    } else {
        pa.cmp(&pb)
    }
}

#[inline]
fn gallop_seek_b256<V>(entries: &[(B256, V)], mut i: usize, key: &B256, kp: u64) -> usize {
    let len = entries.len();
    let lin_end = (i + 4).min(len);
    i += 1;
    while i < lin_end {
        if cmp_b256_with_prefix(&entries[i].0, key, kp) != Ordering::Less {
            return i;
        }
        i += 1;
    }
    if i >= len {
        return len;
    }
    let mut step = 4usize;
    let mut lo = i;
    while i < len && cmp_b256_with_prefix(&entries[i].0, key, kp) == Ordering::Less {
        lo = i + 1;
        step <<= 1;
        i = i.saturating_add(step);
    }
    let hi = i.min(len);
    lo + entries[lo..hi]
        .partition_point(|(k, _)| cmp_b256_with_prefix(k, key, kp) == Ordering::Less)
}

#[inline]
fn gallop_first_after_b256<V>(entries: &[(B256, V)], mut i: usize, key: &B256, kp: u64) -> usize {
    let len = entries.len();
    let lin_end = (i + 4).min(len);
    i += 1;
    while i < lin_end {
        if cmp_b256_with_prefix(&entries[i].0, key, kp) == Ordering::Greater {
            return i;
        }
        i += 1;
    }
    if i >= len {
        return len;
    }
    let mut step = 4usize;
    let mut lo = i;
    while i < len && cmp_b256_with_prefix(&entries[i].0, key, kp) != Ordering::Greater {
        lo = i + 1;
        step <<= 1;
        i = i.saturating_add(step);
    }
    let hi = i.min(len);
    lo + entries[lo..hi]
        .partition_point(|(k, _)| cmp_b256_with_prefix(k, key, kp) != Ordering::Greater)
}

#[derive(Debug)]
struct PackedMultiB256<'a, V> {
    slices: [&'a [(B256, V)]; MAX_DIRECT_LAYERS],
    idxs: [usize; MAX_DIRECT_LAYERS],
    prefixes: [u64; MAX_DIRECT_LAYERS],
    active_mask: u64,
    len: u8,
    winner: u8,
}

impl<'a, V> PackedMultiB256<'a, V> {
    const fn new() -> Self {
        Self {
            slices: [&[]; MAX_DIRECT_LAYERS],
            idxs: [0; MAX_DIRECT_LAYERS],
            prefixes: [0; MAX_DIRECT_LAYERS],
            active_mask: 0,
            len: 0,
            winner: 0,
        }
    }

    #[inline]
    fn init_from_slices(&mut self, slices: impl IntoIterator<Item = &'a [(B256, V)]>) {
        self.len = 0;
        self.active_mask = 0;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        let mut has_best = false;
        for slice in slices {
            if slice.is_empty() {
                continue;
            }
            let i = self.len as usize;
            debug_assert!(i < MAX_DIRECT_LAYERS);
            self.slices[i] = slice;
            self.idxs[i] = 0;
            let p = b256_prefix(&slice[0].0);
            self.prefixes[i] = p;
            self.active_mask |= 1u64 << i;
            if !has_best ||
                p < best_p ||
                (p == best_p && slice[0].0 < self.slices[best_i as usize][0].0)
            {
                has_best = true;
                best_p = p;
                best_i = i as u8;
            }
            self.len += 1;
        }
        self.winner = best_i;
    }

    #[inline]
    fn reset(&mut self) {
        let len = self.len as usize;
        self.active_mask = 0;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        for i in 0..len {
            self.idxs[i] = 0;
            let slice = self.slices[i];
            let p = b256_prefix(&slice[0].0);
            self.prefixes[i] = p;
            self.active_mask |= 1u64 << i;
            if i == 0 ||
                p < best_p ||
                (p == best_p && slice[0].0 < self.slices[best_i as usize][0].0)
            {
                best_p = p;
                best_i = i as u8;
            }
        }
        self.winner = best_i;
    }

    #[inline]
    const fn current(&self) -> Option<&'a (B256, V)> {
        if self.active_mask == 0 {
            None
        } else {
            let w = self.winner as usize;
            Some(&self.slices[w][self.idxs[w]])
        }
    }

    #[inline]
    fn seek(&mut self, target: &B256) -> Option<&'a (B256, V)> {
        if self.active_mask == 0 {
            return None;
        }
        let tp = b256_prefix(target);
        let w = self.winner as usize;
        if cmp_b256_pair(&self.slices[w][self.idxs[w]].0, self.prefixes[w], target, tp) !=
            Ordering::Less
        {
            return Some(&self.slices[w][self.idxs[w]]);
        }
        let mut m = self.active_mask;
        let mut new_mask = self.active_mask;
        let mut has_best = false;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        while m != 0 {
            let i = m.trailing_zeros() as usize;
            m &= m - 1;
            let mut p = self.prefixes[i];
            let mut idx = self.idxs[i];
            let slice = self.slices[i];
            if p < tp || (p == tp && slice[idx].0 < *target) {
                idx = gallop_seek_b256(slice, idx, target, tp);
                if idx >= slice.len() {
                    new_mask &= !(1u64 << i);
                    continue;
                }
                self.idxs[i] = idx;
                p = b256_prefix(&slice[idx].0);
                self.prefixes[i] = p;
            }
            if !has_best ||
                p < best_p ||
                (p == best_p &&
                    slice[idx].0 < self.slices[best_i as usize][self.idxs[best_i as usize]].0)
            {
                has_best = true;
                best_p = p;
                best_i = i as u8;
            }
        }
        self.active_mask = new_mask;
        self.winner = best_i;
        if new_mask == 0 {
            None
        } else {
            Some(&self.slices[best_i as usize][self.idxs[best_i as usize]])
        }
    }

    #[inline]
    fn first_after(&mut self, target: &B256) -> Option<&'a (B256, V)> {
        if self.active_mask == 0 {
            return None;
        }
        let tp = b256_prefix(target);
        let w = self.winner as usize;
        if cmp_b256_pair(&self.slices[w][self.idxs[w]].0, self.prefixes[w], target, tp) ==
            Ordering::Greater
        {
            return Some(&self.slices[w][self.idxs[w]]);
        }
        let mut m = self.active_mask;
        let mut new_mask = self.active_mask;
        let mut has_best = false;
        let mut best_p = 0u64;
        let mut best_i = 0u8;
        while m != 0 {
            let i = m.trailing_zeros() as usize;
            m &= m - 1;
            let mut p = self.prefixes[i];
            let mut idx = self.idxs[i];
            let slice = self.slices[i];
            if p < tp || (p == tp && slice[idx].0 <= *target) {
                idx = gallop_first_after_b256(slice, idx, target, tp);
                if idx >= slice.len() {
                    new_mask &= !(1u64 << i);
                    continue;
                }
                self.idxs[i] = idx;
                p = b256_prefix(&slice[idx].0);
                self.prefixes[i] = p;
            }
            if !has_best ||
                p < best_p ||
                (p == best_p &&
                    slice[idx].0 < self.slices[best_i as usize][self.idxs[best_i as usize]].0)
            {
                has_best = true;
                best_p = p;
                best_i = i as u8;
            }
        }
        self.active_mask = new_mask;
        self.winner = best_i;
        if new_mask == 0 {
            None
        } else {
            Some(&self.slices[best_i as usize][self.idxs[best_i as usize]])
        }
    }
}

#[derive(Debug)]
enum MultiLayerB256Cursor<'a, V> {
    Empty,
    Single { entries: &'a [(B256, V)], idx: usize },
    Multi(Box<PackedMultiB256<'a, V>>),
}

impl<'a, V> MultiLayerB256Cursor<'a, V> {
    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Single { entries, .. } => entries.is_empty(),
            Self::Multi(m) => m.len == 0,
        }
    }

    #[inline]
    fn current(&self) -> Option<&'a (B256, V)> {
        match self {
            Self::Empty => None,
            Self::Single { entries, idx } => entries.get(*idx),
            Self::Multi(m) => m.current(),
        }
    }

    #[inline]
    fn reset(&mut self) {
        match self {
            Self::Empty => {}
            Self::Single { idx, .. } => *idx = 0,
            Self::Multi(m) => m.reset(),
        }
    }

    #[inline]
    fn seek(&mut self, key: &B256) -> Option<&'a (B256, V)> {
        match self {
            Self::Empty => None,
            Self::Single { entries, idx } => {
                let len = entries.len();
                let i = *idx;
                if i >= len {
                    return None;
                }
                let kp = b256_prefix(key);
                if cmp_b256_with_prefix(&entries[i].0, key, kp) != Ordering::Less {
                    return Some(&entries[i]);
                }
                *idx = gallop_seek_b256(entries, i, key, kp);
                entries.get(*idx)
            }
            Self::Multi(m) => m.seek(key),
        }
    }

    #[inline]
    fn first_after(&mut self, key: &B256) -> Option<&'a (B256, V)> {
        match self {
            Self::Empty => None,
            Self::Single { entries, idx } => {
                let len = entries.len();
                let i = *idx;
                if i >= len {
                    return None;
                }
                let kp = b256_prefix(key);
                if cmp_b256_with_prefix(&entries[i].0, key, kp) == Ordering::Greater {
                    return Some(&entries[i]);
                }
                *idx = gallop_first_after_b256(entries, i, key, kp);
                entries.get(*idx)
            }
            Self::Multi(m) => m.first_after(key),
        }
    }
}

// ============================================================================
// LayeredHashedCursorFactory & LayeredHashedCursor
// ============================================================================

pub(crate) trait LayeredHashedValue: Clone + Debug {
    type NonZero: Clone + Debug;
    fn into_option(self) -> Option<Self::NonZero>;
}

impl LayeredHashedValue for Option<Account> {
    type NonZero = Account;
    #[inline]
    fn into_option(self) -> Self {
        self
    }
}

impl LayeredHashedValue for U256 {
    type NonZero = Self;
    #[inline]
    fn into_option(self) -> Option<Self> {
        (!self.is_zero()).then_some(self)
    }
}

/// Hashed cursor factory layering a `LayeredTrieInput` on top of a database hashed cursor factory.
#[derive(Clone, Debug)]
pub(crate) struct LayeredHashedCursorFactory<'a, H> {
    cursor_factory: H,
    layered: &'a LayeredTrieInput,
}

impl<'a, H> LayeredHashedCursorFactory<'a, H> {
    #[inline]
    pub(crate) const fn new(cursor_factory: H, layered: &'a LayeredTrieInput) -> Self {
        Self { cursor_factory, layered }
    }
}

impl<'a, H: HashedCursorFactory> HashedCursorFactory for LayeredHashedCursorFactory<'a, H> {
    type AccountCursor<'cursor>
        = LayeredHashedCursor<'a, H::AccountCursor<'cursor>, Option<Account>>
    where
        Self: 'cursor;
    type StorageCursor<'cursor>
        = LayeredHashedCursor<'a, H::StorageCursor<'cursor>, U256>
    where
        Self: 'cursor;

    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError> {
        let cursor = self.cursor_factory.hashed_account_cursor()?;
        Ok(LayeredHashedCursor::new_account(cursor, self.layered))
    }

    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError> {
        let cursor = self.cursor_factory.hashed_storage_cursor(hashed_address)?;
        Ok(LayeredHashedCursor::new_storage(cursor, self.layered, hashed_address))
    }
}

/// Hashed cursor merging `LayeredTrieInput` state layers on the fly over a database cursor.
#[derive(Debug)]
pub(crate) struct LayeredHashedCursor<'a, C, V: LayeredHashedValue> {
    cursor: C,
    db_cursor_state: DbCursorState<B256, V::NonZero>,
    post_state_cursor: MultiLayerB256Cursor<'a, V>,
    reusable_multi: Option<Box<PackedMultiB256<'a, V>>>,
    position: CursorPosition<B256>,
    layered: &'a LayeredTrieInput,
    storage_lookups: u32,
}

impl<'a, C> LayeredHashedCursor<'a, C, Option<Account>> {
    pub(crate) fn new_account(cursor: C, layered: &'a LayeredTrieInput) -> Self {
        let mut non_empty = [(&[][..]); MAX_DIRECT_LAYERS];
        let mut count = 0usize;
        for layer in &layered.state_layers {
            let s = layer.accounts.as_slice();
            if !s.is_empty() {
                non_empty[count] = s;
                count += 1;
            }
        }
        let post_state_cursor = match count {
            0 => MultiLayerB256Cursor::Empty,
            1 => MultiLayerB256Cursor::Single { entries: non_empty[0], idx: 0 },
            _ => {
                let mut m = Box::new(PackedMultiB256::new());
                m.init_from_slices(non_empty[..count].iter().copied());
                MultiLayerB256Cursor::Multi(m)
            }
        };
        Self {
            cursor,
            db_cursor_state: DbCursorState::NeedsPosition,
            post_state_cursor,
            reusable_multi: None,
            position: CursorPosition::Unseeked,
            layered,
            storage_lookups: 0,
        }
    }
}

impl<'a, C> LayeredHashedCursor<'a, C, U256> {
    pub(crate) fn new_storage(
        cursor: C,
        layered: &'a LayeredTrieInput,
        hashed_address: B256,
    ) -> Self {
        let mut this = Self {
            cursor,
            db_cursor_state: DbCursorState::NeedsPosition,
            post_state_cursor: MultiLayerB256Cursor::Empty,
            reusable_multi: None,
            position: CursorPosition::Unseeked,
            layered,
            storage_lookups: 0,
        };
        this.load_storage_overlay(hashed_address);
        this
    }

    #[inline]
    fn load_storage_overlay(&mut self, hashed_address: B256) {
        let prev = std::mem::replace(&mut self.post_state_cursor, MultiLayerB256Cursor::Empty);
        if let MultiLayerB256Cursor::Multi(b) = prev {
            self.reusable_multi = Some(b);
        }

        let layers = &self.layered.state_layers;
        let k = layers.len();
        if k == 0 {
            return;
        }
        if k == 1 {
            if let Some(s) = layers[0].storages.get(&hashed_address) {
                let slots = s.storage_slots_ref();
                if !slots.is_empty() {
                    self.post_state_cursor =
                        MultiLayerB256Cursor::Single { entries: slots, idx: 0 };
                }
            }
            return;
        }

        self.storage_lookups = self.storage_lookups.saturating_add(1);
        let mut non_empty = [(&[][..]); MAX_DIRECT_LAYERS];
        let mut count = 0usize;

        if self.storage_lookups >= STORAGE_INDEX_THRESHOLD ||
            self.layered.storage_state_index.get().is_some()
        {
            let index = self.layered.storage_state_index();
            let Some(&mask) = index.get(&hashed_address) else {
                return;
            };
            let mut m = mask;
            while m != 0 {
                let i = m.trailing_zeros() as usize;
                m &= m - 1;
                if let Some(s) = layers[i].storages.get(&hashed_address) {
                    let slots = s.storage_slots_ref();
                    if !slots.is_empty() {
                        non_empty[count] = slots;
                        count += 1;
                    }
                }
            }
        } else {
            for layer in layers {
                if let Some(s) = layer.storages.get(&hashed_address) {
                    let slots = s.storage_slots_ref();
                    if !slots.is_empty() {
                        non_empty[count] = slots;
                        count += 1;
                    }
                }
            }
        }

        match count {
            0 => {}
            1 => {
                self.post_state_cursor =
                    MultiLayerB256Cursor::Single { entries: non_empty[0], idx: 0 };
            }
            _ => {
                let mut m =
                    self.reusable_multi.take().unwrap_or_else(|| Box::new(PackedMultiB256::new()));
                m.init_from_slices(non_empty[..count].iter().copied());
                self.post_state_cursor = MultiLayerB256Cursor::Multi(m);
            }
        }
    }
}

impl<C, V> LayeredHashedCursor<'_, C, V>
where
    C: HashedCursor<Value = V::NonZero>,
    V: LayeredHashedValue,
{
    fn cursor_seek(&mut self, key: B256) -> Result<(), DatabaseError> {
        let should_seek = match &self.db_cursor_state {
            DbCursorState::NeedsPosition => true,
            DbCursorState::Positioned((entry_key, _)) => entry_key < &key,
            DbCursorState::Exhausted => false,
        };
        if should_seek {
            let entry = self.cursor.seek(key).inspect_err(|_| self.reset())?;
            self.db_cursor_state.set_entry(entry);
        }
        Ok(())
    }

    fn cursor_next(&mut self) -> Result<(), DatabaseError> {
        if matches!(self.db_cursor_state, DbCursorState::Positioned(_)) {
            let entry = self.cursor.next().inspect_err(|_| self.reset())?;
            self.db_cursor_state.set_entry(entry);
        }
        Ok(())
    }

    fn choose_next_entry(&mut self) -> Result<Option<(B256, V::NonZero)>, DatabaseError> {
        loop {
            let db_key = self.db_cursor_state.entry().map(|(k, _)| *k);
            let Some((mem_key, mem_val)) = self.post_state_cursor.current() else {
                return Ok(self.db_cursor_state.entry().cloned());
            };
            let mem_key = *mem_key;
            if let Some(db_key) = db_key &&
                mem_key > db_key
            {
                return Ok(self.db_cursor_state.entry().cloned());
            }
            match mem_val.clone().into_option() {
                Some(value) => return Ok(Some((mem_key, value))),
                None => {
                    self.post_state_cursor.first_after(&mem_key);
                    if db_key == Some(mem_key) {
                        self.cursor_next()?;
                    }
                }
            }
        }
    }
}

impl<C, V> HashedCursor for LayeredHashedCursor<'_, C, V>
where
    C: HashedCursor<Value = V::NonZero>,
    V: LayeredHashedValue,
{
    type Value = V::NonZero;

    fn seek(&mut self, key: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        if self.position.must_rewind(key) {
            self.reset();
        }
        self.position.set_lower_bound(Bound::Included(key));
        if self.post_state_cursor.is_empty() {
            self.cursor_seek(key)?;
            let entry = self.db_cursor_state.entry().cloned();
            self.position.set_key(entry.as_ref().map(|e| e.0));
            return Ok(entry);
        }
        if let Some((mem_key, mem_val)) = self.post_state_cursor.seek(&key) &&
            *mem_key == key &&
            let Some(value) = mem_val.clone().into_option()
        {
            if matches!(&self.db_cursor_state, DbCursorState::Positioned((db_key, _)) if db_key < &key)
            {
                self.db_cursor_state = DbCursorState::NeedsPosition;
            }
            let entry = Some((key, value));
            self.position.set_key(entry.as_ref().map(|e| e.0));
            return Ok(entry);
        }
        self.cursor_seek(key)?;
        let entry = self.choose_next_entry()?;
        self.position.set_key(entry.as_ref().map(|e| e.0));
        Ok(entry)
    }

    fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError> {
        let Some(last_key) = self.position.key() else {
            return Ok(None);
        };
        self.position.set_lower_bound(Bound::Excluded(last_key));

        if let Some((key, _)) = self.post_state_cursor.current() &&
            key == &last_key
        {
            self.post_state_cursor.first_after(&last_key);
        }
        if matches!(self.db_cursor_state, DbCursorState::NeedsPosition) {
            self.cursor_seek(last_key)?;
        }
        if let Some((key, _)) = self.db_cursor_state.entry() &&
            key == &last_key
        {
            self.cursor_next()?;
        }

        let entry = self.choose_next_entry()?;
        self.position.set_key(entry.as_ref().map(|e| e.0));
        Ok(entry)
    }

    fn reset(&mut self) {
        self.cursor.reset();
        self.post_state_cursor.reset();
        self.db_cursor_state = DbCursorState::NeedsPosition;
        self.position = CursorPosition::Unseeked;
    }
}

impl<C> HashedStorageCursor for LayeredHashedCursor<'_, C, U256>
where
    C: HashedStorageCursor<Value = U256>,
{
    #[inline]
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError> {
        if self.post_state_cursor.is_empty() {
            let is_empty = self.cursor.is_storage_empty()?;
            if !matches!(self.position, CursorPosition::Unseeked) {
                self.db_cursor_state = DbCursorState::NeedsPosition;
                self.position = CursorPosition::Unseeked;
            }
            return Ok(is_empty);
        }
        self.post_state_cursor.reset();
        if matches!(self.post_state_cursor.current(), Some((_, v)) if !v.is_zero()) {
            if !matches!(self.position, CursorPosition::Unseeked) {
                self.db_cursor_state = DbCursorState::NeedsPosition;
                self.position = CursorPosition::Unseeked;
            }
            return Ok(false);
        }
        let is_empty = self.seek(B256::ZERO)?.is_none();
        self.reset();
        Ok(is_empty)
    }

    #[inline]
    fn set_hashed_address(&mut self, hashed_address: B256) {
        self.cursor.reset();
        self.cursor.set_hashed_address(hashed_address);
        self.load_storage_overlay(hashed_address);
        self.db_cursor_state = DbCursorState::NeedsPosition;
        self.position = CursorPosition::Unseeked;
    }
}

#[cfg(test)]
#[path = "layered_tests.rs"]
mod layered_tests;
