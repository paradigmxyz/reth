use crate::{
    error::{Eip4844PoolTransactionError, InvalidPoolTransactionError},
    identifier::{SenderId, TransactionId},
    pool::pending::{BestSnapshot, DirtyOverlay, PendingTransaction},
    PoolTransaction, Priority, TransactionOrdering, ValidPoolTransaction,
};
use alloy_consensus::Transaction;
use alloy_primitives::map::AddressSet;
use core::fmt;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::{
    collections::{BinaryHeap, VecDeque},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
};
use tokio::sync::broadcast::{error::TryRecvError, Receiver};
use tracing::debug;

const MAX_NEW_TRANSACTIONS_PER_BATCH: usize = 16;

/// Sentinel `desc_start` indicating full `get_tx(&best.unlocks())` fallback.
pub(crate) const DESC_FALLBACK: u32 = u32::MAX;

/// Flag packed into `desc_end` indicating the descendant slice lives in
/// `DirtyOverlay::descendants`.
const DESC_OVERLAY_BIT: u32 = 1 << 31;
/// Flag packed into `FlatHeapItem::desc_end_flags` indicating `Priority::Value`.
const DESC_HAS_PRIORITY_BIT: u32 = 1 << 30;
/// Mask extracting the raw descendant end index.
const DESC_END_MASK: u32 = (1 << 30) - 1;

/// Shared broadcast state between `PendingPool` and its live `BestTransactions` iterators.
#[derive(Debug, Default)]
pub(crate) struct NotifierState {
    pub(crate) seq: AtomicU64,
    pub(crate) active_receivers: AtomicUsize,
}

/// Broadcast receiver wrapper that avoids acquiring tokio's broadcast channel mutex on every
/// `BestTransactions::next` call when no new pending transactions have been published since the
/// last check.
#[derive(Debug)]
pub(crate) struct LiveTxReceiver<T: TransactionOrdering> {
    rx: Receiver<PendingTransaction<T>>,
    /// Shared monotonic send counter from `PendingPool` and the last fully-drained sequence value.
    /// `None` when constructed directly from a standalone channel in tests.
    seq: Option<(Arc<NotifierState>, u64)>,
}

impl<T: TransactionOrdering> Drop for LiveTxReceiver<T> {
    fn drop(&mut self) {
        if let Some((state, _)) = &self.seq {
            state.active_receivers.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl<T: TransactionOrdering> LiveTxReceiver<T> {
    pub(crate) const fn new(
        rx: Receiver<PendingTransaction<T>>,
        seq: Option<(Arc<NotifierState>, u64)>,
    ) -> Self {
        Self { rx, seq }
    }

    /// Returns `Some(current_seq)` if the channel might have new messages to drain, or `None` if
    /// no send has occurred since the last complete drain.
    #[inline]
    fn poll_seq(&self) -> Option<u64> {
        let Some((state, seen)) = &self.seq else { return Some(0) };
        let current = state.seq.load(Ordering::Acquire);
        (current != *seen).then_some(current)
    }

    /// Records that all messages up to `drained_seq` have been drained (`TryRecvError::Empty`).
    #[inline]
    const fn mark_drained(&mut self, drained_seq: u64) {
        if let Some((_, seen)) = &mut self.seq {
            *seen = drained_seq;
        }
    }
}

/// Entry in `IndependentTransactions::extra` for unlocked lower-fee or live-update transactions.
#[derive(Debug)]
pub(crate) struct ExtraEntry<T: TransactionOrdering> {
    pub(crate) tx: PendingTransaction<T>,
}

impl<T: TransactionOrdering> ExtraEntry<T> {
    #[inline]
    pub(crate) const fn plain(tx: PendingTransaction<T>) -> Self {
        Self { tx }
    }
}

impl<T: TransactionOrdering> PartialEq for ExtraEntry<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.tx == other.tx
    }
}

impl<T: TransactionOrdering> Eq for ExtraEntry<T> {}

impl<T: TransactionOrdering> PartialOrd for ExtraEntry<T> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: TransactionOrdering> Ord for ExtraEntry<T> {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.tx.cmp(&other.tx)
    }
}

/// Compact priority-queue entry for descendants in `Flat` mode, storing only an index into
/// `BestSnapshot::descendants` so unlocking and skipping invalid descendants avoid `Arc::clone`.
#[derive(Debug)]
pub(crate) struct FlatHeapItem<T: TransactionOrdering> {
    priority_val: T::PriorityValue,
    submission_id: u64,
    pub(crate) desc_idx: u32,
    desc_end_flags: u32,
}

impl<T: TransactionOrdering> FlatHeapItem<T> {
    #[inline]
    pub(crate) fn new(
        priority: &Priority<T::PriorityValue>,
        submission_id: u64,
        desc_idx: u32,
        desc_end: u32,
        from_overlay: bool,
    ) -> Self {
        let (priority_val, has_bit) = match priority {
            Priority::Value(v) => (v.clone(), DESC_HAS_PRIORITY_BIT),
            Priority::None => (T::PriorityValue::default(), 0),
        };
        let ov_bit = if from_overlay { DESC_OVERLAY_BIT } else { 0 };
        debug_assert!(desc_end <= DESC_END_MASK);
        Self { priority_val, submission_id, desc_idx, desc_end_flags: desc_end | has_bit | ov_bit }
    }

    #[inline]
    const fn has_priority(&self) -> bool {
        (self.desc_end_flags & DESC_HAS_PRIORITY_BIT) != 0
    }

    #[inline]
    pub(crate) const fn is_overlay(&self) -> bool {
        (self.desc_end_flags & DESC_OVERLAY_BIT) != 0
    }

    #[inline]
    pub(crate) const fn desc_end(&self) -> u32 {
        self.desc_end_flags & DESC_END_MASK
    }

    #[inline]
    fn cmp_pending(&self, other: &PendingTransaction<T>) -> std::cmp::Ordering {
        let p_cmp = match (self.has_priority(), &other.priority) {
            (true, Priority::Value(ov)) => self.priority_val.cmp(ov),
            (true, Priority::None) => std::cmp::Ordering::Greater,
            (false, Priority::Value(_)) => std::cmp::Ordering::Less,
            (false, Priority::None) => std::cmp::Ordering::Equal,
        };
        p_cmp.then_with(|| other.submission_id.cmp(&self.submission_id))
    }
}

impl<T: TransactionOrdering> PartialEq for FlatHeapItem<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl<T: TransactionOrdering> Eq for FlatHeapItem<T> {}

impl<T: TransactionOrdering> PartialOrd for FlatHeapItem<T> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: TransactionOrdering> Ord for FlatHeapItem<T> {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let p_cmp = match (self.has_priority(), other.has_priority()) {
            (true, true) => self.priority_val.cmp(&other.priority_val),
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (false, false) => std::cmp::Ordering::Equal,
        };
        p_cmp.then_with(|| other.submission_id.cmp(&self.submission_id))
    }
}

/// Compact 4-ary max-heap specialized for [`FlatHeapItem`], halving tree depth compared to a
/// binary heap and supporting single-sift-down root replacement when unlocking consecutive
/// descendants.
struct FlatHeap<T: TransactionOrdering> {
    data: Vec<FlatHeapItem<T>>,
}

impl<T: TransactionOrdering> FlatHeap<T> {
    #[inline]
    const fn new() -> Self {
        Self { data: Vec::new() }
    }

    #[inline]
    const fn len(&self) -> usize {
        self.data.len()
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    #[inline]
    fn peek(&self) -> Option<&FlatHeapItem<T>> {
        self.data.first()
    }

    #[inline]
    fn iter(&self) -> std::slice::Iter<'_, FlatHeapItem<T>> {
        self.data.iter()
    }

    #[inline]
    fn push(&mut self, item: FlatHeapItem<T>) {
        let mut idx = self.data.len();
        self.data.push(item);
        while idx > 0 {
            let parent = (idx - 1) >> 2;
            if self.data[idx] > self.data[parent] {
                self.data.swap(idx, parent);
                idx = parent;
            } else {
                break
            }
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<FlatHeapItem<T>> {
        if self.data.len() <= 1 {
            return self.data.pop()
        }
        let top = self.data.swap_remove(0);
        self.sift_down(0);
        Some(top)
    }

    /// Replaces the root item in place and restores the heap property in a single sift-down,
    /// avoiding a separate `pop` + `push`.
    #[inline]
    fn replace_root(&mut self, item: FlatHeapItem<T>) {
        self.data[0] = item;
        self.sift_down(0);
    }

    #[inline]
    fn sift_down(&mut self, mut idx: usize) {
        let len = self.data.len();
        loop {
            let first = (idx << 2) + 1;
            if first >= len {
                break
            }
            let end = (first + 4).min(len);
            let mut best = first;
            let mut c = first + 1;
            while c < end {
                if self.data[c] > self.data[best] {
                    best = c;
                }
                c += 1;
            }
            if self.data[best] > self.data[idx] {
                self.data.swap(idx, best);
                idx = best;
            } else {
                break
            }
        }
    }
}

/// Backing snapshot source for `IndependentTransactions`.
pub(crate) enum IndependentSnapshot<T: TransactionOrdering> {
    Flat {
        snap: Arc<BestSnapshot<T>>,
        cur_slice: Arc<Vec<crate::pool::pending::FlatIndependentNode<T>>>,
        idx: usize,
        in_tail: bool,
        overlay: Option<Arc<DirtyOverlay<T>>>,
        overlay_cursors: SmallVec<[usize; 6]>,
    },
}

#[cold]
#[inline(never)]
fn snap_advance_to_tail<T: TransactionOrdering>(
    snap: &BestSnapshot<T>,
    cur_slice: &mut Arc<Vec<crate::pool::pending::FlatIndependentNode<T>>>,
    idx: &mut usize,
    in_tail: &mut bool,
) {
    *in_tail = true;
    let tail = snap.sorted_tail_arc();
    *idx = tail.len();
    *cur_slice = tail;
}

#[inline]
fn snap_skip_overridden<T: TransactionOrdering>(
    snap: &BestSnapshot<T>,
    cur_slice: &mut Arc<Vec<crate::pool::pending::FlatIndependentNode<T>>>,
    idx: &mut usize,
    in_tail: &mut bool,
    ov: &DirtyOverlay<T>,
) {
    loop {
        if *idx == 0 {
            if !*in_tail && snap.has_tail {
                snap_advance_to_tail(snap, cur_slice, idx, in_tail);
            } else {
                return
            }
        }
        while *idx > 0 && ov.contains_sender(cur_slice[*idx - 1].sender) {
            *idx -= 1;
        }
        if *idx > 0 || *in_tail || !snap.has_tail {
            return
        }
    }
}

/// Merged priority queue of independent transactions combining a flat `BestSnapshot` (plus
/// optional `DirtyOverlay`, consumed in descending order without heap sift-downs) and a
/// `BinaryHeap` for dynamically unlocked or live-inserted transactions.
pub(crate) struct IndependentTransactions<T: TransactionOrdering> {
    source: IndependentSnapshot<T>,
    flat_heap: FlatHeap<T>,
    extra: BinaryHeap<ExtraEntry<T>>,
}

impl<T: TransactionOrdering> fmt::Debug for IndependentTransactions<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot_len = match &self.source {
            IndependentSnapshot::Flat { snap, idx, in_tail, overlay_cursors, .. } => {
                let tail_rem = if !*in_tail && snap.has_tail { snap.tail_len } else { 0 };
                *idx + tail_rem + overlay_cursors.iter().sum::<usize>()
            }
        };
        f.debug_struct("IndependentTransactions")
            .field("snapshot_len", &snapshot_len)
            .field("flat_heap_len", &self.flat_heap.len())
            .field("extra_len", &self.extra.len())
            .finish()
    }
}

impl<T: TransactionOrdering> IndependentTransactions<T> {
    pub(crate) fn from_flat(
        snap: Arc<BestSnapshot<T>>,
        overlay: Option<Arc<DirtyOverlay<T>>>,
        extra: Vec<ExtraEntry<T>>,
    ) -> Self {
        let idx = snap.independent.len();
        let cur_slice = Arc::clone(&snap.independent);
        let mut overlay_cursors = SmallVec::new();
        if let Some(ov) = overlay.as_ref() {
            for run in &ov.runs {
                overlay_cursors.push(run.len());
            }
        }
        Self {
            source: IndependentSnapshot::Flat {
                snap,
                cur_slice,
                idx,
                in_tail: false,
                overlay,
                overlay_cursors,
            },
            flat_heap: FlatHeap::new(),
            extra: BinaryHeap::from(extra),
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, tx: PendingTransaction<T>) {
        self.extra.push(ExtraEntry::plain(tx));
    }

    /// Returns `true` if backed by a flat snapshot that contains non-consecutive pending
    /// transactions after a nonce gap.
    #[inline]
    pub(crate) fn has_extra_non_consecutive(&self) -> bool {
        match &self.source {
            IndependentSnapshot::Flat { snap, overlay, .. } => {
                !snap.extra_non_consecutive.is_empty() ||
                    overlay.as_ref().is_some_and(|ov| !ov.extra_non_consecutive.is_empty())
            }
        }
    }

    /// Fallback lookup in a flat snapshot for non-consecutive descendants (after a nonce gap in
    /// the pending pool). Independent transactions are already queued in `snap.independent` and
    /// consecutive descendants are unlocked directly via `desc_start..desc_end`, so neither should
    /// ever be re-queued here (which would duplicate already-queued or already-popped transactions
    /// when a lower-nonce transaction is unlocked from another subpool).
    #[inline]
    pub(crate) fn flat_find(&self, id: &TransactionId) -> Option<&PendingTransaction<T>> {
        let IndependentSnapshot::Flat { snap, overlay, .. } = &self.source;
        if let Some(ov) = overlay &&
            ov.contains_sender(id.sender)
        {
            if ov.extra_non_consecutive.is_empty() {
                return None
            }
            return ov.extra_non_consecutive.iter().find(|tx| tx.transaction.id() == id)
        }
        if snap.extra_non_consecutive.is_empty() {
            return None
        }
        snap.extra_non_consecutive.iter().find(|tx| tx.transaction.id() == id)
    }

    /// Moves any compact `flat_heap` entries into `extra` when transitioning to live mode.
    fn drain_flat_heap_to_extra(&mut self) {
        if self.flat_heap.is_empty() {
            return
        }
        let IndependentSnapshot::Flat { snap, overlay, .. } = &self.source;
        while let Some(item) = self.flat_heap.pop() {
            let tx = if item.is_overlay() {
                overlay.as_ref().expect("overlay present").descendants[item.desc_idx as usize]
                    .tx
                    .clone()
            } else {
                snap.descendants[item.desc_idx as usize].tx.clone()
            };
            self.extra.push(ExtraEntry::plain(tx));
        }
    }

    /// Pops the next independent transaction, skipping `PendingTransaction`
    /// clones when the top of a `Flat` snapshot belongs to an already-invalidated sender.
    #[inline]
    pub(crate) fn pop_valid_with_desc(
        &mut self,
        dedup: bool,
        invalid: &FxHashSet<SenderId>,
        skipped_desc: Option<&mut Vec<(u32, u32)>>,
        popped_count: &mut usize,
    ) -> Option<(PendingTransaction<T>, u32, u32)> {
        if !dedup {
            let IndependentSnapshot::Flat {
                snap,
                cur_slice,
                idx,
                in_tail,
                overlay,
                overlay_cursors,
            } = &mut self.source;
            let mut skipped_desc = skipped_desc;
            loop {
                if let Some(ov) = overlay.as_deref() {
                    snap_skip_overridden(snap, cur_slice, idx, in_tail, ov);
                } else if *idx == 0 && !*in_tail && snap.has_tail {
                    snap_advance_to_tail(snap, cur_slice, idx, in_tail);
                }
                let mut winner: u8 = 255;
                let mut best_run: usize = 0;
                if *idx > 0 {
                    winner = 0;
                }
                if let Some(ov) = overlay.as_deref() {
                    for (r, &c) in overlay_cursors.iter().enumerate() {
                        if c == 0 {
                            continue
                        }
                        let cand = &ov.runs[r][c - 1].tx;
                        let beats = match winner {
                            0 => cand > &cur_slice[*idx - 1].tx,
                            3 => cand > &ov.runs[best_run][overlay_cursors[best_run] - 1].tx,
                            _ => true,
                        };
                        if beats {
                            winner = 3;
                            best_run = r;
                        }
                    }
                }
                if let Some(fh) = self.flat_heap.peek() {
                    let beats = match winner {
                        0 => fh.cmp_pending(&cur_slice[*idx - 1].tx) == std::cmp::Ordering::Greater,
                        3 => {
                            let ov = overlay.as_deref().unwrap();
                            fh.cmp_pending(&ov.runs[best_run][overlay_cursors[best_run] - 1].tx) ==
                                std::cmp::Ordering::Greater
                        }
                        _ => true,
                    };
                    if beats {
                        winner = 1;
                    }
                }
                if let Some(ex) = self.extra.peek() {
                    let beats = match winner {
                        0 => ex.tx > cur_slice[*idx - 1].tx,
                        1 => {
                            self.flat_heap.peek().unwrap().cmp_pending(&ex.tx) ==
                                std::cmp::Ordering::Less
                        }
                        3 => {
                            let ov = overlay.as_deref().unwrap();
                            ex.tx > ov.runs[best_run][overlay_cursors[best_run] - 1].tx
                        }
                        _ => true,
                    };
                    if beats {
                        winner = 2;
                    }
                }

                match winner {
                    0 => {
                        *idx -= 1;
                        let node = &cur_slice[*idx];
                        if !invalid.is_empty() && invalid.contains(&node.sender) {
                            *popped_count += 1;
                            if node.desc_start < node.desc_end &&
                                let Some(ref mut out) = skipped_desc
                            {
                                out.push((node.desc_start, node.desc_end));
                            }
                            continue
                        }
                        return Some((node.tx.clone(), node.desc_start, node.desc_end))
                    }
                    3 => {
                        let ov = overlay.as_deref().unwrap();
                        overlay_cursors[best_run] -= 1;
                        let node = &ov.runs[best_run][overlay_cursors[best_run]];
                        let desc_end_raw = node.desc_end | DESC_OVERLAY_BIT;
                        if !invalid.is_empty() && invalid.contains(&node.sender) {
                            *popped_count += 1;
                            if node.desc_start < node.desc_end &&
                                let Some(ref mut out) = skipped_desc
                            {
                                out.push((node.desc_start, desc_end_raw));
                            }
                            continue
                        }
                        return Some((node.tx.clone(), node.desc_start, desc_end_raw))
                    }
                    1 => {
                        let item = self.flat_heap.pop().unwrap();
                        let from_ov = item.is_overlay();
                        let desc_end = item.desc_end();
                        let desc_end_raw =
                            if from_ov { desc_end | DESC_OVERLAY_BIT } else { desc_end };
                        let node = if from_ov {
                            &overlay.as_deref().unwrap().descendants[item.desc_idx as usize]
                        } else {
                            &snap.descendants[item.desc_idx as usize]
                        };
                        let next_start = item.desc_idx + 1;
                        if !invalid.is_empty() && invalid.contains(&node.sender) {
                            *popped_count += 1;
                            if next_start < desc_end &&
                                let Some(ref mut out) = skipped_desc
                            {
                                out.push((next_start, desc_end_raw));
                            }
                            continue
                        }
                        return Some((node.tx.clone(), next_start, desc_end_raw))
                    }
                    2 => {
                        let e = self.extra.pop().unwrap();
                        return Some((e.tx, DESC_FALLBACK, DESC_FALLBACK))
                    }
                    _ => return None,
                }
            }
        }
        self.pop_with_desc(dedup)
    }

    #[inline]
    pub(crate) fn pop_with_desc(
        &mut self,
        dedup: bool,
    ) -> Option<(PendingTransaction<T>, u32, u32)> {
        let (best, desc_start, desc_end) = match &mut self.source {
            IndependentSnapshot::Flat {
                snap,
                cur_slice,
                idx,
                in_tail,
                overlay,
                overlay_cursors,
            } => {
                if let Some(ov) = overlay.as_deref() {
                    snap_skip_overridden(snap, cur_slice, idx, in_tail, ov);
                } else if *idx == 0 && !*in_tail && snap.has_tail {
                    snap_advance_to_tail(snap, cur_slice, idx, in_tail);
                }
                let mut winner: u8 = 255;
                let mut best_run: usize = 0;
                if *idx > 0 {
                    winner = 0;
                }
                if let Some(ov) = overlay.as_deref() {
                    for (r, &c) in overlay_cursors.iter().enumerate() {
                        if c == 0 {
                            continue
                        }
                        let cand = &ov.runs[r][c - 1].tx;
                        let beats = match winner {
                            0 => cand > &cur_slice[*idx - 1].tx,
                            3 => cand > &ov.runs[best_run][overlay_cursors[best_run] - 1].tx,
                            _ => true,
                        };
                        if beats {
                            winner = 3;
                            best_run = r;
                        }
                    }
                }
                if let Some(fh) = self.flat_heap.peek() {
                    let beats = match winner {
                        0 => fh.cmp_pending(&cur_slice[*idx - 1].tx) == std::cmp::Ordering::Greater,
                        3 => {
                            let ov = overlay.as_deref().unwrap();
                            fh.cmp_pending(&ov.runs[best_run][overlay_cursors[best_run] - 1].tx) ==
                                std::cmp::Ordering::Greater
                        }
                        _ => true,
                    };
                    if beats {
                        winner = 1;
                    }
                }
                if let Some(ex) = self.extra.peek() {
                    let beats = match winner {
                        0 => ex.tx > cur_slice[*idx - 1].tx,
                        1 => {
                            self.flat_heap.peek().unwrap().cmp_pending(&ex.tx) ==
                                std::cmp::Ordering::Less
                        }
                        3 => {
                            let ov = overlay.as_deref().unwrap();
                            ex.tx > ov.runs[best_run][overlay_cursors[best_run] - 1].tx
                        }
                        _ => true,
                    };
                    if beats {
                        winner = 2;
                    }
                }
                match winner {
                    0 => {
                        *idx -= 1;
                        let node = &cur_slice[*idx];
                        (node.tx.clone(), node.desc_start, node.desc_end)
                    }
                    3 => {
                        let ov = overlay.as_deref().unwrap();
                        overlay_cursors[best_run] -= 1;
                        let node = &ov.runs[best_run][overlay_cursors[best_run]];
                        (node.tx.clone(), node.desc_start, node.desc_end | DESC_OVERLAY_BIT)
                    }
                    1 => {
                        let item = self.flat_heap.pop().unwrap();
                        let from_ov = item.is_overlay();
                        let desc_end = item.desc_end();
                        let desc_end_raw =
                            if from_ov { desc_end | DESC_OVERLAY_BIT } else { desc_end };
                        let node = if from_ov {
                            &overlay.as_deref().unwrap().descendants[item.desc_idx as usize]
                        } else {
                            &snap.descendants[item.desc_idx as usize]
                        };
                        (node.tx.clone(), item.desc_idx + 1, desc_end_raw)
                    }
                    2 => {
                        let e = self.extra.pop().unwrap();
                        (e.tx, DESC_FALLBACK, DESC_FALLBACK)
                    }
                    _ => return None,
                }
            }
        };
        if dedup {
            while let Some(peek) = self.extra.peek() &&
                peek.tx == best
            {
                self.extra.pop();
            }
            while let Some(fh) = self.flat_heap.peek() &&
                fh.cmp_pending(&best) == std::cmp::Ordering::Equal
            {
                self.flat_heap.pop();
            }
            match &mut self.source {
                IndependentSnapshot::Flat {
                    snap,
                    cur_slice,
                    idx,
                    in_tail,
                    overlay,
                    overlay_cursors,
                } => {
                    if let Some(ov) = overlay.as_deref() {
                        snap_skip_overridden(snap, cur_slice, idx, in_tail, ov);
                        for (r, c) in overlay_cursors.iter_mut().enumerate() {
                            if *c > 0 && ov.runs[r][*c - 1].tx == best {
                                *c -= 1;
                            }
                        }
                    } else if *idx == 0 && !*in_tail && snap.has_tail {
                        snap_advance_to_tail(snap, cur_slice, idx, in_tail);
                    }
                    if *idx > 0 && cur_slice[*idx - 1].tx == best {
                        *idx -= 1;
                    }
                }
            }
        }
        Some((best, desc_start, desc_end))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        let snap_len = match &self.source {
            IndependentSnapshot::Flat {
                snap,
                cur_slice,
                idx,
                in_tail,
                overlay,
                overlay_cursors,
            } => {
                let active = &cur_slice[..*idx];
                let extra_tail = if !*in_tail && snap.has_tail { snap.sorted_tail() } else { &[] };
                match overlay {
                    Some(ov) => {
                        active.iter().filter(|n| !ov.contains_sender(n.sender)).count() +
                            extra_tail.iter().filter(|n| !ov.contains_sender(n.sender)).count() +
                            overlay_cursors.iter().sum::<usize>()
                    }
                    None => active.len() + extra_tail.len(),
                }
            }
        };
        snap_len + self.flat_heap.len() + self.extra.len()
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, target: &PendingTransaction<T>) -> bool {
        self.extra.iter().any(|e| &e.tx == target) ||
            match &self.source {
                IndependentSnapshot::Flat {
                    snap,
                    cur_slice,
                    idx,
                    in_tail,
                    overlay,
                    overlay_cursors,
                } => {
                    let active = &cur_slice[..*idx];
                    let extra_tail =
                        if !*in_tail && snap.has_tail { snap.sorted_tail() } else { &[] };
                    let in_snap = active.iter().chain(extra_tail.iter()).any(|n| {
                        overlay.as_deref().is_none_or(|ov| !ov.contains_sender(n.sender)) &&
                            &n.tx == target
                    });
                    let in_ov = overlay.as_deref().is_some_and(|ov| {
                        ov.runs
                            .iter()
                            .zip(overlay_cursors.iter())
                            .any(|(run, &c)| run[..c].iter().any(|n| &n.tx == target))
                    });
                    let in_fh = self.flat_heap.iter().any(|item| {
                        let tx = if item.is_overlay() {
                            &overlay.as_deref().unwrap().descendants[item.desc_idx as usize].tx
                        } else {
                            &snap.descendants[item.desc_idx as usize].tx
                        };
                        tx == target
                    });
                    in_snap || in_ov || in_fh
                }
            }
    }

    #[cfg(test)]
    pub(crate) fn first_tx(&self) -> Option<PendingTransaction<T>> {
        if let Some(e) = self.extra.iter().next() {
            return Some(e.tx.clone())
        }
        match &self.source {
            IndependentSnapshot::Flat {
                snap,
                cur_slice,
                idx,
                in_tail,
                overlay,
                overlay_cursors,
            } => {
                if let Some(item) = self.flat_heap.peek() {
                    return Some(if item.is_overlay() {
                        overlay.as_deref().unwrap().descendants[item.desc_idx as usize].tx.clone()
                    } else {
                        snap.descendants[item.desc_idx as usize].tx.clone()
                    })
                }
                let active = &cur_slice[..*idx];
                let extra_tail = if !*in_tail && snap.has_tail { snap.sorted_tail() } else { &[] };
                if let Some(ov) = overlay.as_deref() {
                    for (run, &c) in ov.runs.iter().zip(overlay_cursors.iter()) {
                        if c > 0 {
                            return Some(run[c - 1].tx.clone())
                        }
                    }
                    return active
                        .iter()
                        .rev()
                        .chain(extra_tail.iter().rev())
                        .find(|n| !ov.contains_sender(n.sender))
                        .map(|n| n.tx.clone())
                }
                active.last().or_else(|| extra_tail.last()).map(|n| n.tx.clone())
            }
        }
    }
}

/// An iterator that returns transactions that can be executed on the current state (*best*
/// transactions).
///
/// This is a wrapper around [`BestTransactions`] that also enforces a specific basefee.
///
/// This iterator guarantees that all transactions it returns satisfy both the base fee and blob
/// fee!
pub(crate) struct BestTransactionsWithFees<T: TransactionOrdering> {
    pub(crate) best: BestTransactions<T>,
    pub(crate) base_fee: u64,
    pub(crate) base_fee_per_blob_gas: u64,
}

impl<T: TransactionOrdering> crate::traits::BestTransactions for BestTransactionsWithFees<T> {
    fn mark_invalid(&mut self, tx: &Self::Item, kind: InvalidPoolTransactionError) {
        BestTransactions::mark_invalid(&mut self.best, tx, kind)
    }

    fn no_updates(&mut self) {
        self.best.no_updates()
    }

    fn allow_updates_out_of_order(&mut self) {
        self.best.allow_updates_out_of_order()
    }

    fn skip_blobs(&mut self) {
        self.set_skip_blobs(true)
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        self.best.set_skip_blobs(skip_blobs)
    }
}

impl<T: TransactionOrdering> Iterator for BestTransactionsWithFees<T> {
    type Item = Arc<ValidPoolTransaction<T::Transaction>>;

    fn next(&mut self) -> Option<Self::Item> {
        // find the next transaction that satisfies the base fee
        loop {
            let best = Iterator::next(&mut self.best)?;
            // If both the base fee and blob fee (if applicable for EIP-4844) are satisfied, return
            // the transaction
            if best.transaction.max_fee_per_gas() >= self.base_fee as u128 &&
                best.transaction
                    .max_fee_per_blob_gas()
                    .is_none_or(|fee| fee >= self.base_fee_per_blob_gas as u128)
            {
                return Some(best);
            }
            crate::traits::BestTransactions::mark_invalid(
                self,
                &best,
                InvalidPoolTransactionError::Underpriced,
            );
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.best.size_hint();
        (0, upper)
    }
}

/// Backing lookup storage for [`BestTransactions`].
///
/// Avoids cloning or building an `imbl::OrdMap` on the fast read-only `Flat` path; only
/// materializes a mutable `FxHashMap` if a live transaction update actually arrives.
#[derive(Debug)]
pub(crate) enum BestAll<T: TransactionOrdering> {
    /// Read-only flat snapshot mode: all transactions live in `IndependentSnapshot::Flat`.
    FlatOnly { total_len: usize },
    /// Materialized mutable map used once a live update has been received.
    Live(FxHashMap<TransactionId, PendingTransaction<T>>),
}

impl<T: TransactionOrdering> BestAll<T> {
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::FlatOnly { total_len } => *total_len,
            Self::Live(map) => map.len(),
        }
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, id: &TransactionId) -> bool {
        match self {
            Self::Live(map) => map.contains_key(id),
            Self::FlatOnly { .. } => false,
        }
    }
}

/// An iterator that returns transactions that can be executed on the current state (*best*
/// transactions).
///
/// The [`PendingPool`](crate::pool::pending::PendingPool) contains transactions that *could* all
/// be executed on the current state, but only yields transactions that are ready to be executed
/// now. While it contains all gapless transactions of a sender, it _always_ only returns the
/// transaction with the current on chain nonce.
#[derive(Debug)]
pub struct BestTransactions<T: TransactionOrdering> {
    /// Contains a copy of _all_ transactions of the pending pool at the point in time this
    /// iterator was created.
    pub(crate) all: BestAll<T>,
    /// Extra transactions unlocked by lower fee attributes, kept outside `all` to avoid
    /// copy-on-write cloning of the shared `OrdMap`.
    pub(crate) unlocked: FxHashMap<TransactionId, PendingTransaction<T>>,
    /// Transactions that can be executed right away: these have the expected nonce.
    ///
    /// Once an `independent` transaction with the nonce `N` is returned, it unlocks `N+1`, which
    /// then can be moved from the `all` set to the `independent` set.
    pub(crate) independent: IndependentTransactions<T>,
    /// There might be the case where a yielded transactions is invalid, this will track it.
    pub(crate) invalid: FxHashSet<SenderId>,
    /// 512-bit Bloom filter accelerating negative lookups against `invalid`.
    pub(crate) invalid_bloom: [u64; 8],
    /// Transaction IDs popped from `independent` whose removal from `all` is deferred until
    /// needed (e.g. when a live update arrives), avoiding per-pop copy-on-write `OrdMap` clones.
    pub(crate) popped: Vec<TransactionId>,
    /// Descendant ranges in `BestSnapshot::descendants` belonging to invalid senders that were
    /// skipped in `Flat` mode, preserved solely so `enter_live_mode` can reconstruct `live_all`.
    pub(crate) skipped_desc_ranges: Vec<(u32, u32)>,
    /// Number of popped transactions not yet removed from `all` / `unlocked` (for `size_hint`).
    pub(crate) popped_count: usize,
    /// Cached `independent.has_extra_non_consecutive()` so `next_tx` avoids checking snapshot
    /// slices on every pop.
    pub(crate) has_extra_non_consecutive: bool,
    /// Whether at least one live transaction update has been received on
    /// `new_transaction_receiver`. Once true, popped transactions are removed immediately from
    /// `all` / `unlocked` so live replacements cannot re-unlock already-yielded descendants.
    pub(crate) received_live_update: bool,
    /// Whether this iterator was seeded with extra unlocked transactions from lower fee
    /// attributes, requiring queue deduplication and eager removal from `unlocked`.
    pub(crate) dedup_unlocked: bool,
    /// Used to receive any new pending transactions that have been added to the pool after this
    /// iterator was static filtered
    ///
    /// These new pending transactions are inserted into this iterator's pool before yielding the
    /// next value
    pub(crate) new_transaction_receiver: Option<LiveTxReceiver<T>>,
    /// The priority value of most recently yielded transaction.
    ///
    /// This is required if new pending transactions are fed in while it yields new values.
    pub(crate) last_priority: Option<Priority<T::PriorityValue>>,
    /// Flag to control whether to skip blob transactions (EIP4844).
    pub(crate) skip_blobs: bool,
    /// Whether live updates can be yielded after a lower-priority transaction.
    pub(crate) allow_updates_out_of_order: bool,
}

impl<T: TransactionOrdering> BestTransactions<T> {
    /// Mark the transaction and its descendants as invalid.
    pub(crate) fn mark_invalid(
        &mut self,
        tx: &Arc<ValidPoolTransaction<T::Transaction>>,
        _kind: InvalidPoolTransactionError,
    ) {
        let sender = tx.sender_id();
        let bit = (sender.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize;
        self.invalid_bloom[bit >> 6] |= 1u64 << (bit & 63);
        self.invalid.insert(sender);
    }

    #[inline]
    fn is_sender_invalid(&self, sender: SenderId) -> bool {
        if self.invalid.is_empty() {
            return false
        }
        let bit = (sender.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize;
        (self.invalid_bloom[bit >> 6] & (1u64 << (bit & 63)) != 0) && self.invalid.contains(&sender)
    }

    /// Looks up a transaction in `unlocked` (if non-empty) or `all`.
    #[inline]
    fn get_tx(&self, id: &TransactionId) -> Option<&PendingTransaction<T>> {
        if !self.unlocked.is_empty() &&
            let Some(tx) = self.unlocked.get(id)
        {
            return Some(tx)
        }
        self.get_all_tx(id)
    }

    /// Looks up a transaction in `all` only.
    #[inline]
    fn get_all_tx(&self, id: &TransactionId) -> Option<&PendingTransaction<T>> {
        match &self.all {
            BestAll::Live(map) => map.get(id),
            BestAll::FlatOnly { .. } => self.independent.flat_find(id),
        }
    }

    /// Transitions `self.all` to `BestAll::Live` on the first live update and removes all
    /// already-popped transactions so `ancestor()` and `get_tx()` accurately reflect live state.
    fn enter_live_mode(&mut self) {
        if self.received_live_update {
            return
        }
        self.received_live_update = true;
        let map = match &mut self.all {
            BestAll::Live(_) => return,
            BestAll::FlatOnly { total_len } => {
                let mut map = FxHashMap::with_capacity_and_hasher(*total_len, Default::default());
                let IndependentSnapshot::Flat {
                    snap,
                    cur_slice,
                    idx,
                    in_tail,
                    overlay,
                    overlay_cursors,
                } = &self.independent.source;
                {
                    let active = &cur_slice[..*idx];
                    let extra_tail =
                        if !*in_tail && snap.has_tail { snap.sorted_tail() } else { &[] };
                    for node in active.iter().chain(extra_tail.iter()) {
                        if overlay.as_deref().is_some_and(|ov| ov.contains_sender(node.sender)) {
                            continue
                        }
                        map.insert(*node.tx.transaction.id(), node.tx.clone());
                        for desc in
                            &snap.descendants[node.desc_start as usize..node.desc_end as usize]
                        {
                            map.insert(*desc.tx.transaction.id(), desc.tx.clone());
                        }
                    }
                    for tx in &snap.extra_non_consecutive {
                        if overlay
                            .as_deref()
                            .is_some_and(|ov| ov.contains_sender(tx.transaction.sender_id()))
                        {
                            continue
                        }
                        map.insert(*tx.transaction.id(), tx.clone());
                    }
                    if let Some(ov) = overlay.as_deref() {
                        for (run, &c) in ov.runs.iter().zip(overlay_cursors.iter()) {
                            for node in &run[..c] {
                                map.insert(*node.tx.transaction.id(), node.tx.clone());
                                for desc in &ov.descendants
                                    [node.desc_start as usize..node.desc_end as usize]
                                {
                                    map.insert(*desc.tx.transaction.id(), desc.tx.clone());
                                }
                            }
                        }
                        for tx in &ov.extra_non_consecutive {
                            map.insert(*tx.transaction.id(), tx.clone());
                        }
                    }
                    for item in self.independent.flat_heap.iter() {
                        let slice = if item.is_overlay() {
                            &overlay.as_deref().unwrap().descendants
                        } else {
                            &snap.descendants
                        };
                        for desc in &slice[item.desc_idx as usize..item.desc_end() as usize] {
                            map.insert(*desc.tx.transaction.id(), desc.tx.clone());
                        }
                    }
                    for (s, e_raw) in self.skipped_desc_ranges.drain(..) {
                        let from_ov = (e_raw & DESC_OVERLAY_BIT) != 0;
                        let e = e_raw & DESC_END_MASK;
                        let slice = if from_ov {
                            &overlay.as_deref().unwrap().descendants
                        } else {
                            &snap.descendants
                        };
                        for desc in &slice[s as usize..e as usize] {
                            map.insert(*desc.tx.transaction.id(), desc.tx.clone());
                        }
                    }
                    for entry in &self.independent.extra {
                        map.insert(*entry.tx.transaction.id(), entry.tx.clone());
                    }
                }
                for (id, tx) in self.unlocked.drain() {
                    map.insert(id, tx);
                }
                for id in self.popped.drain(..) {
                    map.remove(&id);
                }
                self.independent.drain_flat_heap_to_extra();
                map
            }
        };
        self.popped.clear();
        self.popped_count = 0;
        self.all = BestAll::Live(map);
    }

    /// Returns the ancestor the given transaction, the transaction with `nonce - 1`.
    ///
    /// Note: for a transaction with nonce higher than the current on chain nonce this will always
    /// return an ancestor since all transactions in this pool are gapless.
    pub(crate) fn ancestor(&self, id: &TransactionId) -> Option<&PendingTransaction<T>> {
        self.get_tx(&id.unchecked_ancestor()?)
    }

    /// Non-blocking read on the new pending transactions subscription channel
    fn try_recv(&mut self, polled_seq: u64) -> Option<IncomingTransaction<T>> {
        loop {
            let receiver = self.new_transaction_receiver.as_mut()?;
            match receiver.rx.try_recv() {
                Ok(tx) => {
                    if !self.allow_updates_out_of_order &&
                        let Some(last_priority) = &self.last_priority &&
                        &tx.priority > last_priority
                    {
                        // we skip transactions if we already yielded a transaction with lower
                        // priority
                        return Some(IncomingTransaction::Stash(tx))
                    }
                    return Some(IncomingTransaction::Process(tx))
                }
                // note TryRecvError::Lagged can be returned here, which is an error that attempts
                // to correct itself on consecutive try_recv() attempts

                // the cost of ignoring this error is allowing old transactions to get
                // overwritten after the chan buffer size is met
                Err(TryRecvError::Lagged(_)) => {
                    // Handle the case where the receiver lagged too far behind.
                    // `num_skipped` indicates the number of messages that were skipped.
                }

                // this case is still better than the existing iterator behavior where no new
                // pending txs are surfaced to consumers
                Err(_) => {
                    receiver.mark_drained(polled_seq);
                    return None
                }
            }
        }
    }

    /// Removes the currently best independent transaction from the independent set and the total
    /// set.
    fn pop_best(&mut self) -> Option<(PendingTransaction<T>, u32, u32)> {
        let dedup = self.received_live_update || self.dedup_unlocked;
        self.independent.pop_with_desc(dedup).inspect(|(best, _, _)| {
            if self.received_live_update {
                let id = best.transaction.id();
                if !self.unlocked.is_empty() {
                    self.unlocked.remove(id);
                }
                if let BestAll::Live(map) = &mut self.all {
                    map.remove(id);
                }
            } else {
                self.popped_count += 1;
                if self.dedup_unlocked && !self.unlocked.is_empty() {
                    self.unlocked.remove(best.transaction.id());
                }
                if self.new_transaction_receiver.is_some() &&
                    self.independent.has_extra_non_consecutive()
                {
                    self.popped.push(*best.transaction.id());
                }
            }
        })
    }

    /// Checks for new transactions that have come into the `PendingPool` after this iterator was
    /// created and inserts them
    fn add_new_transactions(&mut self) {
        let Some(polled_seq) = self.new_transaction_receiver.as_ref().and_then(|r| r.poll_seq())
        else {
            return
        };

        for _ in 0..MAX_NEW_TRANSACTIONS_PER_BATCH {
            if let Some(pending_tx) = self.try_recv(polled_seq) {
                self.enter_live_mode();
                //  same logic as PendingPool::add_transaction/PendingPool::best_with_unlocked

                match pending_tx {
                    IncomingTransaction::Process(tx) => {
                        let tx_id = *tx.transaction.id();
                        if self.ancestor(&tx_id).is_none() {
                            self.independent.push(tx.clone());
                        }
                        if !self.unlocked.is_empty() {
                            self.unlocked.remove(&tx_id);
                        }
                        if let BestAll::Live(map) = &mut self.all {
                            map.insert(tx_id, tx);
                        }
                    }
                    IncomingTransaction::Stash(tx) => {
                        let tx_id = *tx.transaction.id();
                        if !self.unlocked.is_empty() {
                            self.unlocked.remove(&tx_id);
                        }
                        if let BestAll::Live(map) = &mut self.all {
                            map.insert(tx_id, tx);
                        }
                    }
                }
            } else {
                break;
            }
        }
    }

    /// Returns the next best transaction and its priority value.
    #[expect(clippy::type_complexity)]
    pub fn next_tx_and_priority(
        &mut self,
    ) -> Option<(Arc<ValidPoolTransaction<T::Transaction>>, Priority<T::PriorityValue>)> {
        loop {
            self.add_new_transactions();
            // Remove the next independent tx with the highest priority
            let (best, desc_start, desc_end_raw) = self.pop_best()?;
            let sender_id = best.transaction.sender_id();

            // skip transactions for which sender was marked as invalid
            if !self.invalid.is_empty() && self.invalid.contains(&sender_id) {
                debug!(
                    target: "txpool",
                    "[{:?}] skipping invalid transaction",
                    best.transaction.hash()
                );
                let desc_end = desc_end_raw & DESC_END_MASK;
                if !self.received_live_update &&
                    desc_start != DESC_FALLBACK &&
                    desc_start < desc_end &&
                    self.new_transaction_receiver.is_some()
                {
                    self.skipped_desc_ranges.push((desc_start, desc_end_raw));
                }
                continue
            }

            // Insert transactions that just got unlocked.
            if !self.received_live_update && desc_start != DESC_FALLBACK {
                let from_ov = (desc_end_raw & DESC_OVERLAY_BIT) != 0;
                let desc_end = desc_end_raw & DESC_END_MASK;
                if desc_start < desc_end {
                    let IndependentSnapshot::Flat { snap, overlay, .. } = &self.independent.source;
                    let next = if from_ov {
                        &overlay.as_deref().unwrap().descendants[desc_start as usize]
                    } else {
                        &snap.descendants[desc_start as usize]
                    };
                    self.independent.flat_heap.push(FlatHeapItem::new(
                        &next.tx.priority,
                        next.tx.submission_id,
                        desc_start,
                        desc_end,
                        from_ov,
                    ));
                } else if !self.unlocked.is_empty() {
                    let unlock_id = best.unlocks();
                    if self.dedup_unlocked {
                        if let Some(unlocked) = self.unlocked.get(&unlock_id) {
                            self.independent.push(unlocked.clone());
                        }
                    } else if let Some(unlocked) = self.unlocked.remove(&unlock_id) {
                        self.independent.push(unlocked);
                    }
                }
            } else if !self.received_live_update && !self.dedup_unlocked {
                let unlock_id = best.unlocks();
                if !self.unlocked.is_empty() &&
                    let Some(unlocked) = self.unlocked.remove(&unlock_id)
                {
                    self.independent.push(unlocked);
                } else if let Some(unlocked) = self.get_all_tx(&unlock_id) {
                    self.independent.push(unlocked.clone());
                }
            } else if let Some(unlocked) = self.get_tx(&best.unlocks()) {
                self.independent.push(unlocked.clone());
            }

            if self.skip_blobs && best.transaction.is_eip4844() {
                // blobs should be skipped, marking them as invalid will ensure that no dependent
                // transactions are returned
                self.mark_invalid(
                    &best.transaction,
                    InvalidPoolTransactionError::Eip4844(
                        Eip4844PoolTransactionError::NoEip4844Blobs,
                    ),
                )
            } else {
                if self.new_transaction_receiver.is_some() {
                    self.last_priority = Some(best.priority.clone())
                }
                return Some((best.transaction, best.priority))
            }
        }
    }

    /// Fast path for `Iterator::next` that moves `best.priority` into `self.last_priority`
    /// without an extra clone-and-drop.
    #[inline]
    fn next_tx(&mut self) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        loop {
            self.add_new_transactions();
            // Ultra-fast zero-Arc::clone path for Flat mode with no unlocked extra queue.
            if !self.received_live_update &&
                !self.dedup_unlocked &&
                self.independent.extra.is_empty() &&
                self.unlocked.is_empty()
            {
                let IndependentSnapshot::Flat {
                    snap,
                    cur_slice,
                    idx,
                    in_tail,
                    overlay,
                    overlay_cursors,
                } = &mut self.independent.source;
                if let Some(ov) = overlay.as_deref() {
                    snap_skip_overridden(snap, cur_slice, idx, in_tail, ov);
                    let mut winner: u8 = 255;
                    let mut best_run: usize = 0;
                    if *idx > 0 {
                        winner = 0;
                    }
                    for (r, &c) in overlay_cursors.iter().enumerate() {
                        if c == 0 {
                            continue
                        }
                        let cand = &ov.runs[r][c - 1].tx;
                        let beats = match winner {
                            0 => cand > &cur_slice[*idx - 1].tx,
                            1 => cand > &ov.runs[best_run][overlay_cursors[best_run] - 1].tx,
                            _ => true,
                        };
                        if beats {
                            winner = 1;
                            best_run = r;
                        }
                    }
                    if let Some(fh) = self.independent.flat_heap.peek() {
                        let beats = match winner {
                            0 => {
                                fh.cmp_pending(&cur_slice[*idx - 1].tx) ==
                                    std::cmp::Ordering::Greater
                            }
                            1 => {
                                fh.cmp_pending(&ov.runs[best_run][overlay_cursors[best_run] - 1].tx) ==
                                    std::cmp::Ordering::Greater
                            }
                            _ => true,
                        };
                        if beats {
                            winner = 2;
                        }
                    }
                    let (node_tx, node_sender, desc_start, desc_end, from_ov, from_heap) =
                        match winner {
                            0 => {
                                *idx -= 1;
                                let node = &cur_slice[*idx];
                                (
                                    &node.tx,
                                    node.sender,
                                    node.desc_start,
                                    node.desc_end,
                                    false,
                                    false,
                                )
                            }
                            1 => {
                                overlay_cursors[best_run] -= 1;
                                let node = &ov.runs[best_run][overlay_cursors[best_run]];
                                (&node.tx, node.sender, node.desc_start, node.desc_end, true, false)
                            }
                            2 => {
                                let item = self.independent.flat_heap.peek().unwrap();
                                let from_ov = item.is_overlay();
                                let node = if from_ov {
                                    &ov.descendants[item.desc_idx as usize]
                                } else {
                                    &snap.descendants[item.desc_idx as usize]
                                };
                                (
                                    &node.tx,
                                    node.sender,
                                    item.desc_idx + 1,
                                    item.desc_end(),
                                    from_ov,
                                    true,
                                )
                            }
                            _ => return None,
                        };

                    self.popped_count += 1;
                    if self.has_extra_non_consecutive && self.new_transaction_receiver.is_some() {
                        self.popped.push(*node_tx.transaction.id());
                    }

                    let invalid_sender = !self.invalid.is_empty() && {
                        let bit =
                            (node_sender.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize;
                        (self.invalid_bloom[bit >> 6] & (1u64 << (bit & 63)) != 0) &&
                            self.invalid.contains(&node_sender)
                    };
                    if invalid_sender {
                        debug!(
                            target: "txpool",
                            "[{:?}] skipping invalid transaction",
                            node_tx.transaction.hash()
                        );
                        if from_heap {
                            self.independent.flat_heap.pop();
                        }
                        if desc_start < desc_end && self.new_transaction_receiver.is_some() {
                            let desc_end_raw =
                                if from_ov { desc_end | DESC_OVERLAY_BIT } else { desc_end };
                            self.skipped_desc_ranges.push((desc_start, desc_end_raw));
                        }
                        continue
                    }

                    if desc_start < desc_end {
                        let next = if from_ov {
                            &ov.descendants[desc_start as usize]
                        } else {
                            &snap.descendants[desc_start as usize]
                        };
                        let next_item = FlatHeapItem::new(
                            &next.tx.priority,
                            next.tx.submission_id,
                            desc_start,
                            desc_end,
                            from_ov,
                        );
                        if from_heap {
                            self.independent.flat_heap.replace_root(next_item);
                        } else {
                            self.independent.flat_heap.push(next_item);
                        }
                    } else if from_heap {
                        self.independent.flat_heap.pop();
                    }

                    if self.skip_blobs && node_tx.transaction.is_eip4844() {
                        let tx_arc = Arc::clone(&node_tx.transaction);
                        self.mark_invalid(
                            &tx_arc,
                            InvalidPoolTransactionError::Eip4844(
                                Eip4844PoolTransactionError::NoEip4844Blobs,
                            ),
                        );
                        continue
                    }

                    if self.new_transaction_receiver.is_some() {
                        self.last_priority = Some(node_tx.priority.clone());
                    }
                    return Some(Arc::clone(&node_tx.transaction))
                }

                let (node_tx, node_sender, desc_start, desc_end, from_heap) =
                    if let Some(indep) = (*idx > 0).then(|| &cur_slice[*idx - 1]) {
                        if let Some(fh) = self.independent.flat_heap.peek() &&
                            fh.cmp_pending(&indep.tx) == std::cmp::Ordering::Greater
                        {
                            let node = &snap.descendants[fh.desc_idx as usize];
                            (&node.tx, node.sender, fh.desc_idx + 1, fh.desc_end(), true)
                        } else {
                            *idx -= 1;
                            (&indep.tx, indep.sender, indep.desc_start, indep.desc_end, false)
                        }
                    } else if !*in_tail && snap.has_tail {
                        snap_advance_to_tail(snap, cur_slice, idx, in_tail);
                        continue
                    } else {
                        let fh = self.independent.flat_heap.peek()?;
                        let node = &snap.descendants[fh.desc_idx as usize];
                        (&node.tx, node.sender, fh.desc_idx + 1, fh.desc_end(), true)
                    };

                self.popped_count += 1;
                if self.has_extra_non_consecutive && self.new_transaction_receiver.is_some() {
                    self.popped.push(*node_tx.transaction.id());
                }

                let invalid_sender = !self.invalid.is_empty() && {
                    let bit =
                        (node_sender.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize;
                    (self.invalid_bloom[bit >> 6] & (1u64 << (bit & 63)) != 0) &&
                        self.invalid.contains(&node_sender)
                };
                if invalid_sender {
                    debug!(
                        target: "txpool",
                        "[{:?}] skipping invalid transaction",
                        node_tx.transaction.hash()
                    );
                    if from_heap {
                        self.independent.flat_heap.pop();
                    }
                    if desc_start < desc_end && self.new_transaction_receiver.is_some() {
                        self.skipped_desc_ranges.push((desc_start, desc_end));
                    }
                    continue
                }

                if desc_start < desc_end {
                    let next = &snap.descendants[desc_start as usize];
                    let next_item = FlatHeapItem::new(
                        &next.tx.priority,
                        next.tx.submission_id,
                        desc_start,
                        desc_end,
                        false,
                    );
                    if from_heap {
                        self.independent.flat_heap.replace_root(next_item);
                    } else {
                        self.independent.flat_heap.push(next_item);
                    }
                } else if from_heap {
                    self.independent.flat_heap.pop();
                }

                if self.skip_blobs && node_tx.transaction.is_eip4844() {
                    let tx_arc = Arc::clone(&node_tx.transaction);
                    self.mark_invalid(
                        &tx_arc,
                        InvalidPoolTransactionError::Eip4844(
                            Eip4844PoolTransactionError::NoEip4844Blobs,
                        ),
                    );
                    continue
                }

                if self.new_transaction_receiver.is_some() {
                    self.last_priority = Some(node_tx.priority.clone());
                }
                return Some(Arc::clone(&node_tx.transaction))
            }

            // Fast 3-way zero-Arc::clone path for Flat mode with unlocked lower-fee transactions
            // (`best_transactions_with_attributes`), no overlay, and no live updates.
            if !self.received_live_update && !self.dedup_unlocked {
                let IndependentSnapshot::Flat { snap, cur_slice, idx, in_tail, overlay, .. } =
                    &mut self.independent.source;
                if overlay.is_none() {
                    let mut winner: u8 = 255;
                    if *idx > 0 {
                        winner = 0;
                    } else if !*in_tail && snap.has_tail {
                        snap_advance_to_tail(snap, cur_slice, idx, in_tail);
                        if *idx > 0 {
                            winner = 0;
                        }
                    }
                    if let Some(fh) = self.independent.flat_heap.peek() {
                        let beats = match winner {
                            0 => {
                                fh.cmp_pending(&cur_slice[*idx - 1].tx) ==
                                    std::cmp::Ordering::Greater
                            }
                            _ => true,
                        };
                        if beats {
                            winner = 1;
                        }
                    }
                    if let Some(ex) = self.independent.extra.peek() {
                        let beats = match winner {
                            0 => ex.tx > cur_slice[*idx - 1].tx,
                            1 => {
                                self.independent.flat_heap.peek().unwrap().cmp_pending(&ex.tx) ==
                                    std::cmp::Ordering::Less
                            }
                            _ => true,
                        };
                        if beats {
                            winner = 2;
                        }
                    }
                    match winner {
                        0 | 1 => {
                            let from_heap = winner == 1;
                            let (node_tx, node_sender, desc_start, desc_end) = if from_heap {
                                let fh = self.independent.flat_heap.peek().unwrap();
                                let node = &snap.descendants[fh.desc_idx as usize];
                                (&node.tx, node.sender, fh.desc_idx + 1, fh.desc_end())
                            } else {
                                *idx -= 1;
                                let node = &cur_slice[*idx];
                                (&node.tx, node.sender, node.desc_start, node.desc_end)
                            };
                            self.popped_count += 1;
                            if self.has_extra_non_consecutive &&
                                self.new_transaction_receiver.is_some()
                            {
                                self.popped.push(*node_tx.transaction.id());
                            }
                            let invalid_sender = !self.invalid.is_empty() && {
                                let bit = (node_sender.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >>
                                    55) as usize;
                                (self.invalid_bloom[bit >> 6] & (1u64 << (bit & 63)) != 0) &&
                                    self.invalid.contains(&node_sender)
                            };
                            if invalid_sender {
                                debug!(
                                    target: "txpool",
                                    "[{:?}] skipping invalid transaction",
                                    node_tx.transaction.hash()
                                );
                                if from_heap {
                                    self.independent.flat_heap.pop();
                                }
                                if desc_start < desc_end && self.new_transaction_receiver.is_some()
                                {
                                    self.skipped_desc_ranges.push((desc_start, desc_end));
                                }
                                continue
                            }
                            if desc_start < desc_end {
                                let next = &snap.descendants[desc_start as usize];
                                let next_item = FlatHeapItem::new(
                                    &next.tx.priority,
                                    next.tx.submission_id,
                                    desc_start,
                                    desc_end,
                                    false,
                                );
                                if from_heap {
                                    self.independent.flat_heap.replace_root(next_item);
                                } else {
                                    self.independent.flat_heap.push(next_item);
                                }
                            } else {
                                if from_heap {
                                    self.independent.flat_heap.pop();
                                }
                                if !self.unlocked.is_empty() {
                                    let unlock_id = node_tx.unlocks();
                                    if let Some(unlocked) = self.unlocked.remove(&unlock_id) {
                                        self.independent.extra.push(ExtraEntry::plain(unlocked));
                                    }
                                }
                            }
                            if self.skip_blobs && node_tx.transaction.is_eip4844() {
                                let tx_arc = Arc::clone(&node_tx.transaction);
                                self.mark_invalid(
                                    &tx_arc,
                                    InvalidPoolTransactionError::Eip4844(
                                        Eip4844PoolTransactionError::NoEip4844Blobs,
                                    ),
                                );
                                continue
                            }
                            if self.new_transaction_receiver.is_some() {
                                self.last_priority = Some(node_tx.priority.clone());
                            }
                            return Some(Arc::clone(&node_tx.transaction))
                        }
                        2 => {
                            let e = self.independent.extra.pop().unwrap();
                            let best = e.tx;
                            self.popped_count += 1;
                            if self.has_extra_non_consecutive &&
                                self.new_transaction_receiver.is_some()
                            {
                                self.popped.push(*best.transaction.id());
                            }
                            let sender_id = best.transaction.sender_id();
                            if self.is_sender_invalid(sender_id) {
                                debug!(
                                    target: "txpool",
                                    "[{:?}] skipping invalid transaction",
                                    best.transaction.hash()
                                );
                                continue
                            }
                            let unlock_id = best.unlocks();
                            if !self.unlocked.is_empty() &&
                                let Some(unlocked) = self.unlocked.remove(&unlock_id)
                            {
                                self.independent.extra.push(ExtraEntry::plain(unlocked));
                            } else if self.has_extra_non_consecutive &&
                                let Some(unlocked) = self.independent.flat_find(&unlock_id)
                            {
                                self.independent.extra.push(ExtraEntry::plain(unlocked.clone()));
                            }
                            if self.skip_blobs && best.transaction.is_eip4844() {
                                self.mark_invalid(
                                    &best.transaction,
                                    InvalidPoolTransactionError::Eip4844(
                                        Eip4844PoolTransactionError::NoEip4844Blobs,
                                    ),
                                );
                                continue
                            }
                            if self.new_transaction_receiver.is_some() {
                                self.last_priority = Some(best.priority);
                            }
                            return Some(best.transaction)
                        }
                        _ => return None,
                    }
                }
            }

            let (best, desc_start, desc_end_raw) =
                if self.received_live_update || self.dedup_unlocked {
                    self.pop_best()?
                } else {
                    let skipped_out = self
                        .new_transaction_receiver
                        .is_some()
                        .then_some(&mut self.skipped_desc_ranges);
                    let res = self.independent.pop_valid_with_desc(
                        false,
                        &self.invalid,
                        skipped_out,
                        &mut self.popped_count,
                    )?;
                    self.popped_count += 1;
                    if self.new_transaction_receiver.is_some() &&
                        self.independent.has_extra_non_consecutive()
                    {
                        self.popped.push(*res.0.transaction.id());
                    }
                    res
                };
            let sender_id = best.transaction.sender_id();

            if !self.invalid.is_empty() && self.invalid.contains(&sender_id) {
                debug!(
                    target: "txpool",
                    "[{:?}] skipping invalid transaction",
                    best.transaction.hash()
                );
                let desc_end = desc_end_raw & DESC_END_MASK;
                if !self.received_live_update &&
                    desc_start != DESC_FALLBACK &&
                    desc_start < desc_end &&
                    self.new_transaction_receiver.is_some()
                {
                    self.skipped_desc_ranges.push((desc_start, desc_end_raw));
                }
                continue
            }

            if !self.received_live_update && desc_start != DESC_FALLBACK {
                let from_ov = (desc_end_raw & DESC_OVERLAY_BIT) != 0;
                let desc_end = desc_end_raw & DESC_END_MASK;
                if desc_start < desc_end {
                    let IndependentSnapshot::Flat { snap, overlay, .. } = &self.independent.source;
                    let next = if from_ov {
                        &overlay.as_deref().unwrap().descendants[desc_start as usize]
                    } else {
                        &snap.descendants[desc_start as usize]
                    };
                    self.independent.flat_heap.push(FlatHeapItem::new(
                        &next.tx.priority,
                        next.tx.submission_id,
                        desc_start,
                        desc_end,
                        from_ov,
                    ));
                } else if !self.unlocked.is_empty() {
                    let unlock_id = best.unlocks();
                    if self.dedup_unlocked {
                        if let Some(unlocked) = self.unlocked.get(&unlock_id) {
                            self.independent.push(unlocked.clone());
                        }
                    } else if let Some(unlocked) = self.unlocked.remove(&unlock_id) {
                        self.independent.push(unlocked);
                    }
                }
            } else if !self.received_live_update && !self.dedup_unlocked {
                let unlock_id = best.unlocks();
                if !self.unlocked.is_empty() &&
                    let Some(unlocked) = self.unlocked.remove(&unlock_id)
                {
                    self.independent.push(unlocked);
                } else if let Some(unlocked) = self.get_all_tx(&unlock_id) {
                    self.independent.push(unlocked.clone());
                }
            } else if let Some(unlocked) = self.get_tx(&best.unlocks()) {
                self.independent.push(unlocked.clone());
            }

            if self.skip_blobs && best.transaction.is_eip4844() {
                self.mark_invalid(
                    &best.transaction,
                    InvalidPoolTransactionError::Eip4844(
                        Eip4844PoolTransactionError::NoEip4844Blobs,
                    ),
                )
            } else {
                if self.new_transaction_receiver.is_some() {
                    self.last_priority = Some(best.priority);
                }
                return Some(best.transaction)
            }
        }
    }
}

/// Result of attempting to receive a new transaction from the channel during iteration.
///
/// This enum determines how a newly received transaction should be handled based on its priority
/// relative to transactions already yielded by the iterator.
enum IncomingTransaction<T: TransactionOrdering> {
    /// Process the transaction normally: add to both `all` map and potentially to `independent`
    /// set (if it has no ancestor).
    ///
    /// This variant is used when the transaction's priority is lower than or equal to the last
    /// yielded transaction, meaning it can be safely processed without breaking the descending
    /// priority order.
    Process(PendingTransaction<T>),

    /// Stash the transaction: add only to the `all` map, but NOT to the `independent` set.
    ///
    /// This variant is used when the transaction has a higher priority than the last yielded
    /// transaction. We cannot yield it immediately (to maintain strict priority ordering), but we
    /// must still track it so that:
    /// - Its descendants can find it via `ancestor()` lookups
    /// - We prevent those descendants from being incorrectly promoted to `independent`
    ///
    /// Without stashing, if a child of this transaction arrives later, it would fail to find its
    /// parent in `all`, be marked as `independent`, and be yielded out of order (before its
    /// parent), causing nonce gaps.
    Stash(PendingTransaction<T>),
}

impl<T: TransactionOrdering> crate::traits::BestTransactions for BestTransactions<T> {
    fn mark_invalid(&mut self, tx: &Self::Item, kind: InvalidPoolTransactionError) {
        Self::mark_invalid(self, tx, kind)
    }

    fn no_updates(&mut self) {
        self.new_transaction_receiver.take();
        self.last_priority.take();
    }

    fn allow_updates_out_of_order(&mut self) {
        self.allow_updates_out_of_order = true;
    }

    fn skip_blobs(&mut self) {
        self.set_skip_blobs(true);
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        self.skip_blobs = skip_blobs;
    }
}

impl<T: TransactionOrdering> Iterator for BestTransactions<T> {
    type Item = Arc<ValidPoolTransaction<T::Transaction>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_tx()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.new_transaction_receiver.is_some() {
            return (0, None)
        }
        let remaining = match &self.all {
            BestAll::FlatOnly { total_len } => total_len.saturating_sub(self.popped_count),
            BestAll::Live(map) => map.len() + self.unlocked.len(),
        };
        (0, Some(remaining))
    }
}

/// A [`BestTransactions`](crate::traits::BestTransactions) implementation that filters the
/// transactions of iter with predicate.
///
/// Filter out transactions are marked as invalid:
/// [`BestTransactions::mark_invalid`](crate::traits::BestTransactions::mark_invalid).
pub struct BestTransactionFilter<I, P> {
    pub(crate) best: I,
    pub(crate) predicate: P,
}

impl<I, P> BestTransactionFilter<I, P> {
    /// Create a new [`BestTransactionFilter`] with the given predicate.
    pub const fn new(best: I, predicate: P) -> Self {
        Self { best, predicate }
    }
}

impl<I, P> Iterator for BestTransactionFilter<I, P>
where
    I: crate::traits::BestTransactions,
    P: FnMut(&<I as Iterator>::Item) -> bool,
{
    type Item = <I as Iterator>::Item;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let best = self.best.next()?;
            if (self.predicate)(&best) {
                return Some(best)
            }
            self.best.mark_invalid(
                &best,
                InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
            );
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let (_, upper) = self.best.size_hint();
        (0, upper)
    }
}

impl<I, P> crate::traits::BestTransactions for BestTransactionFilter<I, P>
where
    I: crate::traits::BestTransactions,
    P: FnMut(&<I as Iterator>::Item) -> bool + Send,
{
    fn mark_invalid(&mut self, tx: &Self::Item, kind: InvalidPoolTransactionError) {
        crate::traits::BestTransactions::mark_invalid(&mut self.best, tx, kind)
    }

    fn no_updates(&mut self) {
        self.best.no_updates()
    }

    fn allow_updates_out_of_order(&mut self) {
        self.best.allow_updates_out_of_order()
    }

    fn skip_blobs(&mut self) {
        self.set_skip_blobs(true)
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        self.best.set_skip_blobs(skip_blobs)
    }
}

impl<I: fmt::Debug, P> fmt::Debug for BestTransactionFilter<I, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BestTransactionFilter").field("best", &self.best).finish()
    }
}

/// Wrapper over [`crate::traits::BestTransactions`] that prioritizes transactions of certain
/// senders capping total gas used by such transactions.
#[derive(Debug)]
pub struct BestTransactionsWithPrioritizedSenders<I: Iterator> {
    /// Inner iterator
    inner: I,
    /// A set of senders which transactions should be prioritized
    prioritized_senders: AddressSet,
    /// Maximum total gas limit of prioritized transactions
    max_prioritized_gas: u64,
    /// Buffer with transactions that are not being prioritized. Those will be the first to be
    /// included after the prioritized transactions
    buffer: VecDeque<I::Item>,
    /// Tracker of total gas limit of prioritized transactions. Once it reaches
    /// `max_prioritized_gas` no more transactions will be prioritized
    prioritized_gas: u64,
}

impl<I: Iterator> BestTransactionsWithPrioritizedSenders<I> {
    /// Constructs a new [`BestTransactionsWithPrioritizedSenders`].
    pub fn new(prioritized_senders: AddressSet, max_prioritized_gas: u64, inner: I) -> Self {
        Self {
            inner,
            prioritized_senders,
            max_prioritized_gas,
            buffer: Default::default(),
            prioritized_gas: Default::default(),
        }
    }
}

impl<I, T> Iterator for BestTransactionsWithPrioritizedSenders<I>
where
    I: crate::traits::BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    T: PoolTransaction,
{
    type Item = <I as Iterator>::Item;

    fn next(&mut self) -> Option<Self::Item> {
        // If we have space, try prioritizing transactions
        if self.prioritized_gas < self.max_prioritized_gas {
            for item in &mut self.inner {
                if self.prioritized_senders.contains(&item.transaction.sender()) &&
                    self.prioritized_gas + item.transaction.gas_limit() <=
                        self.max_prioritized_gas
                {
                    self.prioritized_gas += item.transaction.gas_limit();
                    return Some(item)
                }
                self.buffer.push_back(item);
            }
        }

        if let Some(item) = self.buffer.pop_front() {
            Some(item)
        } else {
            self.inner.next()
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let buffered = self.buffer.len();
        let (inner_lower, inner_upper) = self.inner.size_hint();

        (
            buffered.saturating_add(inner_lower),
            inner_upper.and_then(|upper| upper.checked_add(buffered)),
        )
    }
}

impl<I, T> crate::traits::BestTransactions for BestTransactionsWithPrioritizedSenders<I>
where
    I: crate::traits::BestTransactions<Item = Arc<ValidPoolTransaction<T>>>,
    T: PoolTransaction,
{
    fn mark_invalid(&mut self, tx: &Self::Item, kind: InvalidPoolTransactionError) {
        self.inner.mark_invalid(tx, kind)
    }

    fn no_updates(&mut self) {
        self.inner.no_updates()
    }

    fn allow_updates_out_of_order(&mut self) {
        self.inner.allow_updates_out_of_order()
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        if skip_blobs {
            self.buffer.retain(|tx| !tx.transaction.is_eip4844())
        }
        self.inner.set_skip_blobs(skip_blobs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pool::pending::PendingPool,
        test_utils::{MockOrdering, MockTransaction, MockTransactionFactory},
        BestTransactions, Priority,
    };

    #[test]
    fn test_best_iter() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_tx = 10;
        // insert 10 gapless tx
        let tx = MockTransaction::eip1559();
        for nonce in 0..num_tx {
            let tx = tx.clone().rng_hash().with_nonce(nonce);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best();
        assert_eq!(best.all.len(), num_tx as usize);
        assert_eq!(best.independent.len(), 1);

        // check tx are returned in order
        for nonce in 0..num_tx {
            assert_eq!(best.independent.len(), 1);
            let tx = best.next().unwrap();
            assert_eq!(tx.nonce(), nonce);
        }
    }

    #[test]
    fn test_best_transactions_size_hint() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        for nonce in 0..3 {
            let tx = MockTransaction::eip1559().rng_hash().with_nonce(nonce);
            pool.add_transaction(Arc::new(f.validated(tx)), 0);
        }

        let mut best = pool.best();
        assert_eq!(best.size_hint(), (0, None));

        best.no_updates();
        assert_eq!(best.size_hint(), (0, Some(3)));

        assert_eq!(best.next().unwrap().nonce(), 0);
        assert_eq!(best.size_hint(), (0, Some(2)));
    }

    #[test]
    fn test_best_transactions_with_fees_size_hint() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        for nonce in 0..3 {
            let tx = MockTransaction::eip1559().rng_hash().with_nonce(nonce).with_max_fee(100);
            pool.add_transaction(Arc::new(f.validated(tx)), 0);
        }

        let mut best = pool.best_with_basefee_and_blobfee(10, 0);
        best.no_updates();

        assert_eq!(best.size_hint(), (0, Some(3)));
        assert_eq!(best.next().unwrap().nonce(), 0);
        assert_eq!(best.size_hint(), (0, Some(2)));
    }

    #[test]
    fn test_best_transaction_filter_size_hint() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        for nonce in 0..3 {
            let tx = MockTransaction::eip1559().rng_hash().with_nonce(nonce);
            pool.add_transaction(Arc::new(f.validated(tx)), 0);
        }

        let best = pool.best().without_updates();
        let mut filter =
            BestTransactionFilter::new(best, |_: &Arc<ValidPoolTransaction<MockTransaction>>| {
                false
            });

        assert_eq!(filter.size_hint(), (0, Some(3)));
        assert!(filter.next().is_none());
        assert_eq!(filter.size_hint(), (0, Some(0)));
    }

    #[test]
    fn test_best_transactions_with_prioritized_senders_size_hint() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        for gas_price in 0..5 {
            let tx = MockTransaction::eip1559().with_gas_price((gas_price + 1) * 10);
            pool.add_transaction(Arc::new(f.validated(tx)), 0);
        }

        let prioritized_tx = MockTransaction::eip1559().with_gas_price(5).with_gas_limit(200);
        let prioritized_sender = prioritized_tx.sender();
        pool.add_transaction(Arc::new(f.validated(prioritized_tx)), 0);

        let mut best = BestTransactionsWithPrioritizedSenders::new(
            AddressSet::from_iter([prioritized_sender]),
            200,
            pool.best().without_updates(),
        );

        assert_eq!(best.size_hint(), (0, Some(6)));
        assert_eq!(best.next().unwrap().sender(), prioritized_sender);
        assert_eq!(best.size_hint(), (5, Some(5)));
    }

    #[test]
    fn test_best_iter_invalid() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_tx = 10;
        // insert 10 gapless tx
        let tx = MockTransaction::eip1559();
        for nonce in 0..num_tx {
            let tx = tx.clone().rng_hash().with_nonce(nonce);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best();

        // mark the first tx as invalid
        let invalid = best.independent.first_tx().unwrap();
        best.mark_invalid(
            &invalid.transaction,
            InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
        );

        // iterator is empty
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_transactions_iter_invalid() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_tx = 10;
        // insert 10 gapless tx
        let tx = MockTransaction::eip1559();
        for nonce in 0..num_tx {
            let tx = tx.clone().rng_hash().with_nonce(nonce);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best: Box<
            dyn crate::traits::BestTransactions<Item = Arc<ValidPoolTransaction<MockTransaction>>>,
        > = Box::new(pool.best());

        let tx = Iterator::next(&mut best).unwrap();
        crate::traits::BestTransactions::mark_invalid(
            &mut *best,
            &tx,
            InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
        );
        assert!(Iterator::next(&mut best).is_none());
    }

    #[test]
    fn test_best_with_fees_iter_base_fee_satisfied() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_tx = 5;
        let base_fee: u64 = 10;
        let base_fee_per_blob_gas: u64 = 15;

        // Insert transactions with a max_fee_per_gas greater than or equal to the base fee
        // Without blob fee
        for nonce in 0..num_tx {
            let tx = MockTransaction::eip1559()
                .rng_hash()
                .with_nonce(nonce)
                .with_max_fee(base_fee as u128 + 5);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);

        for nonce in 0..num_tx {
            let tx = best.next().expect("Transaction should be returned");
            assert_eq!(tx.nonce(), nonce);
            assert!(tx.transaction.max_fee_per_gas() >= base_fee as u128);
        }
    }

    #[test]
    fn test_best_with_fees_iter_base_fee_violated() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_tx = 5;
        let base_fee: u64 = 20;
        let base_fee_per_blob_gas: u64 = 15;

        // Insert transactions with a max_fee_per_gas less than the base fee
        for nonce in 0..num_tx {
            let tx = MockTransaction::eip1559()
                .rng_hash()
                .with_nonce(nonce)
                .with_max_fee(base_fee as u128 - 5);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);

        // No transaction should be returned since all violate the base fee
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_with_fees_iter_blob_fee_satisfied() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_tx = 5;
        let base_fee: u64 = 10;
        let base_fee_per_blob_gas: u64 = 20;

        // Insert transactions with a max_fee_per_blob_gas greater than or equal to the base fee per
        // blob gas
        for nonce in 0..num_tx {
            let tx = MockTransaction::eip4844()
                .rng_hash()
                .with_nonce(nonce)
                .with_max_fee(base_fee as u128 + 5)
                .with_blob_fee(base_fee_per_blob_gas as u128 + 5);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);

        // All transactions should be returned in order since they satisfy both base fee and blob
        // fee
        for nonce in 0..num_tx {
            let tx = best.next().expect("Transaction should be returned");
            assert_eq!(tx.nonce(), nonce);
            assert!(tx.transaction.max_fee_per_gas() >= base_fee as u128);
            assert!(
                tx.transaction.max_fee_per_blob_gas().unwrap() >= base_fee_per_blob_gas as u128
            );
        }

        // No more transactions should be returned
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_with_fees_iter_blob_fee_violated() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_tx = 5;
        let base_fee: u64 = 10;
        let base_fee_per_blob_gas: u64 = 20;

        // Insert transactions with a max_fee_per_blob_gas less than the base fee per blob gas
        for nonce in 0..num_tx {
            let tx = MockTransaction::eip4844()
                .rng_hash()
                .with_nonce(nonce)
                .with_max_fee(base_fee as u128 + 5)
                .with_blob_fee(base_fee_per_blob_gas as u128 - 5);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);

        // No transaction should be returned since all violate the blob fee
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_with_fees_iter_mixed_fees() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let base_fee: u64 = 10;
        let base_fee_per_blob_gas: u64 = 20;

        // Insert transactions with varying max_fee_per_gas and max_fee_per_blob_gas
        let tx1 =
            MockTransaction::eip1559().rng_hash().with_nonce(0).with_max_fee(base_fee as u128 + 5);
        let tx2 = MockTransaction::eip4844()
            .rng_hash()
            .with_nonce(1)
            .with_max_fee(base_fee as u128 + 5)
            .with_blob_fee(base_fee_per_blob_gas as u128 + 5);
        let tx3 = MockTransaction::eip4844()
            .rng_hash()
            .with_nonce(2)
            .with_max_fee(base_fee as u128 + 5)
            .with_blob_fee(base_fee_per_blob_gas as u128 - 5);
        let tx4 =
            MockTransaction::eip1559().rng_hash().with_nonce(3).with_max_fee(base_fee as u128 - 5);

        pool.add_transaction(Arc::new(f.validated(tx1.clone())), 0);
        pool.add_transaction(Arc::new(f.validated(tx2.clone())), 0);
        pool.add_transaction(Arc::new(f.validated(tx3)), 0);
        pool.add_transaction(Arc::new(f.validated(tx4)), 0);

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);

        let expected_order = vec![tx1, tx2];
        for expected_tx in expected_order {
            let tx = best.next().expect("Transaction should be returned");
            assert_eq!(tx.transaction, expected_tx);
        }

        // No more transactions should be returned
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_add_transaction_with_next_nonce() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        // Add 5 transactions with increasing nonces to the pool
        let num_tx = 5;
        let tx = MockTransaction::eip1559();
        for nonce in 0..num_tx {
            let tx = tx.clone().rng_hash().with_nonce(nonce);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        // Create a BestTransactions iterator from the pool
        let mut best = pool.best();

        // Use a broadcast channel for transaction updates
        let (tx_sender, tx_receiver) =
            tokio::sync::broadcast::channel::<PendingTransaction<MockOrdering>>(1000);
        best.new_transaction_receiver = Some(LiveTxReceiver::new(tx_receiver, None));

        // Create a new transaction with nonce 5 and validate it
        let new_tx = MockTransaction::eip1559().rng_hash().with_nonce(5);
        let valid_new_tx = f.validated(new_tx);

        // Send the new transaction through the broadcast channel
        let pending_tx = PendingTransaction {
            submission_id: 10,
            transaction: Arc::new(valid_new_tx.clone()),
            priority: Priority::Value(1000),
        };
        tx_sender.send(pending_tx.clone()).unwrap();

        // Add new transactions to the iterator
        best.add_new_transactions();

        // Verify that the new transaction has been added to the 'all' map
        assert_eq!(best.all.len(), 6);
        assert!(best.all.contains_key(valid_new_tx.id()));

        // Verify that the new transaction has been added to the 'independent' set
        assert_eq!(best.independent.len(), 2);
        assert!(best.independent.contains(&pending_tx));
    }

    #[test]
    fn test_best_add_transaction_with_ancestor() {
        // Initialize a new PendingPool with default MockOrdering and MockTransactionFactory
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        // Add 5 transactions with increasing nonces to the pool
        let num_tx = 5;
        let tx = MockTransaction::eip1559();
        for nonce in 0..num_tx {
            let tx = tx.clone().rng_hash().with_nonce(nonce);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        // Create a BestTransactions iterator from the pool
        let mut best = pool.best();

        // Use a broadcast channel for transaction updates
        let (tx_sender, tx_receiver) =
            tokio::sync::broadcast::channel::<PendingTransaction<MockOrdering>>(1000);
        best.new_transaction_receiver = Some(LiveTxReceiver::new(tx_receiver, None));

        // Create a new transaction with nonce 5 and validate it
        let base_tx1 = MockTransaction::eip1559().rng_hash().with_nonce(5);
        let valid_new_tx1 = f.validated(base_tx1.clone());

        // Send the new transaction through the broadcast channel
        let pending_tx1 = PendingTransaction {
            submission_id: 10,
            transaction: Arc::new(valid_new_tx1.clone()),
            priority: Priority::Value(1000),
        };
        tx_sender.send(pending_tx1.clone()).unwrap();

        // Add new transactions to the iterator
        best.add_new_transactions();

        // Verify that the new transaction has been added to the 'all' map
        assert_eq!(best.all.len(), 6);
        assert!(best.all.contains_key(valid_new_tx1.id()));

        // Verify that the new transaction has been added to the 'independent' set
        assert_eq!(best.independent.len(), 2);
        assert!(best.independent.contains(&pending_tx1));

        // Attempt to add a new transaction with a different nonce (not a duplicate)
        let base_tx2 = base_tx1.with_nonce(6);
        let valid_new_tx2 = f.validated(base_tx2);

        // Send the new transaction through the broadcast channel
        let pending_tx2 = PendingTransaction {
            submission_id: 11, // Different submission ID
            transaction: Arc::new(valid_new_tx2.clone()),
            priority: Priority::Value(1000),
        };
        tx_sender.send(pending_tx2.clone()).unwrap();

        // Add new transactions to the iterator
        best.add_new_transactions();

        // Verify that the new transaction has been added to 'all'
        assert_eq!(best.all.len(), 7);
        assert!(best.all.contains_key(valid_new_tx2.id()));

        // Verify that the new transaction has not been added to the 'independent' set
        assert_eq!(best.independent.len(), 2);
        assert!(!best.independent.contains(&pending_tx2));
    }

    #[test]
    fn test_best_transactions_filter_trait_object() {
        // Initialize a new PendingPool with default MockOrdering and MockTransactionFactory
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        // Add 5 transactions with increasing nonces to the pool
        let num_tx = 5;
        let tx = MockTransaction::eip1559();
        for nonce in 0..num_tx {
            let tx = tx.clone().rng_hash().with_nonce(nonce);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        // Create a trait object of BestTransactions iterator from the pool
        let best: Box<dyn crate::traits::BestTransactions<Item = _>> = Box::new(pool.best());

        // Create a filter that only returns transactions with even nonces
        let filter =
            BestTransactionFilter::new(best, |tx: &Arc<ValidPoolTransaction<MockTransaction>>| {
                tx.nonce().is_multiple_of(2)
            });

        // Verify that the filter only returns transactions with even nonces
        for tx in filter {
            assert_eq!(tx.nonce() % 2, 0);
        }
    }

    #[test]
    fn test_best_transactions_prioritized_senders() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        // Add 5 plain transactions from different senders with increasing gas price
        for gas_price in 0..5 {
            let tx = MockTransaction::eip1559().with_gas_price((gas_price + 1) * 10);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        // Add another transaction with 5 gas price that's going to be prioritized by sender
        let prioritized_tx = MockTransaction::eip1559().with_gas_price(5).with_gas_limit(200);
        let valid_prioritized_tx = f.validated(prioritized_tx.clone());
        pool.add_transaction(Arc::new(valid_prioritized_tx), 0);

        // Add another transaction with 3 gas price that should not be prioritized by sender because
        // of gas limit.
        let prioritized_tx2 = MockTransaction::eip1559().with_gas_price(3);
        let valid_prioritized_tx2 = f.validated(prioritized_tx2.clone());
        pool.add_transaction(Arc::new(valid_prioritized_tx2), 0);

        let prioritized_senders =
            AddressSet::from_iter([prioritized_tx.sender(), prioritized_tx2.sender()]);
        let best =
            BestTransactionsWithPrioritizedSenders::new(prioritized_senders, 200, pool.best());

        // Verify that the prioritized transaction is returned first
        // and the rest are returned in the reverse order of gas price
        let mut iter = best.into_iter();
        let top_of_block_tx = iter.next().unwrap();
        assert_eq!(top_of_block_tx.max_fee_per_gas(), 5);
        assert_eq!(top_of_block_tx.sender(), prioritized_tx.sender());
        for gas_price in (0..5).rev() {
            assert_eq!(iter.next().unwrap().max_fee_per_gas(), (gas_price + 1) * 10);
        }

        // Due to the gas limit, the transaction from second-prioritized sender was not
        // prioritized.
        let top_of_block_tx2 = iter.next().unwrap();
        assert_eq!(top_of_block_tx2.max_fee_per_gas(), 3);
        assert_eq!(top_of_block_tx2.sender(), prioritized_tx2.sender());
    }

    #[test]
    fn test_best_with_fees_iter_no_blob_fee_required() {
        // Tests transactions without blob fees where base fees are checked.
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let base_fee: u64 = 10;
        let base_fee_per_blob_gas: u64 = 0; // No blob fee requirement

        // Insert transactions with max_fee_per_gas above the base fee
        for nonce in 0..5 {
            let tx = MockTransaction::eip1559()
                .rng_hash()
                .with_nonce(nonce)
                .with_max_fee(base_fee as u128 + 5);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);

        // All transactions should be returned as no blob fee requirement is imposed
        for nonce in 0..5 {
            let tx = best.next().expect("Transaction should be returned");
            assert_eq!(tx.nonce(), nonce);
        }

        // Ensure no more transactions are left
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_with_fees_iter_mix_of_blob_and_non_blob_transactions() {
        // Tests mixed scenarios with both blob and non-blob transactions.
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let base_fee: u64 = 10;
        let base_fee_per_blob_gas: u64 = 15;

        // Add a non-blob transaction that satisfies the base fee
        let tx_non_blob =
            MockTransaction::eip1559().rng_hash().with_nonce(0).with_max_fee(base_fee as u128 + 5);
        pool.add_transaction(Arc::new(f.validated(tx_non_blob.clone())), 0);

        // Add a blob transaction that satisfies both base fee and blob fee
        let tx_blob = MockTransaction::eip4844()
            .rng_hash()
            .with_nonce(1)
            .with_max_fee(base_fee as u128 + 5)
            .with_blob_fee(base_fee_per_blob_gas as u128 + 5);
        pool.add_transaction(Arc::new(f.validated(tx_blob.clone())), 0);

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);

        // Verify both transactions are returned
        let tx = best.next().expect("Transaction should be returned");
        assert_eq!(tx.transaction, tx_non_blob);

        let tx = best.next().expect("Transaction should be returned");
        assert_eq!(tx.transaction, tx_blob);

        // Ensure no more transactions are left
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_transactions_with_skipping_blobs() {
        // Tests the skip_blobs functionality to ensure blob transactions are skipped.
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        // Add a blob transaction
        let tx_blob = MockTransaction::eip4844().rng_hash().with_nonce(0).with_blob_fee(100);
        let valid_blob_tx = f.validated(tx_blob);
        pool.add_transaction(Arc::new(valid_blob_tx), 0);

        // Add a non-blob transaction
        let tx_non_blob = MockTransaction::eip1559().rng_hash().with_nonce(1).with_max_fee(200);
        let valid_non_blob_tx = f.validated(tx_non_blob.clone());
        pool.add_transaction(Arc::new(valid_non_blob_tx), 0);

        let mut best = pool.best();
        best.skip_blobs();

        // Only the non-blob transaction should be returned
        let tx = best.next().expect("Transaction should be returned");
        assert_eq!(tx.transaction, tx_non_blob);

        // Ensure no more transactions are left
        assert!(best.next().is_none());
    }

    #[test]
    fn test_best_transactions_no_updates() {
        // Tests the no_updates functionality to ensure it properly clears the
        // new_transaction_receiver.
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        // Add a transaction
        let tx = MockTransaction::eip1559().rng_hash().with_nonce(0).with_max_fee(100);
        let valid_tx = f.validated(tx);
        pool.add_transaction(Arc::new(valid_tx), 0);

        let mut best = pool.best();

        // Use a broadcast channel for transaction updates
        let (_tx_sender, tx_receiver) =
            tokio::sync::broadcast::channel::<PendingTransaction<MockOrdering>>(1000);
        best.new_transaction_receiver = Some(LiveTxReceiver::new(tx_receiver, None));

        // Ensure receiver is set
        assert!(best.new_transaction_receiver.is_some());

        // Call no_updates to clear the receiver
        best.no_updates();

        // Ensure receiver is cleared
        assert!(best.new_transaction_receiver.is_none());
    }

    #[test]
    fn test_best_transactions_yields_updates_after_empty() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut best = pool.best();
        best.allow_updates_out_of_order();

        assert!(best.next().is_none());

        let mut f = MockTransactionFactory::default();
        let tx = MockTransaction::eip1559().rng_hash();
        let valid_tx = Arc::new(f.validated(tx));
        let expected_hash = *valid_tx.hash();
        pool.add_transaction(valid_tx, 0);

        assert_eq!(*best.next().expect("new transaction should be yielded").hash(), expected_hash);
    }

    #[test]
    fn test_best_update_transaction_priority() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        // Add 5 transactions with increasing nonces to the pool
        let num_tx = 5;
        let tx = MockTransaction::eip1559();
        for nonce in 0..num_tx {
            let tx = tx.clone().rng_hash().with_nonce(nonce);
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        // Create a BestTransactions iterator from the pool
        let mut best = pool.best();

        // Use a broadcast channel for transaction updates
        let (tx_sender, tx_receiver) =
            tokio::sync::broadcast::channel::<PendingTransaction<MockOrdering>>(1000);
        best.new_transaction_receiver = Some(LiveTxReceiver::new(tx_receiver, None));

        // yield one tx, effectively locking in the highest prio
        let first = best.next().unwrap();

        // Create a new transaction with nonce 5 and validate it
        let new_higher_fee_tx = MockTransaction::eip1559().with_nonce(0);
        let valid_new_higher_fee_tx = f.validated(new_higher_fee_tx);

        // Send the new transaction through the broadcast channel
        let pending_tx = PendingTransaction {
            submission_id: 10,
            transaction: Arc::new(valid_new_higher_fee_tx.clone()),
            priority: Priority::Value(u128::MAX),
        };
        tx_sender.send(pending_tx).unwrap();

        // ensure that the higher prio tx is skipped since we yielded a lower one
        for tx in best {
            assert_eq!(tx.sender_id(), first.sender_id());
            assert_ne!(tx.sender_id(), valid_new_higher_fee_tx.sender_id());
        }
    }

    /// Reproduces the "Blob Transaction Ordering, Multiple Clients" Hive scenario.
    ///
    /// Sender A contributes 5-blob transactions while sender B contributes 1-blob transactions.
    /// A single payload build should be able to fill the block with 6 blobs total (5+1).
    #[test]
    fn test_blob_transaction_ordering_multiple_clients_shape() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let base_fee: u64 = 10;
        let base_fee_per_blob_gas: u64 = 1;
        let max_blob_count: u64 = 6;

        let sender_a = MockTransaction::eip4844()
            .with_blob_hashes(5)
            .with_max_fee(base_fee as u128 + 20)
            .with_priority_fee(base_fee as u128 + 20)
            .with_blob_fee(120);
        for nonce in 0..5u64 {
            let tx = sender_a.clone().rng_hash().with_nonce(nonce);
            pool.add_transaction(Arc::new(f.validated(tx)), 0);
        }

        let sender_b = MockTransaction::eip4844()
            .with_blob_hashes(1)
            .with_max_fee(base_fee as u128 + 20)
            .with_priority_fee(base_fee as u128 + 20)
            .with_blob_fee(100);
        for nonce in 0..5u64 {
            let tx = sender_b.clone().rng_hash().with_nonce(nonce);
            pool.add_transaction(Arc::new(f.validated(tx)), 0);
        }

        let mut best = pool.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas);
        let mut block_blob_count = 0u64;
        let mut included_txs = 0u64;

        while let Some(tx) = best.next() {
            if let Some(tx_blob_count) = tx.transaction.blob_count() {
                if block_blob_count + tx_blob_count > max_blob_count {
                    crate::traits::BestTransactions::mark_invalid(
                        &mut best,
                        &tx,
                        InvalidPoolTransactionError::Eip4844(
                            Eip4844PoolTransactionError::TooManyEip4844Blobs {
                                have: block_blob_count + tx_blob_count,
                                permitted: max_blob_count,
                            },
                        ),
                    );
                    continue;
                }

                block_blob_count += tx_blob_count;
                included_txs += 1;

                if block_blob_count == max_blob_count {
                    best.skip_blobs();
                    break;
                }
            }
        }

        assert_eq!(
            block_blob_count, max_blob_count,
            "expected a full blob block (5+1 blobs across senders)"
        );
        assert_eq!(included_txs, 2, "expected one 5-blob tx and one 1-blob tx in the block");
    }
}
