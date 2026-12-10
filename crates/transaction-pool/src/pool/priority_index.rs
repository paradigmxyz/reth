//! Copy-on-write segmented priority index for [`PendingPool`](super::pending::PendingPool).
//!
//! Independent transactions are stored in a [`TwoRegimePrioritySet`] composed of two
//! [`SegmentedPrioritySet`] instances:
//! - `uncapped`: transactions whose priority equals their constant `max_priority_fee_per_gas` while
//!   `base_fee <= kink`.
//! - `capped`: transactions whose effective tip is `max_fee_per_gas - base_fee`, stored ordered by
//!   `max_fee_per_gas` so their relative order is invariant across base-fee changes and priced-out
//!   transactions occupy a contiguous prefix of each sorted run.
//!
//! Custom [`TransactionOrdering`] implementations that do not support two-regime decomposition
//! store all transactions in `uncapped` and fall back to exact priority recomputation.

use crate::{
    identifier::SenderId, pool::pending::PendingTransaction, Priority, TransactionOrdering,
};
use rustc_hash::FxHashMap;
use std::{cmp::Ordering, sync::Arc};

#[cfg(test)]
use crate::identifier::TransactionId;

/// Maximum number of transactions buffered in [`SegmentedPrioritySet::hot`] before flushing into
/// geometric sorted runs.
const HOT_CAP: usize = 512;

/// Outcome of inspecting a transaction whose `kink` falls below the active base-fee threshold.
enum UpdateAction {
    /// Transaction remains valid and in the same sorted position.
    Keep,
    /// Transaction is priced out or moved to the other regime and must be tombstoned.
    Remove,
    /// Transaction stays in this set with a new priority and reconciled `kink`.
    Reorder(u64),
}

#[inline]
fn is_tombstoned(tombstones: &FxHashMap<u64, u64>, submission_id: u64, run_epoch: u64) -> bool {
    !tombstones.is_empty() &&
        tombstones.get(&submission_id).is_some_and(|&t_epoch| run_epoch <= t_epoch)
}

#[inline]
pub(crate) fn effective_priority<T: TransactionOrdering>(
    tx: &PendingTransaction<T>,
    shift_base_fee: Option<u64>,
) -> Priority<T::PriorityValue> {
    if let Some(bf) = shift_base_fee &&
        let Some(shifted) = T::shift_capped_priority(&tx.priority, bf)
    {
        return shifted
    }
    tx.priority.clone()
}

#[inline]
pub(crate) fn cmp_effective_asc<T: TransactionOrdering>(
    a: &PendingTransaction<T>,
    a_shift: Option<u64>,
    b: &PendingTransaction<T>,
    b_shift: Option<u64>,
) -> Ordering {
    if a_shift.is_none() && b_shift.is_none() {
        return a.cmp(b)
    }
    effective_priority(a, a_shift)
        .cmp(&effective_priority(b, b_shift))
        .then_with(|| b.submission_id.cmp(&a.submission_id))
}

/// One ascending-sorted immutable run inside [`SegmentedPrioritySet`], with active slice bounds
/// `[start..end)` so prefixes can be trimmed in O(1) without cloning, plus parallel `kinks` for
/// pointer-free base-fee invariant scanning.
#[derive(Debug, Clone)]
struct PriorityRun<T: TransactionOrdering> {
    txs: Arc<Vec<PendingTransaction<T>>>,
    kinks: Vec<u64>,
    start: usize,
    end: usize,
    /// Monotonic epoch assigned when this run was created; compared against `tombstones` so a
    /// transaction that oscillates across regimes or reorders is never masked by an older
    /// tombstone.
    epoch: u64,
}

impl<T: TransactionOrdering> PriorityRun<T> {
    fn from_vecs(txs: Vec<PendingTransaction<T>>, kinks: Vec<u64>, epoch: u64) -> Self {
        debug_assert_eq!(txs.len(), kinks.len());
        let end = txs.len();
        Self { txs: Arc::new(txs), kinks, start: 0, end, epoch }
    }

    #[inline]
    fn active_slice(&self) -> &[PendingTransaction<T>] {
        &self.txs[self.start..self.end]
    }

    #[inline]
    fn trim_dead_front(&mut self, tombstones: &FxHashMap<u64, u64>) {
        if tombstones.is_empty() {
            return
        }
        while self.start < self.end &&
            is_tombstoned(tombstones, self.txs[self.start].submission_id, self.epoch)
        {
            self.start += 1;
        }
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.start >= self.end
    }
}

/// Merges two ascending-sorted iterators of `(tx, kink)` pairs into parallel vectors.
fn merge_sorted_iters<T, A, B>(
    mut a: A,
    mut b: B,
    cap: usize,
) -> (Vec<PendingTransaction<T>>, Vec<u64>)
where
    T: TransactionOrdering,
    A: Iterator<Item = (PendingTransaction<T>, u64)>,
    B: Iterator<Item = (PendingTransaction<T>, u64)>,
{
    let mut out_txs = Vec::with_capacity(cap);
    let mut out_kinks = Vec::with_capacity(cap);
    let mut next_a = a.next();
    let mut next_b = b.next();

    loop {
        match (next_a, next_b) {
            (Some((at, ak)), Some((bt, bk))) => {
                if at <= bt {
                    out_txs.push(at);
                    out_kinks.push(ak);
                    next_a = a.next();
                    next_b = Some((bt, bk));
                } else {
                    out_txs.push(bt);
                    out_kinks.push(bk);
                    next_a = Some((at, ak));
                    next_b = b.next();
                }
            }
            (Some((at, ak)), None) => {
                out_txs.push(at);
                out_kinks.push(ak);
                for (tx, kink) in a {
                    out_txs.push(tx);
                    out_kinks.push(kink);
                }
                break
            }
            (None, Some((bt, bk))) => {
                out_txs.push(bt);
                out_kinks.push(bk);
                for (tx, kink) in b {
                    out_txs.push(tx);
                    out_kinks.push(kink);
                }
                break
            }
            (None, None) => break,
        }
    }
    (out_txs, out_kinks)
}

/// Merges `existing` (filtering out entries tombstoned at `existing.epoch`) with freshly built
/// `incoming` (all live), unwrapping `existing.txs` in place when unshared.
fn merge_runs<T: TransactionOrdering>(
    existing: PriorityRun<T>,
    incoming_txs: Vec<PendingTransaction<T>>,
    incoming_kinks: Vec<u64>,
    tombstones: &FxHashMap<u64, u64>,
) -> (Vec<PendingTransaction<T>>, Vec<u64>, usize) {
    let run_epoch = existing.epoch;
    let cap = (existing.end - existing.start) + incoming_txs.len();
    let mut dropped = 0usize;
    let b_iter = incoming_txs.into_iter().zip(incoming_kinks);

    let (out_txs, out_kinks) = match Arc::try_unwrap(existing.txs) {
        Ok(mut a_vec) => {
            let mut a_kinks = existing.kinks;
            let a_iter = a_vec
                .drain(existing.start..existing.end)
                .zip(a_kinks.drain(existing.start..existing.end))
                .filter(|(tx, _)| {
                    if is_tombstoned(tombstones, tx.submission_id, run_epoch) {
                        dropped += 1;
                        false
                    } else {
                        true
                    }
                });
            merge_sorted_iters(a_iter, b_iter, cap)
        }
        Err(arc) => {
            let a_iter = arc[existing.start..existing.end]
                .iter()
                .zip(existing.kinks[existing.start..existing.end].iter().copied())
                .filter_map(|(tx, kink)| {
                    if is_tombstoned(tombstones, tx.submission_id, run_epoch) {
                        dropped += 1;
                        None
                    } else {
                        Some((tx.clone(), kink))
                    }
                });
            merge_sorted_iters(a_iter, b_iter, cap)
        }
    };
    (out_txs, out_kinks, dropped)
}

/// Copy-on-write segmented priority set backed by geometrically merged sorted runs and a small
/// staging buffer, with O(1) generation-tagged tombstone removal and O(log N) snapshot cloning.
#[derive(Debug, Clone)]
struct SegmentedPrioritySet<T: TransactionOrdering> {
    /// Binary-counter levels of ascending-sorted runs (`level k` holds ~`HOT_CAP * 2^k` txs).
    runs: Vec<Option<PriorityRun<T>>>,
    /// Small staging buffer of recent inserts (length <= `HOT_CAP`).
    hot: Vec<PendingTransaction<T>>,
    /// Parallel `kink` values for `hot`.
    hot_kinks: Vec<u64>,
    /// Whether `hot` is currently sorted ascending.
    hot_sorted: bool,
    /// Inclusive bounds on `submission_id` values present in `hot` for O(1) miss checks on remove.
    hot_min_id: u64,
    hot_max_id: u64,
    /// Copy-on-write map from tombstoned `submission_id` to the max run epoch it invalidates.
    tombstones: Arc<FxHashMap<u64, u64>>,
    /// Monotonic epoch counter for runs.
    next_epoch: u64,
    /// Number of tombstoned entries currently occupying slots in `runs`.
    dead_count: usize,
    /// Exact number of live transactions across `runs` and `hot`.
    len: usize,
    /// Whether any transaction with `kink == 0` has been inserted into this set.
    has_zero_kink: bool,
}

impl<T: TransactionOrdering> Default for SegmentedPrioritySet<T> {
    fn default() -> Self {
        Self {
            runs: Vec::new(),
            hot: Vec::new(),
            hot_kinks: Vec::new(),
            hot_sorted: true,
            hot_min_id: u64::MAX,
            hot_max_id: 0,
            tombstones: Arc::new(FxHashMap::default()),
            next_epoch: 0,
            dead_count: 0,
            len: 0,
            has_zero_kink: false,
        }
    }
}

impl<T: TransactionOrdering> SegmentedPrioritySet<T> {
    #[cfg(any(test, feature = "test-utils"))]
    #[inline]
    const fn len(&self) -> usize {
        self.len
    }

    fn sort_hot_in_place(&mut self) {
        if self.hot_sorted || self.hot.len() <= 1 {
            self.hot_sorted = true;
            return
        }
        let mut paired: Vec<_> = self.hot.drain(..).zip(self.hot_kinks.drain(..)).collect();
        paired.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (tx, kink) in paired {
            self.hot.push(tx);
            self.hot_kinks.push(kink);
        }
        self.hot_sorted = true;
    }

    fn clear_all(&mut self) {
        self.runs.clear();
        self.hot.clear();
        self.hot_kinks.clear();
        self.hot_sorted = true;
        self.hot_min_id = u64::MAX;
        self.hot_max_id = 0;
        if !self.tombstones.is_empty() {
            Arc::make_mut(&mut self.tombstones).clear();
        }
        self.dead_count = 0;
        self.len = 0;
        self.has_zero_kink = false;
    }

    fn insert(&mut self, tx: PendingTransaction<T>, kink: u64) {
        let id = tx.submission_id;
        if id < self.hot_min_id {
            self.hot_min_id = id;
        }
        if id > self.hot_max_id {
            self.hot_max_id = id;
        }
        if self.hot_sorted && self.hot.last().is_some_and(|last| &tx < last) {
            self.hot_sorted = false;
        }
        self.hot.push(tx);
        self.hot_kinks.push(kink);
        if kink == 0 {
            self.has_zero_kink = true;
        }
        self.len += 1;

        if self.hot.len() >= HOT_CAP {
            let (batch_txs, batch_kinks) = if self.hot_sorted {
                (
                    std::mem::replace(&mut self.hot, Vec::with_capacity(HOT_CAP)),
                    std::mem::replace(&mut self.hot_kinks, Vec::with_capacity(HOT_CAP)),
                )
            } else {
                let mut paired: Vec<_> = self.hot.drain(..).zip(self.hot_kinks.drain(..)).collect();
                paired.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut txs = Vec::with_capacity(paired.len());
                let mut kinks = Vec::with_capacity(paired.len());
                for (tx, kink) in paired {
                    txs.push(tx);
                    kinks.push(kink);
                }
                (txs, kinks)
            };
            self.hot_sorted = true;
            self.hot_min_id = u64::MAX;
            self.hot_max_id = 0;
            self.push_sorted_run(batch_txs, batch_kinks);
        }
    }

    /// Pushes a sorted run of freshly built live items into the binary-counter levels.
    /// Does not modify `self.len`.
    fn push_sorted_run(&mut self, mut run: Vec<PendingTransaction<T>>, mut kinks: Vec<u64>) {
        if run.is_empty() {
            return
        }
        if !self.has_zero_kink && kinks.contains(&0) {
            self.has_zero_kink = true;
        }
        let start_level = (run.len() / HOT_CAP).max(1).ilog2() as usize;
        if self.runs.len() < start_level {
            self.runs.resize_with(start_level, || None);
        }
        for slot in &mut self.runs[start_level..] {
            if let Some(existing) = slot.take() {
                let dropped;
                (run, kinks, dropped) = merge_runs(existing, run, kinks, &self.tombstones);
                self.dead_count = self.dead_count.saturating_sub(dropped);
                if run.is_empty() {
                    return
                }
            } else {
                self.next_epoch += 1;
                *slot = Some(PriorityRun::from_vecs(run, kinks, self.next_epoch));
                return
            }
        }
        self.next_epoch += 1;
        self.runs.push(Some(PriorityRun::from_vecs(run, kinks, self.next_epoch)));
    }

    /// Pushes newly arrived sorted live items and increments `self.len`.
    fn push_new_sorted_run(&mut self, run: Vec<PendingTransaction<T>>, kinks: Vec<u64>) {
        self.len += run.len();
        self.push_sorted_run(run, kinks);
    }

    fn remove(&mut self, tx: &PendingTransaction<T>) -> bool {
        if self.len == 0 {
            return false
        }
        let id = tx.submission_id;
        if !self.hot.is_empty() &&
            id >= self.hot_min_id &&
            id <= self.hot_max_id &&
            let Some(pos) = self.hot.iter().position(|t| t.submission_id == id)
        {
            self.hot.swap_remove(pos);
            self.hot_kinks.swap_remove(pos);
            self.hot_sorted = self.hot.len() <= 1;
            if self.hot.is_empty() {
                self.hot_min_id = u64::MAX;
                self.hot_max_id = 0;
            }
            self.len -= 1;
            if self.len == 0 {
                self.clear_all();
            }
            return true
        }

        Arc::make_mut(&mut self.tombstones).insert(id, self.next_epoch);
        self.dead_count += 1;
        self.len -= 1;
        if self.len == 0 {
            self.clear_all();
            return true
        }
        self.maybe_compact();
        true
    }

    #[inline]
    fn maybe_compact(&mut self) {
        let dead_pressure = self.dead_count.max(self.tombstones.len());
        if dead_pressure >= 1024 && dead_pressure.saturating_mul(2) >= self.len {
            self.compact();
        }
    }

    /// Compacts all runs and `hot` into a single tombstone-free sorted run.
    fn compact(&mut self) {
        if self.len == 0 {
            self.clear_all();
            return
        }
        let mut merged_txs = Vec::new();
        let mut merged_kinks = Vec::new();
        if !self.hot.is_empty() {
            self.sort_hot_in_place();
            merged_txs = std::mem::take(&mut self.hot);
            merged_kinks = std::mem::take(&mut self.hot_kinks);
            self.hot_sorted = true;
            self.hot_min_id = u64::MAX;
            self.hot_max_id = 0;
        }
        let old_runs = std::mem::take(&mut self.runs);
        for run in old_runs.into_iter().flatten() {
            let _dropped;
            (merged_txs, merged_kinks, _dropped) =
                merge_runs(run, merged_txs, merged_kinks, &self.tombstones);
        }
        if !self.tombstones.is_empty() {
            Arc::make_mut(&mut self.tombstones).clear();
        }
        self.dead_count = 0;
        self.len = merged_txs.len();
        self.has_zero_kink = merged_kinks.contains(&0);
        if !merged_txs.is_empty() {
            self.next_epoch += 1;
            self.runs.push(Some(PriorityRun::from_vecs(merged_txs, merged_kinks, self.next_epoch)));
        }
    }

    /// Prepares `hot` and trims leading tombstones from runs before eviction iteration.
    fn prepare_for_eviction(&mut self) {
        self.sort_hot_in_place();
        if !self.tombstones.is_empty() {
            for slot in &mut self.runs {
                if let Some(run) = slot {
                    let before = run.start;
                    run.trim_dead_front(&self.tombstones);
                    self.dead_count = self.dead_count.saturating_sub(run.start - before);
                    if run.is_empty() {
                        *slot = None;
                    }
                }
            }
        }
    }

    /// Scans `kinks` sequentially for `kink == 0 || kink < kink_threshold` and tombstones any
    /// removed or reordered transactions without touching clean entries in `run.txs`.
    fn update_in_place<F>(&mut self, kink_threshold: u64, mut f: F)
    where
        F: FnMut(&mut PendingTransaction<T>, u64) -> UpdateAction,
    {
        let mut reordered: Vec<(PendingTransaction<T>, u64)> = Vec::new();

        if !self.hot.is_empty() {
            let old_hot = std::mem::take(&mut self.hot);
            let old_kinks = std::mem::take(&mut self.hot_kinks);
            for (mut tx, kink) in old_hot.into_iter().zip(old_kinks) {
                if kink > 0 && kink >= kink_threshold {
                    self.hot.push(tx);
                    self.hot_kinks.push(kink);
                    continue
                }
                match f(&mut tx, kink) {
                    UpdateAction::Keep => {
                        self.hot.push(tx);
                        self.hot_kinks.push(kink);
                    }
                    UpdateAction::Remove => {
                        self.len -= 1;
                    }
                    UpdateAction::Reorder(new_kink) => {
                        self.len -= 1;
                        reordered.push((tx, new_kink));
                    }
                }
            }
            self.hot_sorted = self.hot.len() <= 1;
            if self.hot.is_empty() {
                self.hot_min_id = u64::MAX;
                self.hot_max_id = 0;
            }
        }

        let mut to_tombstone = Vec::new();
        for slot in &self.runs {
            let Some(run) = slot else { continue };
            let kinks = &run.kinks[run.start..run.end];
            let txs = &run.txs[run.start..run.end];
            let run_epoch = run.epoch;
            for i in 0..kinks.len() {
                let kink = kinks[i];
                if kink > 0 && kink >= kink_threshold {
                    continue
                }
                let tx_ref = &txs[i];
                if is_tombstoned(&self.tombstones, tx_ref.submission_id, run_epoch) {
                    continue
                }
                let mut tx = tx_ref.clone();
                match f(&mut tx, kink) {
                    UpdateAction::Keep => {}
                    UpdateAction::Remove => {
                        to_tombstone.push(tx.submission_id);
                    }
                    UpdateAction::Reorder(new_kink) => {
                        to_tombstone.push(tx.submission_id);
                        reordered.push((tx, new_kink));
                    }
                }
            }
        }

        if !to_tombstone.is_empty() {
            let t_epoch = self.next_epoch;
            let tombstones = Arc::make_mut(&mut self.tombstones);
            for &id in &to_tombstone {
                tombstones.insert(id, t_epoch);
            }
            self.dead_count += to_tombstone.len();
            self.len = self.len.saturating_sub(to_tombstone.len());
        }

        if !reordered.is_empty() {
            reordered.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let mut r_txs = Vec::with_capacity(reordered.len());
            let mut r_kinks = Vec::with_capacity(reordered.len());
            for (tx, kink) in reordered {
                r_txs.push(tx);
                r_kinks.push(kink);
            }
            self.push_new_sorted_run(r_txs, r_kinks);
        }

        if self.len == 0 {
            self.clear_all();
        } else {
            self.maybe_compact();
        }
    }

    /// Prunes all transactions with `tx.priority < cutoff` in O(log N) per run via binary search.
    fn prune_below_cutoff(
        &mut self,
        cutoff: &Priority<T::PriorityValue>,
        removed_senders: &mut Vec<SenderId>,
    ) {
        if self.len == 0 {
            return
        }
        let mut removed = 0usize;
        let mut trimmed_dead = 0usize;

        for slot in &mut self.runs {
            let Some(run) = slot.as_mut() else { continue };
            let slice = run.active_slice();
            let cut = slice.partition_point(|tx| &tx.priority < cutoff);
            if cut == 0 {
                continue
            }
            for tx in &slice[..cut] {
                if is_tombstoned(&self.tombstones, tx.submission_id, run.epoch) {
                    trimmed_dead += 1;
                } else {
                    removed_senders.push(tx.transaction.sender_id());
                    removed += 1;
                }
            }
            run.start += cut;
            if run.is_empty() {
                *slot = None;
            }
        }

        if !self.hot.is_empty() {
            let mut write = 0usize;
            for read in 0..self.hot.len() {
                if &self.hot[read].priority < cutoff {
                    removed_senders.push(self.hot[read].transaction.sender_id());
                    removed += 1;
                } else {
                    if write != read {
                        self.hot.swap(write, read);
                        self.hot_kinks.swap(write, read);
                    }
                    write += 1;
                }
            }
            if write < self.hot.len() {
                self.hot.truncate(write);
                self.hot_kinks.truncate(write);
                self.hot_sorted = self.hot.len() <= 1;
                if self.hot.is_empty() {
                    self.hot_min_id = u64::MAX;
                    self.hot_max_id = 0;
                }
            }
        }

        self.dead_count = self.dead_count.saturating_sub(trimmed_dead);
        self.len = self.len.saturating_sub(removed);
        if self.len == 0 {
            self.clear_all();
        } else {
            self.maybe_compact();
        }
    }

    /// Extracts all live transactions with `kink > 0 && kink >= threshold` (newly uncapped when
    /// base fee drops) via sequential `kinks` scan + tombstoning, never touching clean entries.
    fn extract_kink_ge(&mut self, threshold: u64) -> Vec<(PendingTransaction<T>, u64)> {
        let mut extracted = Vec::new();
        if self.len == 0 {
            return extracted
        }

        let mut to_tombstone = Vec::new();
        for slot in &self.runs {
            let Some(run) = slot else { continue };
            let kinks = &run.kinks[run.start..run.end];
            let txs = &run.txs[run.start..run.end];
            let run_epoch = run.epoch;
            for i in 0..kinks.len() {
                let kink = kinks[i];
                if kink > 0 && kink >= threshold {
                    let tx = &txs[i];
                    if !is_tombstoned(&self.tombstones, tx.submission_id, run_epoch) {
                        to_tombstone.push(tx.submission_id);
                        extracted.push((tx.clone(), kink));
                    }
                }
            }
        }

        if !to_tombstone.is_empty() {
            let t_epoch = self.next_epoch;
            let tombstones = Arc::make_mut(&mut self.tombstones);
            for &id in &to_tombstone {
                tombstones.insert(id, t_epoch);
            }
            self.dead_count += to_tombstone.len();
            self.len = self.len.saturating_sub(to_tombstone.len());
        }

        if !self.hot.is_empty() {
            let mut write = 0usize;
            for read in 0..self.hot.len() {
                let kink = self.hot_kinks[read];
                if kink > 0 && kink >= threshold {
                    extracted.push((self.hot[read].clone(), kink));
                    self.len -= 1;
                } else {
                    if write != read {
                        self.hot.swap(write, read);
                        self.hot_kinks.swap(write, read);
                    }
                    write += 1;
                }
            }
            if write < self.hot.len() {
                self.hot.truncate(write);
                self.hot_kinks.truncate(write);
                self.hot_sorted = self.hot.len() <= 1;
                if self.hot.is_empty() {
                    self.hot_min_id = u64::MAX;
                    self.hot_max_id = 0;
                }
            }
        }

        if self.len == 0 {
            self.clear_all();
        } else {
            self.maybe_compact();
        }
        extracted
    }

    fn push_rev_slices(&self, shift_base_fee: Option<u64>, slices: &mut Vec<RunSlice<T>>) {
        if self.len == 0 {
            return
        }
        let tombstones = Arc::clone(&self.tombstones);
        for slot in &self.runs {
            if let Some(run) = slot &&
                let Some(slice) = RunSlice::new(
                    Arc::clone(&run.txs),
                    run.start,
                    run.end,
                    run.epoch,
                    Arc::clone(&tombstones),
                    shift_base_fee,
                )
            {
                slices.push(slice);
            }
        }
        if !self.hot.is_empty() {
            let mut hot = self.hot.clone();
            if !self.hot_sorted {
                hot.sort_unstable();
            }
            let end = hot.len();
            // `hot` entries are always newer than any existing tombstone (`u64::MAX`).
            if let Some(slice) =
                RunSlice::new(Arc::new(hot), 0, end, u64::MAX, tombstones, shift_base_fee)
            {
                slices.push(slice);
            }
        }
    }

    fn push_iter_streams<'a>(
        &'a self,
        shift_base_fee: Option<u64>,
        streams: &mut Vec<IterStream<'a, T>>,
    ) {
        if self.len == 0 {
            return
        }
        for run in self.runs.iter().flatten() {
            let mut slice = run.active_slice();
            while let Some(first) = slice.first() &&
                is_tombstoned(&self.tombstones, first.submission_id, run.epoch)
            {
                slice = &slice[1..];
            }
            if !slice.is_empty() {
                streams.push(IterStream {
                    slice,
                    run_epoch: run.epoch,
                    tombstones: &self.tombstones,
                    shift_base_fee,
                });
            }
        }
        if !self.hot.is_empty() {
            debug_assert!(self.hot_sorted, "prepare_for_eviction must be called before iter");
            streams.push(IterStream {
                slice: self.hot.as_slice(),
                run_epoch: u64::MAX,
                tombstones: &self.tombstones,
                shift_base_fee,
            });
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn contains(&self, tx: &PendingTransaction<T>) -> bool {
        if self.hot.iter().any(|t| t.submission_id == tx.submission_id) {
            return true
        }
        for slot in &self.runs {
            if let Some(run) = slot &&
                !is_tombstoned(&self.tombstones, tx.submission_id, run.epoch) &&
                run.active_slice().iter().any(|t| t.submission_id == tx.submission_id)
            {
                return true
            }
        }
        false
    }

    #[cfg(any(test, feature = "test-utils"))]
    fn assert_invariants(&self) {
        let mut total = self.hot.len();
        for slot in &self.runs {
            let Some(run) = slot else { continue };
            let slice = run.active_slice();
            let mut prev: Option<&PendingTransaction<T>> = None;
            for tx in slice {
                if let Some(p) = prev {
                    assert!(p < tx, "PriorityRun out of order");
                }
                prev = Some(tx);
                if !is_tombstoned(&self.tombstones, tx.submission_id, run.epoch) {
                    total += 1;
                }
            }
        }
        assert_eq!(total, self.len, "SegmentedPrioritySet len mismatch");
        let max_tombstones = 1024usize.max(self.len.div_ceil(2));
        assert!(
            self.tombstones.len() <= max_tombstones,
            "SegmentedPrioritySet tombstones exceeded bound: {} > {}",
            self.tombstones.len(),
            max_tombstones
        );
    }
}

/// Two-regime priority set splitting independent transactions into `uncapped` (ordered by constant
/// `max_priority_fee`) and `capped` (ordered by `max_fee_per_gas`, whose relative order is
/// invariant across base-fee changes).
#[derive(Debug, Clone)]
pub(crate) struct TwoRegimePrioritySet<T: TransactionOrdering> {
    uncapped: SegmentedPrioritySet<T>,
    capped: SegmentedPrioritySet<T>,
}

impl<T: TransactionOrdering> Default for TwoRegimePrioritySet<T> {
    fn default() -> Self {
        Self { uncapped: SegmentedPrioritySet::default(), capped: SegmentedPrioritySet::default() }
    }
}

impl<T: TransactionOrdering> TwoRegimePrioritySet<T> {
    #[cfg(any(test, feature = "test-utils"))]
    #[inline]
    pub(crate) const fn len(&self) -> usize {
        self.uncapped.len() + self.capped.len()
    }

    /// Inserts `tx` into `capped` or `uncapped`, returning `true` if stored in `capped`.
    pub(crate) fn insert(
        &mut self,
        tx: PendingTransaction<T>,
        ordering: &T,
        tx_base_fee: u64,
        current_base_fee: u64,
    ) -> bool {
        let kink = ordering.priority_invariant_up_to_base_fee(&tx.transaction.transaction);
        if tx_base_fee == current_base_fee &&
            tx.transaction.max_fee_per_gas() >= current_base_fee as u128 &&
            let Some(cap_prio) = ordering.capped_priority(&tx.transaction.transaction)
        {
            if kink > 0 && kink >= current_base_fee {
                self.uncapped.insert(tx, kink);
                return false
            }
            let capped_tx = PendingTransaction {
                submission_id: tx.submission_id,
                transaction: tx.transaction,
                priority: cap_prio,
            };
            self.capped.insert(capped_tx, kink);
            return true
        }
        // Fallback for non-two-regime custom orderings or mismatched/underpriced test inserts.
        // Mark `kink = 0` when mismatched so the next `update_base_fee` reconciles it.
        let eff_kink = if tx_base_fee == current_base_fee &&
            tx.transaction.max_fee_per_gas() >= current_base_fee as u128
        {
            kink
        } else {
            0
        };
        self.uncapped.insert(tx, eff_kink);
        false
    }

    /// Inserts an already-classified transaction directly into `capped` or `uncapped` without
    /// recomputing its priority against `current_base_fee`.
    pub(crate) fn insert_classified(
        &mut self,
        tx: PendingTransaction<T>,
        kink: u64,
        is_capped: bool,
    ) {
        if is_capped {
            self.capped.insert(tx, kink);
        } else {
            self.uncapped.insert(tx, kink);
        }
    }

    #[inline]
    pub(crate) fn remove(&mut self, tx: &PendingTransaction<T>, is_capped: bool) -> bool {
        if is_capped {
            self.capped.remove(tx)
        } else {
            self.uncapped.remove(tx)
        }
    }

    #[inline]
    pub(crate) fn prepare_for_eviction(&mut self) {
        self.uncapped.prepare_for_eviction();
        self.capped.prepare_for_eviction();
    }

    /// Updates both regimes for a transition from `old_base_fee` to `new_base_fee`, invoking
    /// `on_regime_or_priority` whenever a surviving transaction changes regime or priority.
    pub(crate) fn update_base_fee<F>(
        &mut self,
        old_base_fee: u64,
        new_base_fee: u64,
        max_seen_base_fee: u64,
        ordering: &T,
        removed_senders: &mut Vec<SenderId>,
        mut on_regime_or_priority: F,
    ) where
        F: FnMut(SenderId, Option<Priority<T::PriorityValue>>, bool),
    {
        let cutoff = ordering.capped_base_fee_cutoff(new_base_fee);

        // 1. Prune priced-out capped transactions in O(log N) per run when base fee rises.
        if self.capped.len > 0 &&
            new_base_fee > old_base_fee &&
            let Some(cutoff) = &cutoff
        {
            self.capped.prune_below_cutoff(cutoff, removed_senders);
        }

        // 2. When base fee drops, promote newly uncapped transactions from `capped` -> `uncapped`.
        if self.capped.len > 0 && new_base_fee < old_base_fee {
            let promoted = self.capped.extract_kink_ge(new_base_fee);
            if !promoted.is_empty() {
                let mut items = Vec::with_capacity(promoted.len());
                for (mut tx, kink) in promoted {
                    let new_prio = ordering.priority(&tx.transaction.transaction, new_base_fee);
                    tx.priority = new_prio.clone();
                    on_regime_or_priority(tx.transaction.sender_id(), Some(new_prio), false);
                    items.push((tx, kink));
                }
                items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut txs = Vec::with_capacity(items.len());
                let mut kinks = Vec::with_capacity(items.len());
                for (tx, kink) in items {
                    txs.push(tx);
                    kinks.push(kink);
                }
                self.uncapped.push_new_sorted_run(txs, kinks);
            }
        }

        // 3. Scan `uncapped` only when base fee rose, or `uncapped` has `kink == 0` / higher seen
        //    base fee (0 ns on base-fee drops for standard EIP-1559 pools).
        let needs_uncapped_scan = new_base_fee > old_base_fee ||
            self.uncapped.has_zero_kink ||
            max_seen_base_fee > old_base_fee ||
            cutoff.is_none();

        if needs_uncapped_scan && self.uncapped.len > 0 {
            let kink_threshold = max_seen_base_fee.max(new_base_fee);
            let mut newly_capped: Vec<(PendingTransaction<T>, u64)> = Vec::new();
            let supports_two_regime = cutoff.is_some();

            self.uncapped.update_in_place(kink_threshold, |tx, kink| {
                if tx.transaction.max_fee_per_gas() < new_base_fee as u128 {
                    removed_senders.push(tx.transaction.sender_id());
                    return UpdateAction::Remove
                }
                if supports_two_regime &&
                    let Some(cap_prio) = ordering.capped_priority(&tx.transaction.transaction)
                {
                    // Recompute true kink when `kink == 0` (could be a mismatched-base-fee insert).
                    let real_kink = if kink == 0 {
                        ordering.priority_invariant_up_to_base_fee(&tx.transaction.transaction)
                    } else {
                        kink
                    };
                    if real_kink == 0 || real_kink < new_base_fee {
                        on_regime_or_priority(tx.transaction.sender_id(), None, true);
                        newly_capped.push((
                            PendingTransaction {
                                submission_id: tx.submission_id,
                                transaction: tx.transaction.clone(),
                                priority: cap_prio,
                            },
                            real_kink,
                        ));
                        return UpdateAction::Remove
                    }
                    let new_prio = ordering.priority(&tx.transaction.transaction, new_base_fee);
                    if tx.priority == new_prio && kink == real_kink {
                        return UpdateAction::Keep
                    }
                    tx.priority = new_prio.clone();
                    on_regime_or_priority(tx.transaction.sender_id(), Some(new_prio), false);
                    return UpdateAction::Reorder(real_kink)
                }
                let new_prio = ordering.priority(&tx.transaction.transaction, new_base_fee);
                if tx.priority == new_prio {
                    return UpdateAction::Keep
                }
                tx.priority = new_prio.clone();
                on_regime_or_priority(tx.transaction.sender_id(), Some(new_prio), false);
                UpdateAction::Reorder(kink)
            });

            if !newly_capped.is_empty() {
                newly_capped.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut txs = Vec::with_capacity(newly_capped.len());
                let mut kinks = Vec::with_capacity(newly_capped.len());
                for (tx, kink) in newly_capped {
                    txs.push(tx);
                    kinks.push(kink);
                }
                self.capped.push_new_sorted_run(txs, kinks);
            }
        }
    }

    pub(crate) fn rev_cursor(&self, current_base_fee: u64) -> ChunkedRevCursor<T> {
        let mut slices = Vec::with_capacity(self.uncapped.runs.len() + self.capped.runs.len() + 2);
        self.uncapped.push_rev_slices(None, &mut slices);
        self.capped.push_rev_slices(Some(current_base_fee), &mut slices);
        ChunkedRevCursor::new(slices)
    }

    pub(crate) fn iter(&self, current_base_fee: u64) -> SegmentedIter<'_, T> {
        let mut streams = Vec::with_capacity(self.uncapped.runs.len() + self.capped.runs.len() + 2);
        self.uncapped.push_iter_streams(None, &mut streams);
        self.capped.push_iter_streams(Some(current_base_fee), &mut streams);
        SegmentedIter { streams }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn contains(&self, tx: &PendingTransaction<T>, is_capped: bool) -> bool {
        if is_capped {
            self.capped.contains(tx)
        } else {
            self.uncapped.contains(tx)
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        self.uncapped.assert_invariants();
        self.capped.assert_invariants();
    }
}

struct IterStream<'a, T: TransactionOrdering> {
    slice: &'a [PendingTransaction<T>],
    run_epoch: u64,
    tombstones: &'a FxHashMap<u64, u64>,
    shift_base_fee: Option<u64>,
}

/// Ascending (worst-to-best) k-way merge iterator over a [`TwoRegimePrioritySet`].
pub(crate) struct SegmentedIter<'a, T: TransactionOrdering> {
    streams: Vec<IterStream<'a, T>>,
}

impl<'a, T: TransactionOrdering> Iterator for SegmentedIter<'a, T> {
    type Item = (&'a PendingTransaction<T>, Option<u64>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.streams.is_empty() {
            return None
        }
        let mut best_idx = 0usize;
        let mut best_tx = &self.streams[0].slice[0];
        let mut best_shift = self.streams[0].shift_base_fee;
        for (i, stream) in self.streams.iter().enumerate().skip(1) {
            let cand = &stream.slice[0];
            if cmp_effective_asc(cand, stream.shift_base_fee, best_tx, best_shift) == Ordering::Less
            {
                best_idx = i;
                best_tx = cand;
                best_shift = stream.shift_base_fee;
            }
        }

        let tombstones = self.streams[best_idx].tombstones;
        let run_epoch = self.streams[best_idx].run_epoch;
        let mut rest = &self.streams[best_idx].slice[1..];
        if !tombstones.is_empty() {
            while let Some(first) = rest.first() &&
                is_tombstoned(tombstones, first.submission_id, run_epoch)
            {
                rest = &rest[1..];
            }
        }
        if rest.is_empty() {
            self.streams.swap_remove(best_idx);
        } else {
            self.streams[best_idx].slice = rest;
        }
        Some((best_tx, best_shift))
    }
}

#[derive(Debug)]
struct RunSlice<T: TransactionOrdering> {
    top_priority: Priority<T::PriorityValue>,
    top_submission_id: u64,
    txs: Arc<Vec<PendingTransaction<T>>>,
    tombstones: Arc<FxHashMap<u64, u64>>,
    run_epoch: u64,
    shift_base_fee: Option<u64>,
    start: usize,
    end: usize,
}

impl<T: TransactionOrdering> RunSlice<T> {
    fn new(
        txs: Arc<Vec<PendingTransaction<T>>>,
        start: usize,
        mut end: usize,
        run_epoch: u64,
        tombstones: Arc<FxHashMap<u64, u64>>,
        shift_base_fee: Option<u64>,
    ) -> Option<Self> {
        if !tombstones.is_empty() {
            while start < end && is_tombstoned(&tombstones, txs[end - 1].submission_id, run_epoch) {
                end -= 1;
            }
        }
        if start >= end {
            return None
        }
        let top = &txs[end - 1];
        let top_priority = effective_priority(top, shift_base_fee);
        let top_submission_id = top.submission_id;
        Some(Self {
            top_priority,
            top_submission_id,
            txs,
            tombstones,
            run_epoch,
            shift_base_fee,
            start,
            end,
        })
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.start >= self.end
    }

    #[inline]
    fn cmp_top(&self, other: &Self) -> Ordering {
        self.top_priority
            .cmp(&other.top_priority)
            .then_with(|| other.top_submission_id.cmp(&self.top_submission_id))
    }

    #[inline]
    fn advance_after_pop(&mut self) {
        if !self.tombstones.is_empty() {
            while self.start < self.end &&
                is_tombstoned(
                    &self.tombstones,
                    self.txs[self.end - 1].submission_id,
                    self.run_epoch,
                )
            {
                self.end -= 1;
            }
        }
        if self.start < self.end {
            let top = &self.txs[self.end - 1];
            self.top_priority = effective_priority(top, self.shift_base_fee);
            self.top_submission_id = top.submission_id;
        }
    }
}

/// Owned descending (best-to-worst) k-way max-heap cursor over a copy-on-write snapshot of
/// [`TwoRegimePrioritySet`].
#[derive(Debug)]
pub(crate) struct ChunkedRevCursor<T: TransactionOrdering> {
    /// Binary max-heap of non-empty run slices ordered by their highest remaining transaction.
    runs: Vec<RunSlice<T>>,
}

impl<T: TransactionOrdering> ChunkedRevCursor<T> {
    fn new(runs: Vec<RunSlice<T>>) -> Self {
        let mut cursor = Self { runs };
        let n = cursor.runs.len();
        for i in (0..n / 2).rev() {
            cursor.sift_down(i);
        }
        cursor
    }

    #[inline]
    fn sift_down(&mut self, mut idx: usize) {
        let len = self.runs.len();
        loop {
            let left = 2 * idx + 1;
            if left >= len {
                break
            }
            let right = left + 1;
            let best =
                if right < len && self.runs[right].cmp_top(&self.runs[left]) == Ordering::Greater {
                    right
                } else {
                    left
                };
            if self.runs[best].cmp_top(&self.runs[idx]) == Ordering::Greater {
                self.runs.swap(idx, best);
                idx = best;
            } else {
                break
            }
        }
    }

    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    #[inline]
    pub(crate) fn peek_key(&self) -> Option<(&Priority<T::PriorityValue>, u64)> {
        self.runs.first().map(|r| (&r.top_priority, r.top_submission_id))
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn peek(&self) -> Option<&PendingTransaction<T>> {
        self.runs.first().map(|r| &r.txs[r.end - 1])
    }

    #[inline]
    pub(crate) fn pop(&mut self) -> Option<PendingTransaction<T>> {
        if self.runs.is_empty() {
            return None
        }
        let tx = {
            let top_run = &mut self.runs[0];
            top_run.end -= 1;
            let mut tx = top_run.txs[top_run.end].clone();
            if top_run.shift_base_fee.is_some() {
                tx.priority = top_run.top_priority.clone();
            }
            top_run.advance_after_pop();
            tx
        };
        if self.runs[0].is_empty() {
            self.runs.swap_remove(0);
            if self.runs.len() > 1 {
                self.sift_down(0);
            }
        } else if self.runs.len() > 1 {
            self.sift_down(0);
        }
        Some(tx)
    }

    /// Visits every unyielded live transaction remaining in this cursor.
    pub(crate) fn for_each_remaining(&self, mut f: impl FnMut(&PendingTransaction<T>)) {
        for run in &self.runs {
            for tx in &run.txs[run.start..run.end] {
                if !is_tombstoned(&run.tombstones, tx.submission_id, run.run_epoch) {
                    f(tx);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn remaining_len(&self) -> usize {
        let mut count = 0;
        self.for_each_remaining(|_| count += 1);
        count
    }

    #[cfg(test)]
    pub(crate) fn contains_id(&self, id: &TransactionId) -> bool {
        let mut found = false;
        self.for_each_remaining(|tx| {
            if tx.transaction.id() == id {
                found = true;
            }
        });
        found
    }

    #[cfg(test)]
    pub(crate) fn contains_tx(&self, target: &PendingTransaction<T>) -> bool {
        let mut found = false;
        self.for_each_remaining(|tx| {
            if tx.submission_id == target.submission_id {
                found = true;
            }
        });
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pool::pending::PendingPool,
        test_utils::{MockOrdering, MockTransaction, MockTransactionFactory},
        LocalTransactionConfig, SubPoolLimit, TransactionOrigin,
    };
    use alloy_primitives::{Address, TxHash};
    use proptest::prelude::*;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn two_regime_oscillation_matches_reference_order() {
        let mut f = MockTransactionFactory::default();
        let ordering = MockOrdering::default();
        let mut pool = PendingPool::new(ordering.clone());
        let mut reference = BTreeMap::new();

        let mut base_fee: u64 = 10_000;
        // Mix of uncapped, near-kink, capped/legacy, and multi-tx senders.
        for i in 0..800u64 {
            let sender = Address::with_last_byte((i % 200) as u8);
            let mut tx = MockTransaction::eip1559();
            let max_fee = 10_000 + (i * 37 % 8_000) as u128;
            let prio =
                if i % 5 == 0 { max_fee } else { (100 + (i * 53 % 5_000) as u128).min(max_fee) };
            let nonce = i / 200;
            tx.set_sender(sender).set_nonce(nonce).set_max_fee(max_fee).set_priority_fee(prio);
            let valid = Arc::new(f.validated(tx));
            pool.add_transaction(valid.clone(), base_fee);
            reference.insert(*valid.id(), (valid, i));
        }

        // Oscillate base fee up, down, up, down across kinks and verify exact parity on every step.
        for next_bf in [10_500u64, 10_100, 12_000, 10_200, 14_000, 9_500, 11_000] {
            let removed = pool.update_base_fee(next_bf);
            base_fee = next_bf;
            for tx in removed {
                reference.remove(tx.id());
            }
            pool.assert_invariants();

            // Compute expected best order independently by unlocking each sender's next nonce.
            let expected = reference_best_order(&reference, &ordering, base_fee);
            let mut got = Vec::new();
            let mut iter = pool.best();
            while let Some((tx, prio)) = iter.next_tx_and_priority() {
                got.push((*tx.hash(), prio));
            }
            assert_eq!(got, expected, "best() order mismatch at base_fee={base_fee}");
        }
    }

    #[test]
    fn mismatched_base_fee_insert_reconciles_on_update() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Insert initial tx at base_fee = 10_000.
        let mut tx1 = MockTransaction::eip1559();
        tx1.set_sender(Address::with_last_byte(1))
            .set_nonce(0)
            .set_max_fee(20_000)
            .set_priority_fee(500);
        pool.add_transaction(Arc::new(f.validated(tx1)), 10_000);

        // Insert a second tx at a lower base_fee (9_000) without calling update_base_fee first,
        // including a dependent nonce = 1 with high kink (15_000).
        let mut tx2 = MockTransaction::eip1559();
        tx2.set_sender(Address::with_last_byte(2))
            .set_nonce(0)
            .set_max_fee(18_000)
            .set_priority_fee(3_000);
        let mut tx2_dep = MockTransaction::eip1559();
        tx2_dep
            .set_sender(Address::with_last_byte(2))
            .set_nonce(1)
            .set_max_fee(18_000)
            .set_priority_fee(3_000);
        pool.add_transaction(Arc::new(f.validated(tx2)), 9_000);
        pool.add_transaction(Arc::new(f.validated(tx2_dep)), 9_000);

        // Now raise base_fee to 9_500 (< 10_000): tx2 and tx2_dep have kink = 15_000 >= 9_500 and
        // must remain uncapped (priority = 3_000, not capped 18_000 - 9_500 = 8_500).
        let removed = pool.update_base_fee(9_500);
        assert!(removed.is_empty());
        pool.assert_invariants();

        let yielded: Vec<_> = pool.best().collect();
        assert_eq!(yielded.len(), 3);
        assert_eq!(yielded[0].sender(), Address::with_last_byte(2));
        assert_eq!(yielded[0].nonce(), 0);
        assert_eq!(yielded[1].sender(), Address::with_last_byte(2));
        assert_eq!(yielded[1].nonce(), 1);
        assert_eq!(yielded[2].sender(), Address::with_last_byte(1));
    }

    /// Computes the exact expected `(TxHash, Priority)` best-transaction order from an independent
    /// map of `(TransactionId -> (tx, submission_id))` at `base_fee`.
    type RefTxEntry = (Arc<crate::ValidPoolTransaction<MockTransaction>>, u64, Priority<u128>);

    fn reference_best_order_with_sub(
        txs: &BTreeMap<TransactionId, RefTxEntry>,
    ) -> Vec<(TxHash, Priority<u128>)> {
        let mut remaining = txs.clone();
        let mut ready: BTreeSet<(Priority<u128>, std::cmp::Reverse<u64>, TransactionId)> =
            BTreeSet::new();
        for (&id, &(_, sub_id, ref prio)) in &remaining {
            let has_anc = id.unchecked_ancestor().is_some_and(|anc| remaining.contains_key(&anc));
            if !has_anc {
                ready.insert((prio.clone(), std::cmp::Reverse(sub_id), id));
            }
        }
        let mut out = Vec::with_capacity(remaining.len());
        while let Some((prio, _, id)) = ready.pop_last() {
            let (tx, _, _) = remaining.remove(&id).unwrap();
            out.push((*tx.hash(), prio));
            let next_id = TransactionId::new(id.sender, id.nonce + 1);
            if let Some((_, sub_id, next_prio)) = remaining.get(&next_id) {
                ready.insert((next_prio.clone(), std::cmp::Reverse(*sub_id), next_id));
            }
        }
        out
    }

    fn reference_best_order(
        txs: &BTreeMap<TransactionId, (Arc<crate::ValidPoolTransaction<MockTransaction>>, u64)>,
        ordering: &MockOrdering,
        base_fee: u64,
    ) -> Vec<(TxHash, Priority<u128>)> {
        let mut by_id = BTreeMap::new();
        for (&id, (tx, sub_id)) in txs {
            let prio = ordering.priority(&tx.transaction, base_fee);
            by_id.insert(id, (tx.clone(), *sub_id, prio));
        }
        reference_best_order_with_sub(&by_id)
    }

    #[test]
    fn head_prune_after_base_fee_decrease_preserves_child_priority() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let sender_a = Address::with_last_byte(0x01);
        let sender_b = Address::with_last_byte(0x02);

        // Insert head A0 at base_fee = 100.
        let a0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender_a)
                .set_nonce(0)
                .set_max_fee(200)
                .set_priority_fee(10)
                .clone(),
        );
        pool.add_transaction(a0.clone(), 100);

        // Base fee decreases to 50 without calling `PendingPool::update_base_fee`.
        // Insert legacy child A1 (gas_price = 150 -> tip = 100 at base_fee = 50) and
        // competing head B0 (tip = 75 at base_fee = 50).
        let a1 = f.validated_arc(
            MockTransaction::legacy().set_sender(sender_a).set_nonce(1).set_gas_price(150).clone(),
        );
        let b0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender_b)
                .set_nonce(0)
                .set_max_fee(200)
                .set_priority_fee(75)
                .clone(),
        );
        pool.add_transaction(a1.clone(), 50);
        pool.add_transaction(b0.clone(), 50);

        // Prune mined head A0: A1 must retain its stored priority (100) and beat B0 (75).
        pool.remove_transaction(a0.id());
        pool.assert_invariants();

        let mut iter = pool.best();
        let (first, first_prio) = iter.next_tx_and_priority().unwrap();
        let (second, second_prio) = iter.next_tx_and_priority().unwrap();
        assert_eq!(first.hash(), a1.hash());
        assert_eq!(first_prio, Priority::Value(100));
        assert_eq!(second.hash(), b0.hash());
        assert_eq!(second_prio, Priority::Value(75));
    }

    #[test]
    fn update_base_fee_demotes_local_and_non_local_in_sender_id_order() {
        let mut f = MockTransactionFactory::default();
        let sender_a = Address::with_last_byte(0x01);
        let sender_b = Address::with_last_byte(0x02);
        let local_cfg = Arc::new(LocalTransactionConfig::default());
        let mut pool =
            PendingPool::new(MockOrdering::default()).with_local_transactions_config(local_cfg);

        // Sender A < B; A is Local, B is External, both have identical caps.
        let mut tx_a = f.validated(
            MockTransaction::eip1559()
                .set_sender(sender_a)
                .set_nonce(0)
                .set_max_fee(100)
                .set_priority_fee(10)
                .clone(),
        );
        tx_a.origin = TransactionOrigin::Local;
        let tx_a = Arc::new(tx_a);

        let tx_b = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender_b)
                .set_nonce(0)
                .set_max_fee(100)
                .set_priority_fee(10)
                .clone(),
        );
        assert!(tx_a.sender_id() < tx_b.sender_id());

        pool.add_transaction(tx_a.clone(), 50);
        pool.add_transaction(tx_b.clone(), 50);

        let removed = pool.update_base_fee(150);
        let removed_ids: Vec<_> = removed.iter().map(|tx| *tx.id()).collect();
        assert_eq!(removed_ids, vec![*tx_a.id(), *tx_b.id()]);
        pool.assert_invariants();
    }

    #[test]
    fn tombstone_map_stays_bounded_under_churn_past_hot_cap() {
        let mut f = MockTransactionFactory::default();
        let ordering = MockOrdering::default();
        let mut set = SegmentedPrioritySet::<MockOrdering>::default();

        // Insert 513 items (> HOT_CAP = 512) to force a flushed run, then churn removals and
        // inserts repeatedly while keeping a non-empty surviving set.
        let mut live = Vec::new();
        let mut next_sub = 0u64;
        for i in 0..520u64 {
            let tx = f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(Address::from_slice(
                        &[0u8; 12].into_iter().chain(i.to_be_bytes()).collect::<Vec<_>>(),
                    ))
                    .set_nonce(0)
                    .set_max_fee(1000)
                    .set_priority_fee((i % 50 + 1) as u128)
                    .clone(),
            );
            let ptx = PendingTransaction {
                submission_id: next_sub,
                priority: ordering.priority(&tx.transaction, 100),
                transaction: tx,
            };
            next_sub += 1;
            set.insert(ptx.clone(), 900);
            live.push(ptx);
        }

        for round in 0..4000u64 {
            let victim = live.remove(0);
            assert!(set.remove(&victim));
            set.prepare_for_eviction();
            let tx = f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(Address::from_slice(
                        &[1u8; 12].into_iter().chain(round.to_be_bytes()).collect::<Vec<_>>(),
                    ))
                    .set_nonce(0)
                    .set_max_fee(1000)
                    .set_priority_fee((round % 50 + 1) as u128)
                    .clone(),
            );
            let ptx = PendingTransaction {
                submission_id: next_sub,
                priority: ordering.priority(&tx.transaction, 100),
                transaction: tx,
            };
            next_sub += 1;
            set.insert(ptx.clone(), 900);
            live.push(ptx);
            set.assert_invariants();
        }
    }

    #[derive(Debug, Clone)]
    enum PendingOracleOp {
        AddNext { sender: u8, max_fee: u128, tip: u128, legacy: bool, local: bool, base_fee: u64 },
        RemoveHead(u8),
        RemoveTail(u8),
        UpdateBaseFee(u64),
        Truncate { max_txs: usize },
    }

    fn pending_oracle_op_strategy() -> impl Strategy<Value = PendingOracleOp> {
        prop_oneof![
            5 => (0u8..5, 80u128..250, 1u128..80, any::<bool>(), any::<bool>(), 50u64..150)
                .prop_map(|(sender, max_fee, tip, legacy, local, base_fee)| {
                    PendingOracleOp::AddNext {
                        sender,
                        max_fee,
                        tip: tip.min(max_fee),
                        legacy,
                        local,
                        base_fee,
                    }
                }),
            2 => (0u8..5).prop_map(PendingOracleOp::RemoveHead),
            1 => (0u8..5).prop_map(PendingOracleOp::RemoveTail),
            2 => (50u64..220).prop_map(PendingOracleOp::UpdateBaseFee),
            1 => (1usize..8).prop_map(|max_txs| PendingOracleOp::Truncate { max_txs }),
        ]
    }

    proptest! {
        #[test]
        fn proptest_pending_pool_matches_reference_oracle(
            ops in prop::collection::vec(pending_oracle_op_strategy(), 1..60)
        ) {
            let mut f = MockTransactionFactory::default();
            let ordering = MockOrdering::default();
            let local_cfg = Arc::new(LocalTransactionConfig::default());
            let mut pool = PendingPool::new(ordering.clone())
                .with_local_transactions_config(local_cfg);
            let mut ref_txs = BTreeMap::<TransactionId, RefTxEntry>::new();
            let mut ref_sub = 0u64;

            let addrs: Vec<_> = (1u8..=5).map(Address::with_last_byte).collect();
            let sender_ids: Vec<_> =
                addrs.iter().map(|&a| f.ids.sender_id_or_create(a)).collect();

            for op in ops {
                match op {
                    PendingOracleOp::AddNext { sender, max_fee, tip, legacy, local, base_fee } => {
                        let s = sender as usize;
                        let sid = sender_ids[s];
                        let nonce = ref_txs
                            .range(sid.range())
                            .next_back()
                            .map_or(0, |(id, _)| id.nonce + 1);
                        let id = TransactionId::new(sid, nonce);
                        let raw = if legacy {
                            MockTransaction::legacy()
                                .set_sender(addrs[s])
                                .set_nonce(nonce)
                                .set_gas_price(max_fee)
                                .clone()
                        } else {
                            MockTransaction::eip1559()
                                .set_sender(addrs[s])
                                .set_nonce(nonce)
                                .set_max_fee(max_fee)
                                .set_priority_fee(tip)
                                .clone()
                        };
                        let mut valid = f.validated(raw);
                        if local {
                            valid.origin = TransactionOrigin::Local;
                        }
                        let valid = Arc::new(valid);
                        pool.add_transaction(valid.clone(), base_fee);
                        let prio = ordering.priority(&valid.transaction, base_fee);
                        ref_txs.insert(id, (valid, ref_sub, prio));
                        ref_sub += 1;
                    }
                    PendingOracleOp::RemoveHead(sender) => {
                        let sid = sender_ids[sender as usize];
                        if let Some(id) = ref_txs.range(sid.range()).next().map(|(k, _)| *k) {
                            let got = pool.remove_transaction(&id).map(|tx| *tx.hash());
                            let expected = ref_txs.remove(&id).map(|(tx, _, _)| *tx.hash());
                            prop_assert_eq!(got, expected);
                        }
                    }
                    PendingOracleOp::RemoveTail(sender) => {
                        let sid = sender_ids[sender as usize];
                        if let Some(id) = ref_txs.range(sid.range()).next_back().map(|(k, _)| *k) {
                            let got = pool.remove_transaction(&id).map(|tx| *tx.hash());
                            let expected = ref_txs.remove(&id).map(|(tx, _, _)| *tx.hash());
                            prop_assert_eq!(got, expected);
                        }
                    }
                    PendingOracleOp::UpdateBaseFee(bf) => {
                        let removed = pool.update_base_fee(bf);
                        let got_ids: Vec<_> = removed.iter().map(|tx| *tx.id()).collect();

                        let mut to_remove = Vec::new();
                        let mut skip_sender: Option<SenderId> = None;
                        for (&id, (tx, _, _)) in &ref_txs {
                            if skip_sender == Some(id.sender) {
                                to_remove.push(id);
                                continue
                            }
                            if tx.max_fee_per_gas() < bf as u128 {
                                skip_sender = Some(id.sender);
                                to_remove.push(id);
                            }
                        }
                        for id in &to_remove {
                            ref_txs.remove(id);
                        }
                        for (tx, _, prio) in ref_txs.values_mut() {
                            *prio = ordering.priority(&tx.transaction, bf);
                        }
                        prop_assert_eq!(got_ids, to_remove);
                    }
                    PendingOracleOp::Truncate { max_txs } => {
                        let limit = SubPoolLimit { max_txs, max_size: usize::MAX };
                        let removed = pool.truncate_pool(limit);
                        for tx in &removed {
                            ref_txs.remove(tx.id());
                        }
                    }
                }

                pool.assert_invariants();
                prop_assert_eq!(pool.len(), ref_txs.len());

                // Compare exact `(TxHash, Priority)` order against the independent oracle.
                let expected_best = reference_best_order_with_sub(&ref_txs);
                let mut got_best = Vec::new();
                let mut iter = pool.best();
                while let Some((tx, prio)) = iter.next_tx_and_priority() {
                    got_best.push((*tx.hash(), prio));
                }
                prop_assert_eq!(got_best, expected_best);
            }
        }
    }
}
