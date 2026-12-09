use crate::Nibbles;
use alloc::vec::Vec;
use alloy_primitives::{
    map::{B256Map, HashMap},
    B256, U256,
};
use core::{
    cmp::Ordering,
    hash::{BuildHasher, Hasher},
    ops::Range,
};
#[cfg(test)]
use itertools::Itertools;

/// Fast internal hasher for temporary `B256`-keyed maps used during batch merges.
#[derive(Clone, Copy, Default)]
struct FastB256BuildHasher;

#[derive(Default)]
struct FastB256Hasher(u64);

impl BuildHasher for FastB256BuildHasher {
    type Hasher = FastB256Hasher;
    #[inline(always)]
    fn build_hasher(&self) -> Self::Hasher {
        FastB256Hasher(0)
    }
}

impl Hasher for FastB256Hasher {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() == 32 {
            let a = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            let b = u64::from_ne_bytes(bytes[24..32].try_into().unwrap());
            self.0 = (a ^ b).wrapping_mul(0x517c_c1b7_2722_0a95);
        } else {
            for &byte in bytes {
                self.0 = self.0.wrapping_mul(0x517c_c1b7_2722_0a95) ^ (byte as u64);
            }
        }
    }
}

/// Key comparison and monotonic 64-bit prefix extraction for sorted merges.
pub(crate) trait MergeKey: Ord + Copy {
    const HAS_PREFIX: bool = false;
    #[inline(always)]
    fn prefix(&self) -> u64 {
        0
    }
    #[inline(always)]
    fn prefix_is_exact(_prefix: u64) -> bool {
        false
    }
    #[inline(always)]
    fn fast_cmp(&self, other: &Self) -> Ordering {
        self.cmp(other)
    }
}

impl MergeKey for B256 {
    const HAS_PREFIX: bool = true;
    #[inline(always)]
    fn prefix(&self) -> u64 {
        u64::from_be_bytes(self.0[..8].try_into().unwrap())
    }
    #[inline(always)]
    fn fast_cmp(&self, other: &Self) -> Ordering {
        for off in [0, 8, 16, 24] {
            let a = u64::from_be_bytes(self.0[off..off + 8].try_into().unwrap());
            let b = u64::from_be_bytes(other.0[off..off + 8].try_into().unwrap());
            if a != b {
                return a.cmp(&b);
            }
        }
        Ordering::Equal
    }
}

#[inline(always)]
const fn nibbles_limbs(mut n: Nibbles) -> [u64; 4] {
    *n.as_mut_uint_unchecked().as_limbs()
}

impl MergeKey for Nibbles {
    const HAS_PREFIX: bool = true;
    #[inline(always)]
    fn prefix(&self) -> u64 {
        // Top 14 nibbles (56 bits) + `min(len, 15)` in low byte: monotonic for all `Nibbles`,
        // exact when `len <= 14`, and never collides with `u64::MAX`.
        (nibbles_limbs(*self)[3] & !0xFF) | (self.len().min(15) as u64)
    }
    #[inline(always)]
    fn prefix_is_exact(prefix: u64) -> bool {
        (prefix & 0xFF) < 15
    }
    #[inline(always)]
    fn fast_cmp(&self, other: &Self) -> Ordering {
        let (a, b) = (nibbles_limbs(*self), nibbles_limbs(*other));
        a[3].cmp(&b[3]).then_with(|| {
            if (self.len() | other.len()) <= 16 {
                self.len().cmp(&other.len())
            } else {
                a[2].cmp(&b[2])
                    .then_with(|| a[1].cmp(&b[1]))
                    .then_with(|| a[0].cmp(&b[0]))
                    .then_with(|| self.len().cmp(&other.len()))
            }
        })
    }
}

#[cfg(test)]
impl MergeKey for i32 {}

#[inline(always)]
fn cmp_with_prefix<K: MergeKey>(pa: u64, a: &K, pb: u64, b: &K) -> Ordering {
    if K::HAS_PREFIX {
        if pa != pb {
            return pa.cmp(&pb);
        }
        if K::prefix_is_exact(pa) {
            return Ordering::Equal;
        }
    }
    K::fast_cmp(a, b)
}

#[inline(always)]
fn eq_with_prefix<K: MergeKey>(pa: u64, a: &K, pb: u64, b: &K) -> bool {
    if K::HAS_PREFIX {
        if pa != pb {
            return false;
        }
        if K::prefix_is_exact(pa) {
            return true;
        }
    }
    a == b
}

#[inline(always)]
fn key_lt<K: MergeKey>(k: &K, target_prefix: u64, target_key: &K) -> bool {
    cmp_with_prefix(K::prefix(k), k, target_prefix, target_key) == Ordering::Less
}

/// Galloping lower bound returning the first index in `slice` with key `>= target_key`.
/// Caller guarantees `slice` is non-empty and `slice[0].0 < target_key`.
#[inline]
fn gallop_lower_bound<K: MergeKey, V>(
    slice: &[(K, V)],
    target_prefix: u64,
    target_key: &K,
) -> usize {
    let n = slice.len();
    if n <= 1 {
        return n;
    }
    let (mut lo, mut step, mut hi) = (0usize, 1usize, 1usize);
    while hi < n && key_lt(&slice[hi].0, target_prefix, target_key) {
        lo = hi;
        step <<= 1;
        hi = lo.saturating_add(step);
    }
    let hi = hi.min(n);
    lo + 1 + slice[lo + 1..hi].partition_point(|(k, _)| key_lt(k, target_prefix, target_key))
}

const EXHAUSTED: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct LoserNode {
    prefix: u64,
    idx: u32,
}

impl LoserNode {
    const EXHAUSTED: Self = Self { prefix: u64::MAX, idx: EXHAUSTED };
}

#[cold]
#[inline(never)]
fn loser_beats_winner_slow<K: MergeKey, V>(
    winner: LoserNode,
    loser: LoserNode,
    cursors: &[&[(K, V)]],
) -> bool {
    match K::fast_cmp(&cursors[loser.idx as usize][0].0, &cursors[winner.idx as usize][0].0) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => loser.idx < winner.idx,
    }
}

#[inline(always)]
fn loser_beats_winner<K: MergeKey, V>(
    winner: LoserNode,
    loser: LoserNode,
    cursors: &[&[(K, V)]],
) -> bool {
    if K::HAS_PREFIX && winner.prefix != loser.prefix {
        return loser.prefix < winner.prefix;
    }
    if loser.idx == EXHAUSTED {
        return false;
    }
    if winner.idx == EXHAUSTED {
        return true;
    }
    if K::HAS_PREFIX && K::prefix_is_exact(winner.prefix) {
        return loser.idx < winner.idx;
    }
    loser_beats_winner_slow(winner, loser, cursors)
}

/// Stack-resident fixed-depth tournament (loser) tree for `2 <= k <= M` (`M = 1 << DEPTH`).
struct LoserTree<'a, 'b, K, V, const M: usize, const DEPTH: usize> {
    cursors: &'b mut [&'a [(K, V)]],
    tree: [LoserNode; M],
    winner: LoserNode,
}

impl<'a, 'b, K: MergeKey, V, const M: usize, const DEPTH: usize> LoserTree<'a, 'b, K, V, M, DEPTH> {
    #[inline]
    fn new(cursors: &'b mut [&'a [(K, V)]]) -> Self {
        debug_assert!(cursors.len() >= 2 && cursors.len() <= M && (1usize << DEPTH) == M);
        let mut tree = [LoserNode::EXHAUSTED; M];
        let mut winners = [LoserNode::EXHAUSTED; M];
        for (i, slice) in cursors.iter().enumerate() {
            winners[i] = LoserNode { prefix: K::prefix(&slice[0].0), idx: i as u32 };
        }
        let mut half = M >> 1;
        while half > 0 {
            for j in 0..half {
                let (a, b) = (winners[j << 1], winners[(j << 1) | 1]);
                if loser_beats_winner(a, b, cursors) {
                    tree[half + j] = a;
                    winners[j] = b;
                } else {
                    tree[half + j] = b;
                    winners[j] = a;
                }
            }
            half >>= 1;
        }
        Self { cursors, tree, winner: winners[0] }
    }

    #[inline(always)]
    const fn is_exhausted(&self) -> bool {
        self.winner.idx == EXHAUSTED
    }

    #[inline(always)]
    const fn peek_kv(&self) -> (&'a K, &'a V) {
        let (k, v) = &self.cursors[self.winner.idx as usize][0];
        (k, v)
    }

    #[inline(always)]
    fn replay(&mut self, orig_idx: usize, mut winner: LoserNode) {
        let mut node = (M + orig_idx) >> 1;
        for _ in 0..DEPTH {
            let slot = &mut self.tree[node & (M - 1)];
            let loser = *slot;
            if loser_beats_winner(winner, loser, self.cursors) {
                *slot = winner;
                winner = loser;
            }
            node >>= 1;
        }
        self.winner = winner;
    }

    #[inline(always)]
    fn advance(&mut self) {
        let orig_idx = self.winner.idx as usize;
        let slice = &mut self.cursors[orig_idx];
        let winner = match slice.split_first() {
            Some((_, rest)) if !rest.is_empty() => {
                *slice = rest;
                LoserNode { prefix: K::prefix(&rest[0].0), idx: orig_idx as u32 }
            }
            _ => {
                *slice = &[];
                LoserNode::EXHAUSTED
            }
        };
        self.replay(orig_idx, winner);
    }

    #[inline]
    fn advance_to(&mut self, target_prefix: u64, target_key: &K) {
        let orig_idx = self.winner.idx as usize;
        let slice = &mut self.cursors[orig_idx];
        let winner = match slice.split_first() {
            Some((_, rest)) if !rest.is_empty() => {
                let rem = if key_lt(&rest[0].0, target_prefix, target_key) {
                    &rest[gallop_lower_bound(rest, target_prefix, target_key)..]
                } else {
                    rest
                };
                *slice = rem;
                rem.first().map_or(LoserNode::EXHAUSTED, |(k, _)| LoserNode {
                    prefix: K::prefix(k),
                    idx: orig_idx as u32,
                })
            }
            _ => {
                *slice = &[];
                LoserNode::EXHAUSTED
            }
        };
        self.replay(orig_idx, winner);
    }
}

/// Merge two sorted slices into a sorted `Vec`. First slice (`a`) wins on duplicate keys.
#[inline]
pub(crate) fn merge_two_sorted<K: MergeKey, V: Clone>(a: &[(K, V)], b: &[(K, V)]) -> Vec<(K, V)> {
    if a.is_empty() {
        return b.to_vec();
    }
    if b.is_empty() {
        return a.to_vec();
    }
    let mut out = Vec::with_capacity(a.len() + b.len());
    if K::fast_cmp(&a[a.len() - 1].0, &b[0].0) == Ordering::Less {
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        return out;
    }
    if K::fast_cmp(&b[b.len() - 1].0, &a[0].0) == Ordering::Less {
        out.extend_from_slice(b);
        out.extend_from_slice(a);
        return out;
    }

    let (mut i, mut j) = (0usize, 0usize);
    let (mut pa, mut pb) = (K::prefix(&a[0].0), K::prefix(&b[0].0));
    loop {
        match cmp_with_prefix(pa, &a[i].0, pb, &b[j].0) {
            Ordering::Less => {
                out.push(a[i].clone());
                i += 1;
                if i == a.len() {
                    break;
                }
                pa = K::prefix(&a[i].0);
            }
            Ordering::Greater => {
                out.push(b[j].clone());
                j += 1;
                if j == b.len() {
                    break;
                }
                pb = K::prefix(&b[j].0);
            }
            Ordering::Equal => {
                out.push(a[i].clone());
                i += 1;
                j += 1;
                if i == a.len() || j == b.len() {
                    break;
                }
                pa = K::prefix(&a[i].0);
                pb = K::prefix(&b[j].0);
            }
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

trait MaskCursor<K, V> {
    fn keep(&mut self, left_prefix: u64, left_k: &K, left_v: &V) -> bool;
}

impl<K, V> MaskCursor<K, V> for () {
    #[inline(always)]
    fn keep(&mut self, _: u64, _: &K, _: &V) -> bool {
        true
    }
}

impl<K: MergeKey, V: PartialEq> MaskCursor<K, V> for (&[(K, V)], usize) {
    #[inline]
    fn keep(&mut self, left_prefix: u64, left_k: &K, left_v: &V) -> bool {
        let (right, j) = (self.0, &mut self.1);
        if *j >= right.len() {
            return true;
        }
        match cmp_with_prefix(K::prefix(&right[*j].0), &right[*j].0, left_prefix, left_k) {
            Ordering::Greater => return true,
            Ordering::Less => {
                *j += 1;
                if *j < right.len() && key_lt(&right[*j].0, left_prefix, left_k) {
                    *j += gallop_lower_bound(&right[*j..], left_prefix, left_k);
                }
            }
            Ordering::Equal => {}
        }
        let (mut has_mask, mut has_equal) = (false, false);
        while let Some((rk, rv)) = right.get(*j) {
            if !eq_with_prefix(K::prefix(rk), rk, left_prefix, left_k) {
                break;
            }
            has_mask = true;
            has_equal |= rv == left_v;
            *j += 1;
        }
        !has_mask || has_equal
    }
}

impl<K: MergeKey, V: PartialEq, const M: usize, const DEPTH: usize> MaskCursor<K, V>
    for LoserTree<'_, '_, K, V, M, DEPTH>
{
    #[inline]
    fn keep(&mut self, left_prefix: u64, left_k: &K, left_v: &V) -> bool {
        while !self.is_exhausted() {
            let rp = self.winner.prefix;
            if K::HAS_PREFIX && rp != left_prefix {
                if rp > left_prefix {
                    return true;
                }
                self.advance_to(left_prefix, left_k);
                continue;
            }
            if (K::HAS_PREFIX && K::prefix_is_exact(rp)) ||
                K::fast_cmp(self.peek_kv().0, left_k) != Ordering::Less
            {
                break;
            }
            self.advance_to(left_prefix, left_k);
        }
        let (mut has_mask, mut has_equal) = (false, false);
        while !self.is_exhausted() {
            let rp = self.winner.prefix;
            if K::HAS_PREFIX && rp != left_prefix {
                break;
            }
            let (rk, rv) = self.peek_kv();
            if !eq_with_prefix(rp, rk, left_prefix, left_k) {
                break;
            }
            has_mask = true;
            if !has_equal && rv == left_v {
                has_equal = true;
            }
            self.advance();
        }
        !has_mask || has_equal
    }
}

#[inline]
fn compact_non_empty<K, V>(slices: &mut [&[(K, V)]]) -> usize {
    let mut k = 0;
    for i in 0..slices.len() {
        if !slices[i].is_empty() {
            slices[k] = slices[i];
            k += 1;
        }
    }
    k
}

#[inline]
fn run_single_merge<K: MergeKey, V: Clone>(
    left: &[(K, V)],
    mask: &mut impl MaskCursor<K, V>,
) -> Vec<(K, V)> {
    let mut out = Vec::with_capacity(left.len());
    let mut last: Option<(u64, &K)> = None;
    for (k, v) in left {
        let p = K::prefix(k);
        if last.is_some_and(|(lp, lk)| eq_with_prefix(p, k, lp, lk)) {
            continue;
        }
        last = Some((p, k));
        if mask.keep(p, k, v) {
            out.push((*k, v.clone()));
        }
    }
    out
}

#[inline]
fn run_tree_merge<K: MergeKey, V: Clone, const M: usize, const DEPTH: usize>(
    slices: &mut [&[(K, V)]],
    mask: &mut impl MaskCursor<K, V>,
) -> Vec<(K, V)> {
    let (mut total, mut max) = (0usize, 0usize);
    for s in slices.iter() {
        total += s.len();
        max = max.max(s.len());
    }
    let mut out = Vec::with_capacity(total.min(max.saturating_mul(4)).max(max));
    let mut tree = LoserTree::<K, V, M, DEPTH>::new(slices);
    let mut last_prefix = tree.winner.prefix;
    let (mut last_key, first_val) = tree.peek_kv();
    if mask.keep(last_prefix, last_key, first_val) {
        out.push((*last_key, first_val.clone()));
    }
    tree.advance();

    while !tree.is_exhausted() {
        let p = tree.winner.prefix;
        if K::HAS_PREFIX && p == last_prefix && K::prefix_is_exact(p) {
            tree.advance();
            continue;
        }
        let (k, v) = tree.peek_kv();
        if !eq_with_prefix(p, k, last_prefix, last_key) {
            last_key = k;
            last_prefix = p;
            if mask.keep(p, k, v) {
                out.push((*k, v.clone()));
            }
        }
        tree.advance();
    }
    out
}

fn dispatch_kway_merge<K: MergeKey, V: Clone>(
    left: &mut [&[(K, V)]],
    mask: &mut impl MaskCursor<K, V>,
) -> Vec<(K, V)> {
    match left.len() {
        1 => run_single_merge(left[0], mask),
        2..=4 => run_tree_merge::<K, V, 4, 2>(left, mask),
        5..=8 => run_tree_merge::<K, V, 8, 3>(left, mask),
        9..=16 => run_tree_merge::<K, V, 16, 4>(left, mask),
        17..=32 => run_tree_merge::<K, V, 32, 5>(left, mask),
        33..=64 => run_tree_merge::<K, V, 64, 6>(left, mask),
        _ => {
            let merged = kway_merge_sorted_slices(left);
            run_single_merge(&merged, mask)
        }
    }
}

/// Merge sorted slices (index 0 = highest priority).
pub(crate) fn kway_merge_sorted_slices<K: MergeKey, V: Clone>(
    slices: &mut [&[(K, V)]],
) -> Vec<(K, V)> {
    let k = compact_non_empty(slices);
    let slices = &mut slices[..k];
    match k {
        0 => Vec::new(),
        1 => slices[0].to_vec(),
        2 => merge_two_sorted(slices[0], slices[1]),
        3..=64 => dispatch_kway_merge(slices, &mut ()),
        _ => {
            let chunks: Vec<_> = slices.chunks_mut(64).map(kway_merge_sorted_slices).collect();
            let mut refs: Vec<_> = chunks.iter().map(Vec::as_slice).collect();
            kway_merge_sorted_slices(&mut refs)
        }
    }
}

/// Merge sorted slices into a sorted `Vec`. First occurrence wins for duplicate keys.
///
/// Callers pass slices in priority order (index 0 = highest priority), so the first
/// slice's value for a key takes precedence over later slices.
pub(crate) fn kway_merge_sorted<'a, K, V>(
    slices: impl IntoIterator<Item = &'a [(K, V)]>,
) -> Vec<(K, V)>
where
    K: MergeKey + 'a,
    V: Clone + 'a,
{
    let mut non_empty: Vec<&'a [(K, V)]> = slices.into_iter().filter(|s| !s.is_empty()).collect();
    kway_merge_sorted_slices(&mut non_empty)
}

/// Disjoint k-way merge directly into a `Vec`.
pub(crate) fn kway_merge_disjoint_sorted_slices<'a, K: MergeKey, V: Clone + PartialEq>(
    left_slices: &mut [&'a [(K, V)]],
    right_slices: &mut [&'a [(K, V)]],
) -> Vec<(K, V)> {
    let lk = compact_non_empty(left_slices);
    if lk == 0 {
        return Vec::new();
    }
    let rk = compact_non_empty(right_slices);
    let left = &mut left_slices[..lk];
    let right = &mut right_slices[..rk];
    match rk {
        0 => kway_merge_sorted_slices(left),
        1 => dispatch_kway_merge(left, &mut (right[0], 0usize)),
        2..=4 => dispatch_kway_merge(left, &mut LoserTree::<K, V, 4, 2>::new(right)),
        5..=8 => dispatch_kway_merge(left, &mut LoserTree::<K, V, 8, 3>::new(right)),
        9..=16 => dispatch_kway_merge(left, &mut LoserTree::<K, V, 16, 4>::new(right)),
        17..=32 => dispatch_kway_merge(left, &mut LoserTree::<K, V, 32, 5>::new(right)),
        33..=64 => dispatch_kway_merge(left, &mut LoserTree::<K, V, 64, 6>::new(right)),
        _ => {
            let mut all_right: Vec<_> = right.iter().flat_map(|s| s.iter().cloned()).collect();
            all_right.sort_unstable_by(|a, b| K::fast_cmp(&a.0, &b.0));
            dispatch_kway_merge(left, &mut (all_right.as_slice(), 0usize))
        }
    }
}

/// Batch-merges per-address sorted maps using a flat linked-list slice arena.
pub(crate) fn merge_sorted_maps<'a, T, S, M, K, V, Out>(
    batch: &'a [T],
    mask: &[&'a S],
    batch_newest_first: bool,
    get_map: impl Fn(&'a S) -> &'a B256Map<M>,
    as_slice: impl Fn(&'a M) -> &'a [(K, V)],
    build: impl Fn(Vec<(K, V)>) -> Out,
) -> B256Map<Out>
where
    T: AsRef<S> + 'a,
    S: 'a,
    M: 'a,
    K: MergeKey + 'a,
    V: Clone + PartialEq + 'a,
{
    let (mut total, mut max) = (0usize, 0usize);
    for item in batch {
        let len = get_map(item.as_ref()).len();
        total += len;
        max = max.max(len);
    }
    if total == 0 {
        return B256Map::default();
    }

    struct Chain {
        head: u32,
        count: u32,
        mask_head: u32,
        mask_count: u32,
    }

    let mut batch_arena: Vec<(&[(K, V)], u32)> = Vec::with_capacity(total);
    let acc_cap = total.min(max.saturating_mul(4)).max(max);
    let mut acc: HashMap<B256, Chain, FastB256BuildHasher> =
        HashMap::with_capacity_and_hasher(acc_cap, FastB256BuildHasher);

    let push_item = |item: &'a S,
                     acc: &mut HashMap<B256, Chain, FastB256BuildHasher>,
                     arena: &mut Vec<(&'a [(K, V)], u32)>| {
        for (addr, storage) in get_map(item) {
            let slice = as_slice(storage);
            let entry = acc.entry(*addr).or_insert(Chain {
                head: u32::MAX,
                count: 0,
                mask_head: u32::MAX,
                mask_count: 0,
            });
            if !slice.is_empty() {
                let idx = arena.len() as u32;
                arena.push((slice, entry.head));
                entry.head = idx;
                entry.count += 1;
            }
        }
    };
    if batch_newest_first {
        for item in batch.iter().rev() {
            push_item(item.as_ref(), &mut acc, &mut batch_arena);
        }
    } else {
        for item in batch {
            push_item(item.as_ref(), &mut acc, &mut batch_arena);
        }
    }

    let mut mask_arena: Vec<(&[(K, V)], u32)> = Vec::new();
    if !mask.is_empty() {
        mask_arena.reserve(mask.iter().map(|m| get_map(m).len()).sum::<usize>().min(total));
        for item in mask {
            for (addr, storage) in get_map(item) {
                let slice = as_slice(storage);
                if !slice.is_empty() &&
                    let Some(entry) = acc.get_mut(addr)
                {
                    let idx = mask_arena.len() as u32;
                    mask_arena.push((slice, entry.mask_head));
                    entry.mask_head = idx;
                    entry.mask_count += 1;
                }
            }
        }
    }

    let collect_chain =
        |arena: &[(&'a [(K, V)], u32)], mut cur: u32, buf: &mut Vec<&'a [(K, V)]>| {
            buf.clear();
            while cur != u32::MAX {
                let (s, next) = arena[cur as usize];
                buf.push(s);
                cur = next;
            }
        };

    let mut out = B256Map::with_capacity_and_hasher(acc.len(), Default::default());
    let mut left_buf = Vec::with_capacity(batch.len());
    let mut right_buf = Vec::with_capacity(mask.len());
    let keep_empty = mask.is_empty();

    for (addr, entry) in acc {
        let merged = if entry.count == 0 {
            Vec::new()
        } else if entry.mask_count == 0 {
            match entry.count {
                1 => batch_arena[entry.head as usize].0.to_vec(),
                2 => {
                    let (s0, next) = batch_arena[entry.head as usize];
                    merge_two_sorted(s0, batch_arena[next as usize].0)
                }
                _ => {
                    collect_chain(&batch_arena, entry.head, &mut left_buf);
                    kway_merge_sorted_slices(&mut left_buf)
                }
            }
        } else {
            collect_chain(&batch_arena, entry.head, &mut left_buf);
            collect_chain(&mask_arena, entry.mask_head, &mut right_buf);
            kway_merge_disjoint_sorted_slices(&mut left_buf, &mut right_buf)
        };
        if !merged.is_empty() || keep_empty {
            out.insert(addr, build(merged));
        }
    }
    out
}

/// Safe range-shift/move helper for `extend_sorted_vec`.
pub(crate) trait ShiftValue: Clone + Default {
    fn shift_range<K: Copy>(slice: &mut [(K, Self)], src: Range<usize>, dst: usize);
    fn move_range_into<K: Copy>(
        src: &mut [(K, Self)],
        range: Range<usize>,
        dst: &mut Vec<(K, Self)>,
    );
}

macro_rules! impl_copy_shift_value {
    ($($t:ty),+) => {$(
        impl ShiftValue for $t {
            #[inline(always)]
            fn shift_range<K: Copy>(slice: &mut [(K, Self)], src: Range<usize>, dst: usize) {
                slice.copy_within(src, dst);
            }
            #[inline(always)]
            fn move_range_into<K: Copy>(src: &mut [(K, Self)], range: Range<usize>, dst: &mut Vec<(K, Self)>) {
                dst.extend_from_slice(&src[range]);
            }
        }
    )+};
}

impl_copy_shift_value!(U256);
#[cfg(test)]
impl_copy_shift_value!(&str);

impl<T: Clone> ShiftValue for Option<T> {
    #[inline]
    fn shift_range<K: Copy>(slice: &mut [(K, Self)], src: Range<usize>, dst: usize) {
        let count = src.len();
        let gap = dst - src.start;
        let window = &mut slice[src.start..dst + count];
        if gap <= 2 && count > gap {
            // Small gap uses stdlib stack-copy + single `memmove`.
            window.rotate_right(gap);
            return;
        }
        let mut end = count;
        while end > 0 {
            let chunk = end.min(gap);
            let src_start = end - chunk;
            let (left, right) = window.split_at_mut(src_start + gap);
            left[src_start..end].swap_with_slice(&mut right[..chunk]);
            end = src_start;
        }
    }
    #[inline]
    fn move_range_into<K: Copy>(
        src: &mut [(K, Self)],
        range: Range<usize>,
        dst: &mut Vec<(K, Self)>,
    ) {
        dst.extend(src[range].iter_mut().map(|(k, v)| (*k, v.take())));
    }
}

/// Extend a sorted vector with another sorted vector.
/// Values from `other` take precedence for duplicate keys.
pub(crate) fn extend_sorted_vec<K, V>(target: &mut Vec<(K, V)>, other: &[(K, V)])
where
    K: MergeKey + Default,
    V: ShiftValue,
{
    if other.is_empty() {
        return;
    }
    if target.is_empty() {
        target.extend_from_slice(other);
        return;
    }
    let (n, m) = (target.len(), other.len());
    if K::fast_cmp(&target[n - 1].0, &other[0].0) == Ordering::Less {
        target.extend_from_slice(other);
        return;
    }

    // Sparse or in-place path: overwrite duplicates directly, then apply insertions once.
    let use_gallop = m.saturating_mul(4) < n;
    if use_gallop || target.capacity() >= n + m {
        const STACK_CAP: usize = 256;
        let mut stack_buf = [(0u32, 0u32); STACK_CAP];
        let mut stack_len = 0usize;
        let mut heap_buf = if m <= STACK_CAP { Vec::new() } else { Vec::with_capacity(m) };
        let use_stack = m <= STACK_CAP;
        let mut push_ins = |pos: usize, j: usize| {
            if use_stack {
                stack_buf[stack_len] = (pos as u32, j as u32);
                stack_len += 1;
            } else {
                heap_buf.push((pos as u32, j as u32));
            }
        };

        let mut lo = 0usize;
        for (j, (other_k, other_v)) in other.iter().enumerate() {
            if lo >= n {
                push_ins(n, j);
                continue;
            }
            let op = K::prefix(other_k);
            if use_gallop {
                let tp = K::prefix(&target[lo].0);
                match cmp_with_prefix(tp, &target[lo].0, op, other_k) {
                    Ordering::Equal => {
                        target[lo].1 = other_v.clone();
                        lo += 1;
                    }
                    Ordering::Greater => push_ins(lo, j),
                    Ordering::Less => {
                        lo += gallop_lower_bound(&target[lo..n], op, other_k);
                        if lo < n &&
                            eq_with_prefix(K::prefix(&target[lo].0), &target[lo].0, op, other_k)
                        {
                            target[lo].1 = other_v.clone();
                            lo += 1;
                        } else {
                            push_ins(lo, j);
                        }
                    }
                }
            } else {
                while lo < n && key_lt(&target[lo].0, op, other_k) {
                    lo += 1;
                }
                if lo < n && eq_with_prefix(K::prefix(&target[lo].0), &target[lo].0, op, other_k) {
                    target[lo].1 = other_v.clone();
                    lo += 1;
                } else {
                    push_ins(lo, j);
                }
            }
        }
        drop(push_ins);

        let to_insert = if use_stack { &stack_buf[..stack_len] } else { &heap_buf[..] };
        let ins = to_insert.len();
        if ins == 0 {
            return;
        }
        let new_len = n + ins;
        if target.capacity() >= new_len {
            target.resize_with(new_len, || (K::default(), V::default()));
            let (mut read_end, mut write_end) = (n, new_len);
            for &(pos_u32, other_idx_u32) in to_insert.iter().rev() {
                let pos = pos_u32 as usize;
                let count = read_end - pos;
                if count > 0 {
                    write_end -= count;
                    V::shift_range(target, pos..read_end, write_end);
                    read_end = pos;
                }
                write_end -= 1;
                target[write_end] = other[other_idx_u32 as usize].clone();
            }
        } else {
            let new_cap = new_len.max(target.capacity().saturating_mul(2));
            let mut out = Vec::with_capacity(new_cap);
            let mut src = core::mem::take(target);
            let mut src_pos = 0usize;
            for &(pos_u32, other_idx_u32) in to_insert {
                let pos = pos_u32 as usize;
                if pos > src_pos {
                    V::move_range_into(&mut src, src_pos..pos, &mut out);
                    src_pos = pos;
                }
                out.push(other[other_idx_u32 as usize].clone());
            }
            if src_pos < n {
                V::move_range_into(&mut src, src_pos..n, &mut out);
            }
            *target = out;
        }
        return;
    }

    // Dense growth path with 2x capacity doubling.
    let new_cap = (n + m).max(target.capacity().saturating_mul(2));
    let mut out = Vec::with_capacity(new_cap);
    let mut left = core::mem::take(target).into_iter();
    let mut cur_a = left.next();
    let mut j = 0usize;
    while let (Some(aa), Some((bk, bv))) = (cur_a.as_ref(), other.get(j)) {
        match cmp_with_prefix(K::prefix(&aa.0), &aa.0, K::prefix(bk), bk) {
            Ordering::Less => {
                out.push(cur_a.take().unwrap());
                cur_a = left.next();
            }
            Ordering::Greater => {
                out.push((*bk, bv.clone()));
                j += 1;
            }
            Ordering::Equal => {
                let (k, _) = cur_a.take().unwrap();
                out.push((k, bv.clone()));
                cur_a = left.next();
                j += 1;
            }
        }
    }
    if let Some(aa) = cur_a {
        out.push(aa);
    }
    out.extend(left);
    out.extend_from_slice(&other[j..]);
    *target = out;
}

/// Merge sorted left slices, excluding keys present in any right slice unless one of the right
/// values is equal to the selected left value.
/// Retained keys and values are cloned as the returned iterator is consumed.
///
/// Callers pass left slices in priority order (index 0 = highest priority), so the first
/// left slice's value for a key takes precedence over later slices. Right slice order is ignored.
#[cfg(test)]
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
                    break
                }
                right_entries.next();
            }

            let mut has_mask = false;
            let mut has_equal_mask = false;
            while let Some((right_key, right_value)) = right_entries.peek().copied() {
                if right_key != key {
                    break
                }

                has_mask = true;
                if !has_equal_mask {
                    has_equal_mask = right_value == value;
                }
                right_entries.next();
            }

            if has_mask && !has_equal_mask {
                return None
            }

            Some((key.clone(), value.clone()))
        })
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
}
