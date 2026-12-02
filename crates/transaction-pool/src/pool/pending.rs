//! Pending transactions

use crate::{
    identifier::{SenderId, SenderMap, SenderMapEntry, SenderMapSortedValues, TransactionId},
    pool::{
        best::{
            BestAll, BestTransactions, BestTransactionsWithFees, ExtraEntry,
            IndependentTransactions, LiveTxReceiver, NotifierState,
        },
        size::SizeTracker,
    },
    Priority, SubPoolLimit, TransactionOrdering, ValidPoolTransaction,
};
use imbl::OrdMap;
use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::{
    cmp::Ordering,
    collections::{btree_map, BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, Ordering as AtomicOrdering},
        Arc, OnceLock,
    },
};
use tokio::sync::broadcast;

/// Threshold above which a sender's pending transactions spill from inline `SmallVec` storage to
/// a `BTreeMap` so insertion and removal remain `O(log n)` for accounts with many transactions.
const PENDING_SENDER_TREE_THRESHOLD: usize = 64;
/// Maximum number of per-sender `Vec` buffers retained in `PendingPool::vec_pool` for reuse
/// across mass promotions/demotions.
const MAX_RECYCLED_PENDING_VECS: usize = 2048;

/// Inline entry storing cached `nonce` beside `PendingTransaction` to avoid `Arc` dereferences
/// during per-sender binary search and range scans.
#[derive(Debug)]
struct PendingSenderEntry<T: TransactionOrdering> {
    nonce: u64,
    tx: PendingTransaction<T>,
}

impl<T: TransactionOrdering> Clone for PendingSenderEntry<T> {
    fn clone(&self) -> Self {
        Self { nonce: self.nonce, tx: self.tx.clone() }
    }
}

/// Pending transactions for a single sender, sorted by ascending nonce.
#[derive(Debug)]
enum PendingSenderTxs<T: TransactionOrdering> {
    Single(PendingSenderEntry<T>),
    Multi(Vec<PendingSenderEntry<T>>),
    Tree(BTreeMap<u64, PendingTransaction<T>>),
}

impl<T: TransactionOrdering> Clone for PendingSenderTxs<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Single(entry) => Self::Single(entry.clone()),
            Self::Multi(txs) => Self::Multi(txs.clone()),
            Self::Tree(map) => Self::Tree(map.clone()),
        }
    }
}

#[inline]
fn take_pending_vec<T: TransactionOrdering>(
    pool: &mut Vec<Vec<PendingSenderEntry<T>>>,
    min_cap: usize,
) -> Vec<PendingSenderEntry<T>> {
    if let Some(mut v) = pool.pop() {
        v.clear();
        if v.capacity() < min_cap {
            v.reserve(min_cap - v.len());
        }
        v
    } else {
        Vec::with_capacity(min_cap)
    }
}

#[inline]
fn recycle_pending_vec<T: TransactionOrdering>(
    pool: &mut Vec<Vec<PendingSenderEntry<T>>>,
    mut v: Vec<PendingSenderEntry<T>>,
) {
    let cap = v.capacity();
    if cap > 0 && cap <= PENDING_SENDER_TREE_THRESHOLD && pool.len() < MAX_RECYCLED_PENDING_VECS {
        v.clear();
        pool.push(v);
    }
}

impl<T: TransactionOrdering> PendingSenderTxs<T> {
    #[inline]
    const fn single(nonce: u64, tx: PendingTransaction<T>) -> Self {
        Self::Single(PendingSenderEntry { nonce, tx })
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::Multi(txs) => txs.len(),
            Self::Tree(map) => map.len(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Single(_) => false,
            Self::Multi(txs) => txs.is_empty(),
            Self::Tree(map) => map.is_empty(),
        }
    }

    #[inline]
    fn first(&self) -> Option<&PendingTransaction<T>> {
        match self {
            Self::Single(e) => Some(&e.tx),
            Self::Multi(txs) => txs.first().map(|e| &e.tx),
            Self::Tree(map) => map.values().next(),
        }
    }

    #[inline]
    fn last(&self) -> Option<&PendingTransaction<T>> {
        match self {
            Self::Single(e) => Some(&e.tx),
            Self::Multi(txs) => txs.last().map(|e| &e.tx),
            Self::Tree(map) => map.values().next_back(),
        }
    }

    #[inline]
    fn last_nonce(&self) -> u64 {
        match self {
            Self::Single(e) => e.nonce,
            Self::Multi(txs) => txs[txs.len() - 1].nonce,
            Self::Tree(map) => *map.keys().next_back().expect("non-empty pending sender"),
        }
    }

    #[inline]
    fn find_inline(txs: &[PendingSenderEntry<T>], nonce: u64) -> Result<usize, usize> {
        let len = txs.len();
        if len == 0 {
            return Err(0)
        }
        match nonce.cmp(&txs[len - 1].nonce) {
            Ordering::Greater => return Err(len),
            Ordering::Equal => return Ok(len - 1),
            Ordering::Less => {}
        }
        match nonce.cmp(&txs[0].nonce) {
            Ordering::Less => return Err(0),
            Ordering::Equal => return Ok(0),
            Ordering::Greater => {}
        }
        txs.binary_search_by_key(&nonce, |e| e.nonce)
    }

    #[inline]
    fn contains_nonce(&self, nonce: u64) -> bool {
        match self {
            Self::Single(e) => e.nonce == nonce,
            Self::Multi(txs) => Self::find_inline(txs, nonce).is_ok(),
            Self::Tree(map) => map.contains_key(&nonce),
        }
    }

    #[inline]
    fn get(&self, nonce: u64) -> Option<&PendingTransaction<T>> {
        match self {
            Self::Single(e) => (e.nonce == nonce).then_some(&e.tx),
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|i| &txs[i].tx),
            Self::Tree(map) => map.get(&nonce),
        }
    }

    #[inline]
    fn get_mut(&mut self, nonce: u64) -> Option<&mut PendingTransaction<T>> {
        match self {
            Self::Single(e) => (e.nonce == nonce).then_some(&mut e.tx),
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|i| &mut txs[i].tx),
            Self::Tree(map) => map.get_mut(&nonce),
        }
    }

    #[inline]
    fn push_back(
        &mut self,
        nonce: u64,
        tx: PendingTransaction<T>,
        vec_pool: &mut Vec<Vec<PendingSenderEntry<T>>>,
    ) {
        match self {
            Self::Single(_) => {
                let mut v = take_pending_vec(vec_pool, 8);
                if let Self::Single(first) = std::mem::replace(self, Self::Multi(Vec::new())) {
                    v.push(first);
                }
                v.push(PendingSenderEntry { nonce, tx });
                *self = Self::Multi(v);
            }
            Self::Multi(txs) => {
                txs.push(PendingSenderEntry { nonce, tx });
                if txs.len() > PENDING_SENDER_TREE_THRESHOLD {
                    self.spill_to_tree(vec_pool);
                }
            }
            Self::Tree(map) => {
                map.insert(nonce, tx);
            }
        }
    }

    fn insert(
        &mut self,
        nonce: u64,
        tx: PendingTransaction<T>,
        vec_pool: &mut Vec<Vec<PendingSenderEntry<T>>>,
    ) {
        match self {
            Self::Single(e) => match nonce.cmp(&e.nonce) {
                Ordering::Equal => e.tx = tx,
                Ordering::Greater => {
                    let mut v = take_pending_vec(vec_pool, 8);
                    if let Self::Single(first) = std::mem::replace(self, Self::Multi(Vec::new())) {
                        v.push(first);
                    }
                    v.push(PendingSenderEntry { nonce, tx });
                    *self = Self::Multi(v);
                }
                Ordering::Less => {
                    let mut v = take_pending_vec(vec_pool, 8);
                    v.push(PendingSenderEntry { nonce, tx });
                    if let Self::Single(second) = std::mem::replace(self, Self::Multi(Vec::new())) {
                        v.push(second);
                    }
                    *self = Self::Multi(v);
                }
            },
            Self::Multi(txs) => match Self::find_inline(txs, nonce) {
                Ok(idx) => {
                    txs[idx].tx = tx;
                }
                Err(idx) => {
                    txs.insert(idx, PendingSenderEntry { nonce, tx });
                    if txs.len() > PENDING_SENDER_TREE_THRESHOLD {
                        self.spill_to_tree(vec_pool);
                    }
                }
            },
            Self::Tree(map) => {
                map.insert(nonce, tx);
            }
        }
    }

    #[inline]
    fn remove(&mut self, nonce: u64) -> Option<PendingTransaction<T>> {
        match self {
            Self::Single(e) => {
                if e.nonce == nonce &&
                    let Self::Single(e) = std::mem::replace(self, Self::Multi(Vec::new()))
                {
                    return Some(e.tx)
                }
                None
            }
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|i| txs.remove(i).tx),
            Self::Tree(map) => map.remove(&nonce),
        }
    }

    #[inline]
    fn pop_last(&mut self) -> Option<PendingTransaction<T>> {
        match self {
            Self::Single(_) => {
                if let Self::Single(e) = std::mem::replace(self, Self::Multi(Vec::new())) {
                    return Some(e.tx)
                }
                None
            }
            Self::Multi(txs) => txs.pop().map(|e| e.tx),
            Self::Tree(map) => map.pop_last().map(|(_, tx)| tx),
        }
    }

    fn spill_to_tree(&mut self, vec_pool: &mut Vec<Vec<PendingSenderEntry<T>>>) {
        if let Self::Multi(txs) = self {
            let map = txs.drain(..).map(|entry| (entry.nonce, entry.tx)).collect();
            recycle_pending_vec(vec_pool, std::mem::take(txs));
            *self = Self::Tree(map);
        }
    }

    fn iter_entries(&self) -> PendingSenderEntriesIter<'_, T> {
        match self {
            Self::Single(e) => PendingSenderEntriesIter::Inline(std::slice::from_ref(e).iter()),
            Self::Multi(txs) => PendingSenderEntriesIter::Inline(txs.iter()),
            Self::Tree(map) => PendingSenderEntriesIter::Tree(map.iter()),
        }
    }
}

enum PendingSenderEntriesIter<'a, T: TransactionOrdering> {
    Empty,
    Inline(std::slice::Iter<'a, PendingSenderEntry<T>>),
    Tree(btree_map::Iter<'a, u64, PendingTransaction<T>>),
}

impl<'a, T: TransactionOrdering> Iterator for PendingSenderEntriesIter<'a, T> {
    type Item = (u64, &'a PendingTransaction<T>);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Inline(iter) => iter.next().map(|e| (e.nonce, &e.tx)),
            Self::Tree(iter) => iter.next().map(|(&n, tx)| (n, tx)),
        }
    }
}

struct PendingAllIter<'a, T: TransactionOrdering> {
    senders: SenderMapSortedValues<'a, PendingSenderTxs<T>>,
    current: PendingSenderEntriesIter<'a, T>,
    remaining: usize,
}

impl<'a, T: TransactionOrdering> Iterator for PendingAllIter<'a, T> {
    type Item = Arc<ValidPoolTransaction<T::Transaction>>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((_, tx)) = self.current.next() {
                self.remaining -= 1;
                return Some(Arc::clone(&tx.transaction))
            }
            self.current = self.senders.next()?.iter_entries();
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<T: TransactionOrdering> ExactSizeIterator for PendingAllIter<'_, T> {
    #[inline]
    fn len(&self) -> usize {
        self.remaining
    }
}

/// Independent transaction entry in [`BestSnapshot`] with inline `sender` and descendant slice.
#[derive(Debug)]
pub(crate) struct FlatIndependentNode<T: TransactionOrdering> {
    pub(crate) tx: PendingTransaction<T>,
    pub(crate) sender: SenderId,
    pub(crate) desc_start: u32,
    pub(crate) desc_end: u32,
}

/// Descendant transaction entry in [`BestSnapshot`] with inline `sender`.
#[derive(Debug)]
pub(crate) struct FlatDescNode<T: TransactionOrdering> {
    pub(crate) tx: PendingTransaction<T>,
    pub(crate) sender: SenderId,
}

/// Contiguous read-only snapshot of the pending pool's independent transactions (in ascending
/// priority order) and their consecutive per-sender descendant chains, allowing `BestTransactions`
/// to iterate without `imbl::OrdSet` tree traversal or per-tx `imbl::OrdMap` lookups.
#[derive(Debug)]
pub(crate) struct BestSnapshot<T: TransactionOrdering> {
    /// Top highest-priority independent transactions sorted in ascending priority order (popped
    /// from the back), paired with the `[start..end)` range of their consecutive descendants in
    /// `descendants`. When `has_tail` is false, this holds all independent transactions.
    pub(crate) independent: Arc<Vec<FlatIndependentNode<T>>>,
    /// Remaining lower-priority independent transactions when `independent` was partially
    /// selected, sorted lazily into `tail_sorted` only if an iterator exhausts `independent`.
    tail_unsorted: Mutex<Vec<FlatIndependentNode<T>>>,
    /// Lazily sorted tail corresponding to `tail_unsorted`, shared lock-free across readers.
    tail_sorted: OnceLock<Arc<Vec<FlatIndependentNode<T>>>>,
    /// True when `tail_unsorted` / `tail_sorted` is non-empty.
    pub(crate) has_tail: bool,
    /// Number of transactions in the lazily sorted tail.
    pub(crate) tail_len: usize,
    /// Flat buffer of all non-independent consecutive pending transactions, grouped by sender in
    /// ascending nonce order.
    pub(crate) descendants: Vec<FlatDescNode<T>>,
    /// Rare non-consecutive transactions in the pending pool (e.g. stale lower-nonce gap), kept
    /// only so live-update mode and `flat_find` remain exact.
    pub(crate) extra_non_consecutive: Vec<PendingTransaction<T>>,
    /// Total number of pending transactions captured in this snapshot.
    pub(crate) total_len: usize,
}

impl<T: TransactionOrdering> BestSnapshot<T> {
    /// Returns the lazily sorted lower-priority tail of independent transactions.
    #[cold]
    #[inline(never)]
    pub(crate) fn sorted_tail(&self) -> &[FlatIndependentNode<T>] {
        if !self.has_tail {
            return &[]
        }
        self.tail_sorted
            .get_or_init(|| {
                let mut tail = std::mem::take(&mut *self.tail_unsorted.lock());
                tail.sort_unstable_by(|a, b| a.tx.cmp(&b.tx));
                Arc::new(tail)
            })
            .as_slice()
    }

    /// Returns a cheap `Arc` handle to the lazily sorted lower-priority tail.
    #[cold]
    #[inline(never)]
    pub(crate) fn sorted_tail_arc(&self) -> Arc<Vec<FlatIndependentNode<T>>> {
        Arc::clone(self.tail_sorted.get_or_init(|| {
            let mut tail = std::mem::take(&mut *self.tail_unsorted.lock());
            tail.sort_unstable_by(|a, b| a.tx.cmp(&b.tx));
            Arc::new(tail)
        }))
    }
}

/// Delta overlay on top of a [`BestSnapshot`] covering a bounded set of recently mutated senders.
///
/// Allows write-interleaved `best()` workloads to reuse the base snapshot without rebuilding or
/// maintaining persistent `imbl` trees on every mutation.
#[derive(Debug)]
pub(crate) struct DirtyOverlay<T: TransactionOrdering> {
    /// 512-bit Bloom filter over `override_senders` for fast negative checks when popping `snap`.
    pub(crate) bloom: [u64; 8],
    /// Senders whose entries in the base `BestSnapshot` are superseded (updated or removed).
    pub(crate) override_senders: FxHashSet<SenderId>,
    /// Small sorted runs of independent transactions of currently-present dirty senders,
    /// each sorted in ascending priority order (popped from the back). Keeping up to 6 runs
    /// avoids re-sorting all overlaid senders on every incremental `best()` call.
    pub(crate) runs: Vec<Vec<FlatIndependentNode<T>>>,
    /// Consecutive descendants of the dirty senders, grouped by sender in ascending nonce order.
    pub(crate) descendants: Vec<FlatDescNode<T>>,
    /// Rare non-consecutive transactions of dirty senders.
    pub(crate) extra_non_consecutive: Vec<PendingTransaction<T>>,
    /// Exact total number of pending transactions in the pool at this overlay's point in time.
    pub(crate) total_len: usize,
}

impl<T: TransactionOrdering> DirtyOverlay<T> {
    #[inline]
    pub(crate) fn contains_sender(&self, sender: SenderId) -> bool {
        let bit = (sender.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize;
        (self.bloom[bit >> 6] & (1u64 << (bit & 63)) != 0) &&
            self.override_senders.contains(&sender)
    }
}

#[derive(Debug)]
struct PendingReadCache<T: TransactionOrdering> {
    best_snapshot: Option<Arc<BestSnapshot<T>>>,
    dirty_overlay: Option<Arc<DirtyOverlay<T>>>,
    /// Senders mutated since `dirty_overlay` (or `best_snapshot` if `dirty_overlay` is `None`)
    /// was last built or updated.
    pending_dirty: FxHashSet<SenderId>,
    /// Upper bound on total overridden senders relative to `best_snapshot`.
    dirty_sender_count: usize,
    all_txs: Option<Vec<Arc<ValidPoolTransaction<T::Transaction>>>>,
}

impl<T: TransactionOrdering> Clone for PendingReadCache<T> {
    fn clone(&self) -> Self {
        Self {
            best_snapshot: self.best_snapshot.clone(),
            dirty_overlay: self.dirty_overlay.clone(),
            pending_dirty: self.pending_dirty.clone(),
            dirty_sender_count: self.dirty_sender_count,
            all_txs: self.all_txs.clone(),
        }
    }
}

/// A pool of validated and gapless transactions that are ready to be executed on the current state
/// and are waiting to be included in a block.
///
/// This pool distinguishes between `independent` transactions and pending transactions. A
/// transaction is `independent`, if it is in the pending pool, and it has the current on chain
/// nonce of the sender. Meaning `independent` transactions can be executed right away, other
/// pending transactions depend on at least one `independent` transaction.
///
/// Once an `independent` transaction was executed it *unlocks* the next nonce, if this transaction
/// is also pending, then this will be moved to the `independent` queue.
#[derive(Debug)]
pub struct PendingPool<T: TransactionOrdering> {
    /// How to order transactions.
    ordering: T,
    /// Keeps track of transactions inserted in the pool.
    ///
    /// This way we can determine when transactions were submitted to the pool.
    submission_id: u64,
    /// _All_ transactions currently inside the pool grouped by sender, each sorted by ascending
    /// nonce. `first()` is the sender's independent tx; `last()` is its highest-nonce tx.
    by_sender: SenderMap<PendingSenderTxs<T>>,
    /// Total number of transactions currently inside `by_sender`.
    len: usize,
    /// The values of `highest_nonces`, ordered from worst to best.
    ///
    /// This is the order in which [`Self::remove_to_limit`] removes transactions. `None` means
    /// that it is not built. [`Self::remove_to_limit`] builds it and every later change of
    /// `highest_nonces` updates it. A fee update that rebuilds the pool drops it, and so does
    /// [`Self::clear_highest_nonces_by_priority`]. A pool that stays within its limit never
    /// builds it.
    highest_nonces_by_priority: Option<HighestNoncesByPriority<T>>,
    /// Lazy read-only caches (`BestSnapshot`, bounded `DirtyOverlay`, and flat `all_txs` list).
    read_cache: RwLock<Option<PendingReadCache<T>>>,
    /// Lazy caches solely for the public `by_id(&self)` and `independent_transactions(&self)`
    /// accessors; never populated by internal pool operations.
    by_id_cache: OnceLock<OrdMap<TransactionId, PendingTransaction<T>>>,
    independent_cache: OnceLock<FxHashMap<SenderId, PendingTransaction<T>>>,
    /// When `Some((base_fee, cutoff_submission_id))`, a base-fee increase already purged
    /// underpriced transactions via `AllTransactions`, and recomputing priorities for transactions
    /// with `submission_id < cutoff_submission_id` is deferred until needed. Transactions added
    /// afterwards have `submission_id >= cutoff_submission_id` and already hold their exact
    /// priority, so subsequent base-fee decreases never need to flush eagerly. While `Some`,
    /// `highest_nonces_by_priority` is `None`.
    dirty_priority: Option<(u64, u64)>,
    /// Keeps track of the size of this pool.
    ///
    /// See also [`reth_primitives_traits::InMemorySize::size`].
    size_of: SizeTracker,
    /// Bounded freelist of recycled per-sender `Vec` buffers to avoid malloc/free churn on mass
    /// promotions and demotions.
    vec_pool: Vec<Vec<PendingSenderEntry<T>>>,
    /// Used to broadcast new transactions that have been added to the `PendingPool` to existing
    /// `static_files` of this pool.
    new_transaction_notifier: broadcast::Sender<PendingTransaction<T>>,
    /// Shared monotonic send counter and live `BestTransactions` receiver count, allowing both
    /// `has_live_receivers()` and `BestTransactions::next()` to avoid locking tokio's broadcast
    /// channel mutex on the common path.
    notifier_state: Arc<NotifierState>,
    /// Set once `new_transaction_receiver()` has been called externally so `has_live_receivers()`
    /// falls back to `broadcast::Sender::receiver_count()`.
    has_external_receivers: AtomicBool,
}

impl<T: TransactionOrdering + Clone> Clone for PendingPool<T> {
    fn clone(&self) -> Self {
        Self {
            ordering: self.ordering.clone(),
            submission_id: self.submission_id,
            by_sender: self.by_sender.clone(),
            len: self.len,
            highest_nonces_by_priority: self.highest_nonces_by_priority.clone(),
            read_cache: RwLock::new(self.read_cache.read().clone()),
            by_id_cache: OnceLock::new(),
            independent_cache: OnceLock::new(),
            dirty_priority: self.dirty_priority,
            size_of: self.size_of,
            vec_pool: Vec::new(),
            new_transaction_notifier: self.new_transaction_notifier.clone(),
            notifier_state: Arc::clone(&self.notifier_state),
            has_external_receivers: AtomicBool::new(
                self.has_external_receivers.load(AtomicOrdering::Acquire),
            ),
        }
    }
}

// === impl PendingPool ===

impl<T: TransactionOrdering> PendingPool<T> {
    /// Create a new pending pool instance.
    pub fn new(ordering: T) -> Self {
        Self::with_buffer(ordering, 200)
    }

    /// Create a new pool instance with the given buffer capacity.
    pub fn with_buffer(ordering: T, buffer_capacity: usize) -> Self {
        let (new_transaction_notifier, _) = broadcast::channel(buffer_capacity);
        Self {
            ordering,
            submission_id: 0,
            by_sender: Default::default(),
            len: 0,
            read_cache: RwLock::new(None),
            by_id_cache: OnceLock::new(),
            independent_cache: OnceLock::new(),
            dirty_priority: None,
            highest_nonces_by_priority: Default::default(),
            size_of: Default::default(),
            vec_pool: Vec::new(),
            new_transaction_notifier,
            notifier_state: Arc::new(NotifierState::default()),
            has_external_receivers: AtomicBool::new(false),
        }
    }

    #[inline]
    fn overlay_rebuild_threshold(sender_count: usize) -> usize {
        (sender_count / 2).clamp(256, 2048)
    }

    /// Records a mutation to `sender`, keeping an existing `BestSnapshot` alive via a bounded
    /// `DirtyOverlay` while invalidating `all_txs`.
    #[inline]
    fn mark_sender_dirty(&mut self, sender: SenderId) {
        if self.read_cache.get_mut().is_some() ||
            self.by_id_cache.get().is_some() ||
            self.independent_cache.get().is_some()
        {
            self.mark_sender_dirty_slow(sender);
        }
    }

    #[cold]
    #[inline(never)]
    fn mark_sender_dirty_slow(&mut self, sender: SenderId) {
        let mut drop_cache = false;
        if let Some(cache) = self.read_cache.get_mut() {
            cache.all_txs = None;
            if cache.best_snapshot.is_some() {
                if cache.pending_dirty.insert(sender) {
                    cache.dirty_sender_count += 1;
                }
                if cache.dirty_sender_count > Self::overlay_rebuild_threshold(self.by_sender.len())
                {
                    drop_cache = true;
                }
            } else {
                drop_cache = true;
            }
        }
        if drop_cache {
            *self.read_cache.get_mut() = None;
        }
        if self.by_id_cache.get().is_some() {
            self.by_id_cache = OnceLock::new();
        }
        if self.independent_cache.get().is_some() {
            self.independent_cache = OnceLock::new();
        }
    }

    #[inline]
    fn invalidate_all_caches(&mut self) {
        if self.read_cache.get_mut().is_some() ||
            self.by_id_cache.get().is_some() ||
            self.independent_cache.get().is_some()
        {
            self.invalidate_all_caches_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn invalidate_all_caches_slow(&mut self) {
        *self.read_cache.get_mut() = None;
        if self.by_id_cache.get().is_some() {
            self.by_id_cache = OnceLock::new();
        }
        if self.independent_cache.get().is_some() {
            self.independent_cache = OnceLock::new();
        }
    }

    /// Eagerly drops `read_cache` before a large batch of mutations when the batch is large
    /// enough to exceed the overlay rebuild threshold anyway, avoiding per-sender `FxHashSet`
    /// insertions into `pending_dirty`.
    #[inline]
    pub(crate) fn invalidate_caches_for_bulk_update(&mut self, update_count: usize) {
        if update_count > Self::overlay_rebuild_threshold(self.by_sender.len()) {
            self.invalidate_all_caches();
        }
    }

    /// Builds a fresh flat `BestSnapshot` in a single pass over `by_sender`.
    #[inline(never)]
    fn build_best_snapshot(&self) -> Arc<BestSnapshot<T>> {
        let sender_count = self.by_sender.len();
        let desc_cap = self.len.saturating_sub(sender_count);
        let mut independent = Vec::with_capacity(sender_count);
        let mut descendants = Vec::with_capacity(desc_cap);
        let mut extra_non_consecutive = Vec::new();
        if let Some((bf, cutoff)) = self.dirty_priority {
            let clone_tx = |tx: &PendingTransaction<T>| -> PendingTransaction<T> {
                if tx.submission_id < cutoff {
                    PendingTransaction {
                        submission_id: tx.submission_id,
                        priority: self.ordering.priority(&tx.transaction.transaction, bf),
                        transaction: Arc::clone(&tx.transaction),
                    }
                } else {
                    tx.clone()
                }
            };
            for (&sender, sender_txs) in &self.by_sender {
                match sender_txs {
                    PendingSenderTxs::Single(entry) => {
                        independent.push(FlatIndependentNode {
                            tx: clone_tx(&entry.tx),
                            sender,
                            desc_start: 0,
                            desc_end: 0,
                        });
                    }
                    PendingSenderTxs::Multi(txs) => {
                        let Some((first, rest)) = txs.split_first() else { continue };
                        let start = descendants.len() as u32;
                        let mut expected_nonce = first.nonce.checked_add(1);
                        for entry in rest {
                            if expected_nonce == Some(entry.nonce) {
                                descendants.push(FlatDescNode { tx: clone_tx(&entry.tx), sender });
                                expected_nonce = entry.nonce.checked_add(1);
                            } else {
                                extra_non_consecutive.push(clone_tx(&entry.tx));
                            }
                        }
                        let end = descendants.len() as u32;
                        independent.push(FlatIndependentNode {
                            tx: clone_tx(&first.tx),
                            sender,
                            desc_start: start,
                            desc_end: end,
                        });
                    }
                    PendingSenderTxs::Tree(map) => {
                        let mut iter = map.iter();
                        let Some((&first_nonce, first_tx)) = iter.next() else { continue };
                        let start = descendants.len() as u32;
                        let mut expected_nonce = first_nonce.checked_add(1);
                        for (&nonce, tx) in iter {
                            if expected_nonce == Some(nonce) {
                                descendants.push(FlatDescNode { tx: clone_tx(tx), sender });
                                expected_nonce = nonce.checked_add(1);
                            } else {
                                extra_non_consecutive.push(clone_tx(tx));
                            }
                        }
                        let end = descendants.len() as u32;
                        independent.push(FlatIndependentNode {
                            tx: clone_tx(first_tx),
                            sender,
                            desc_start: start,
                            desc_end: end,
                        });
                    }
                }
            }
        } else {
            for (&sender, sender_txs) in &self.by_sender {
                match sender_txs {
                    PendingSenderTxs::Single(entry) => {
                        independent.push(FlatIndependentNode {
                            tx: entry.tx.clone(),
                            sender,
                            desc_start: 0,
                            desc_end: 0,
                        });
                    }
                    PendingSenderTxs::Multi(txs) => {
                        let Some((first, rest)) = txs.split_first() else { continue };
                        let start = descendants.len() as u32;
                        let mut expected_nonce = first.nonce.checked_add(1);
                        for entry in rest {
                            if expected_nonce == Some(entry.nonce) {
                                descendants.push(FlatDescNode { tx: entry.tx.clone(), sender });
                                expected_nonce = entry.nonce.checked_add(1);
                            } else {
                                extra_non_consecutive.push(entry.tx.clone());
                            }
                        }
                        let end = descendants.len() as u32;
                        independent.push(FlatIndependentNode {
                            tx: first.tx.clone(),
                            sender,
                            desc_start: start,
                            desc_end: end,
                        });
                    }
                    PendingSenderTxs::Tree(map) => {
                        let mut iter = map.iter();
                        let Some((&first_nonce, first_tx)) = iter.next() else { continue };
                        let start = descendants.len() as u32;
                        let mut expected_nonce = first_nonce.checked_add(1);
                        for (&nonce, tx) in iter {
                            if expected_nonce == Some(nonce) {
                                descendants.push(FlatDescNode { tx: tx.clone(), sender });
                                expected_nonce = nonce.checked_add(1);
                            } else {
                                extra_non_consecutive.push(tx.clone());
                            }
                        }
                        let end = descendants.len() as u32;
                        independent.push(FlatIndependentNode {
                            tx: first_tx.clone(),
                            sender,
                            desc_start: start,
                            desc_end: end,
                        });
                    }
                }
            }
        }

        const LAZY_TOP_K: usize = 384;
        const LAZY_SPLIT_THRESHOLD: usize = 768;
        if independent.len() > LAZY_SPLIT_THRESHOLD {
            let split = independent.len() - LAZY_TOP_K;
            independent.select_nth_unstable_by(split, |a, b| a.tx.cmp(&b.tx));
            let mut top = independent.split_off(split);
            top.sort_unstable_by(|a, b| a.tx.cmp(&b.tx));
            let tail_len = independent.len();
            Arc::new(BestSnapshot {
                independent: Arc::new(top),
                tail_unsorted: Mutex::new(independent),
                tail_sorted: OnceLock::new(),
                has_tail: true,
                tail_len,
                descendants,
                extra_non_consecutive,
                total_len: self.len,
            })
        } else {
            independent.sort_unstable_by(|a, b| a.tx.cmp(&b.tx));
            Arc::new(BestSnapshot {
                independent: Arc::new(independent),
                tail_unsorted: Mutex::new(Vec::new()),
                tail_sorted: OnceLock::new(),
                has_tail: false,
                tail_len: 0,
                descendants,
                extra_non_consecutive,
                total_len: self.len,
            })
        }
    }

    /// Appends the current pending transactions of `senders` into `ov` as a new sorted run,
    /// compacting runs only when more than 6 runs accumulate.
    fn append_senders_to_overlay(&self, ov: &mut DirtyOverlay<T>, senders: &FxHashSet<SenderId>) {
        let dirty_prio = self.dirty_priority;
        let clone_tx = |tx: &PendingTransaction<T>| -> PendingTransaction<T> {
            match dirty_prio {
                Some((bf, cutoff)) if tx.submission_id < cutoff => PendingTransaction {
                    submission_id: tx.submission_id,
                    priority: self.ordering.priority(&tx.transaction.transaction, bf),
                    transaction: Arc::clone(&tx.transaction),
                },
                _ => tx.clone(),
            }
        };

        let mut new_run = Vec::with_capacity(senders.len());
        for &sender in senders {
            let bit = (sender.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 55) as usize;
            ov.bloom[bit >> 6] |= 1u64 << (bit & 63);
            ov.override_senders.insert(sender);
            let Some(sender_txs) = self.by_sender.get(&sender) else { continue };
            let mut iter = sender_txs.iter_entries();
            let Some((first_nonce, first_tx)) = iter.next() else { continue };
            let start = ov.descendants.len() as u32;
            let mut expected_nonce = first_nonce.checked_add(1);
            for (nonce, tx) in iter {
                if expected_nonce == Some(nonce) {
                    ov.descendants.push(FlatDescNode { tx: clone_tx(tx), sender });
                    expected_nonce = nonce.checked_add(1);
                } else {
                    ov.extra_non_consecutive.push(clone_tx(tx));
                }
            }
            let end = ov.descendants.len() as u32;
            new_run.push(FlatIndependentNode {
                tx: clone_tx(first_tx),
                sender,
                desc_start: start,
                desc_end: end,
            });
        }

        if !new_run.is_empty() {
            new_run.sort_unstable_by(|a, b| a.tx.cmp(&b.tx));
            ov.runs.push(new_run);
            if ov.runs.len() > 6 {
                let total: usize = ov.runs.iter().map(Vec::len).sum();
                let mut merged = Vec::with_capacity(total);
                for mut run in ov.runs.drain(..) {
                    merged.append(&mut run);
                }
                merged.sort_unstable_by(|a, b| a.tx.cmp(&b.tx));
                ov.runs.push(merged);
            }
        }
        ov.total_len = self.len;
    }

    /// Builds a fresh `DirtyOverlay` covering `dirty_senders`.
    fn build_dirty_overlay(&self, dirty_senders: &FxHashSet<SenderId>) -> Arc<DirtyOverlay<T>> {
        let mut ov = DirtyOverlay {
            bloom: [0u64; 8],
            override_senders: FxHashSet::with_capacity_and_hasher(
                dirty_senders.len(),
                Default::default(),
            ),
            runs: Vec::with_capacity(6),
            descendants: Vec::new(),
            extra_non_consecutive: Vec::new(),
            total_len: self.len,
        };
        self.append_senders_to_overlay(&mut ov, dirty_senders);
        Arc::new(ov)
    }

    /// Builds the `IndependentTransactions` queue and `BestAll` backing storage using a flat
    /// `BestSnapshot` plus an optional bounded `DirtyOverlay` for write-interleaved workloads.
    fn make_best_parts(
        &self,
        extra: Vec<ExtraEntry<T>>,
        extra_unlocked_total: usize,
    ) -> (IndependentTransactions<T>, BestAll<T>) {
        let require_clean = extra_unlocked_total > 0;
        {
            let guard = self.read_cache.read();
            if let Some(cache) = guard.as_ref() &&
                cache.pending_dirty.is_empty() &&
                let Some(snap) = cache.best_snapshot.as_ref()
            {
                if cache.dirty_overlay.is_none() {
                    let total_len = snap.total_len;
                    return (
                        IndependentTransactions::from_flat(Arc::clone(snap), None, extra),
                        BestAll::FlatOnly { total_len: total_len + extra_unlocked_total },
                    )
                }
                if !require_clean && let Some(ov) = cache.dirty_overlay.as_ref() {
                    let total_len = ov.total_len;
                    return (
                        IndependentTransactions::from_flat(
                            Arc::clone(snap),
                            Some(Arc::clone(ov)),
                            extra,
                        ),
                        BestAll::FlatOnly { total_len: total_len + extra_unlocked_total },
                    )
                }
            }
        }

        let mut guard = self.read_cache.write();
        let cache = guard.get_or_insert_with(|| PendingReadCache {
            best_snapshot: None,
            dirty_overlay: None,
            pending_dirty: FxHashSet::default(),
            dirty_sender_count: 0,
            all_txs: None,
        });

        let has_any_dirty = !cache.pending_dirty.is_empty() || cache.dirty_overlay.is_some();
        let desc_too_large =
            cache.dirty_overlay.as_ref().is_some_and(|ov| ov.descendants.len() > 8192);
        let needs_rebuild = cache.best_snapshot.is_none() ||
            (require_clean && has_any_dirty) ||
            desc_too_large ||
            cache.dirty_sender_count > Self::overlay_rebuild_threshold(self.by_sender.len());

        if needs_rebuild {
            let snap = self.build_best_snapshot();
            let total_len = snap.total_len;
            cache.best_snapshot = Some(Arc::clone(&snap));
            cache.dirty_overlay = None;
            cache.pending_dirty.clear();
            cache.dirty_sender_count = 0;
            return (
                IndependentTransactions::from_flat(snap, None, extra),
                BestAll::FlatOnly { total_len: total_len + extra_unlocked_total },
            )
        }

        let snap = Arc::clone(cache.best_snapshot.as_ref().expect("snapshot present"));
        if cache.pending_dirty.is_empty() {
            if let Some(ov) = cache.dirty_overlay.as_ref() {
                let total_len = ov.total_len;
                return (
                    IndependentTransactions::from_flat(snap, Some(Arc::clone(ov)), extra),
                    BestAll::FlatOnly { total_len: total_len + extra_unlocked_total },
                )
            }
            let total_len = snap.total_len;
            return (
                IndependentTransactions::from_flat(snap, None, extra),
                BestAll::FlatOnly { total_len: total_len + extra_unlocked_total },
            )
        }

        let ov_arc = if let Some(existing_arc) = cache.dirty_overlay.as_mut() {
            if let Some(ov) = Arc::get_mut(existing_arc) {
                // Update the unshared overlay in place: remove any previously overlaid entries
                // for senders that were mutated again, then append only `pending_dirty`.
                let pending = &cache.pending_dirty;
                if pending.iter().any(|s| ov.override_senders.contains(s)) {
                    for run in &mut ov.runs {
                        run.retain(|n| !pending.contains(&n.sender));
                    }
                    ov.runs.retain(|r| !r.is_empty());
                    if !ov.extra_non_consecutive.is_empty() {
                        ov.extra_non_consecutive
                            .retain(|tx| !pending.contains(&tx.transaction.sender_id()));
                    }
                }
                self.append_senders_to_overlay(ov, pending);
                cache.pending_dirty.clear();
                cache.dirty_sender_count = ov.override_senders.len();
                Arc::clone(existing_arc)
            } else {
                // Existing overlay is still shared by a live iterator; build a fresh union.
                let mut combined = existing_arc.override_senders.clone();
                combined.extend(cache.pending_dirty.iter().copied());
                let ov = self.build_dirty_overlay(&combined);
                cache.dirty_sender_count = ov.override_senders.len();
                cache.pending_dirty.clear();
                *existing_arc = Arc::clone(&ov);
                ov
            }
        } else {
            let ov = self.build_dirty_overlay(&cache.pending_dirty);
            cache.dirty_sender_count = ov.override_senders.len();
            cache.pending_dirty.clear();
            cache.dirty_overlay = Some(Arc::clone(&ov));
            ov
        };
        let total_len = ov_arc.total_len;
        (
            IndependentTransactions::from_flat(snap, Some(ov_arc), extra),
            BestAll::FlatOnly { total_len: total_len + extra_unlocked_total },
        )
    }

    #[inline]
    fn subscribe_live_receiver(&self) -> LiveTxReceiver<T> {
        self.notifier_state.active_receivers.fetch_add(1, AtomicOrdering::AcqRel);
        let seq = self.notifier_state.seq.load(AtomicOrdering::Acquire);
        LiveTxReceiver::new(
            self.new_transaction_notifier.subscribe(),
            Some((Arc::clone(&self.notifier_state), seq)),
        )
    }

    /// Returns an iterator over all transactions that are _currently_ ready.
    ///
    /// 1. The iterator _always_ returns transactions in order: it never returns a transaction with
    ///    an unsatisfied dependency and only returns them if dependency transaction were yielded
    ///    previously. In other words: the nonces of transactions with the same sender will _always_
    ///    increase by exactly 1.
    ///
    /// The order of transactions which satisfy (1.) is determined by their computed priority: a
    /// transaction with a higher priority is returned before a transaction with a lower priority.
    ///
    /// If two transactions have the same priority score, then the transactions which spent more
    /// time in pool (were added earlier) are returned first.
    ///
    /// NOTE: while this iterator returns transaction that pool considers valid at this point, they
    /// could potentially become invalid at point of execution. Therefore, this iterator
    /// provides a way to mark transactions that the consumer of this iterator considers invalid. In
    /// which case the transaction's subgraph is also automatically marked invalid, See (1.).
    /// Invalid transactions are skipped.
    pub fn best(&self) -> BestTransactions<T> {
        let (independent, all) = self.make_best_parts(Vec::new(), 0);
        let has_extra_non_consecutive = independent.has_extra_non_consecutive();
        BestTransactions {
            all,
            unlocked: FxHashMap::default(),
            independent,
            invalid: Default::default(),
            invalid_bloom: [0; 8],
            popped: Vec::new(),
            skipped_desc_ranges: Vec::new(),
            popped_count: 0,
            has_extra_non_consecutive,
            received_live_update: false,
            dedup_unlocked: false,
            new_transaction_receiver: Some(self.subscribe_live_receiver()),
            last_priority: None,
            skip_blobs: false,
            allow_updates_out_of_order: false,
        }
    }

    /// Same as `best` but only returns transactions that satisfy the given basefee and blobfee.
    pub(crate) fn best_with_basefee_and_blobfee(
        &self,
        base_fee: u64,
        base_fee_per_blob_gas: u64,
    ) -> BestTransactionsWithFees<T> {
        BestTransactionsWithFees { best: self.best(), base_fee, base_fee_per_blob_gas }
    }

    /// Same as `best` but also includes the given unlocked transactions.
    ///
    /// This mimics the [`Self::add_transaction`] method, but does not insert the transactions into
    /// pool but only into the returned iterator.
    ///
    /// Note: this does not insert the unlocked transactions into the pool.
    ///
    /// # Panics
    ///
    /// if the transaction is already included
    pub(crate) fn best_with_unlocked_and_attributes(
        &self,
        unlocked: Vec<Arc<ValidPoolTransaction<T::Transaction>>>,
        base_fee: u64,
        base_fee_per_blob_gas: u64,
    ) -> BestTransactionsWithFees<T> {
        if unlocked.is_empty() {
            return self.best_with_basefee_and_blobfee(base_fee, base_fee_per_blob_gas)
        }
        let unlocked_total = unlocked.len();
        // Check if `unlocked` is either strictly sorted by TransactionId, or consists of two
        // strictly sorted halves with disjoint sender types (non-blob basefee txs followed by
        // blob txs, which cannot share a sender due to TxTypeConflict). In both cases every
        // sender's unlocked transactions appear contiguously in ascending nonce order.
        let mut drop_idx: Option<usize> = None;
        let mut is_grouped = true;
        for (i, w) in unlocked.windows(2).enumerate() {
            if w[0].id() >= w[1].id() {
                if drop_idx.is_none() {
                    drop_idx = Some(i + 1);
                } else {
                    is_grouped = false;
                    break
                }
            }
        }
        if is_grouped && let Some(split) = drop_idx {
            let first_blob = unlocked[0].is_eip4844();
            is_grouped = unlocked[..split].iter().all(|tx| tx.is_eip4844() == first_blob) &&
                unlocked[split..].iter().all(|tx| tx.is_eip4844() != first_blob);
        }
        let is_sorted = is_grouped;
        let mut extra_independent = Vec::with_capacity(unlocked_total);
        let mut unlocked_map = if is_sorted {
            FxHashMap::default()
        } else {
            FxHashMap::with_capacity_and_hasher(unlocked_total, Default::default())
        };
        let mut prev_id: Option<TransactionId> = None;
        let mut cached_sender: Option<(SenderId, Option<&PendingSenderTxs<T>>)> = None;

        for (submission_id, tx) in (self.submission_id + 1..).zip(unlocked) {
            debug_assert!(!self.contains(tx.id()), "transaction already included");
            let priority = self.ordering.priority(&tx.transaction, base_fee);
            let tx_id = *tx.id();
            let transaction = PendingTransaction { submission_id, transaction: tx, priority };
            let sender_txs = match cached_sender {
                Some((s, entry)) if s == tx_id.sender => entry,
                _ => {
                    let entry = self.by_sender.get(&tx_id.sender);
                    cached_sender = Some((tx_id.sender, entry));
                    entry
                }
            };
            if is_sorted {
                let has_ancestor = tx_id.unchecked_ancestor().is_some_and(|anc| {
                    prev_id == Some(anc) || sender_txs.is_some_and(|s| s.contains_nonce(anc.nonce))
                });
                prev_id = Some(tx_id);
                if has_ancestor {
                    unlocked_map.insert(tx_id, transaction);
                } else {
                    extra_independent.push(ExtraEntry::plain(transaction));
                }
            } else {
                let has_ancestor = tx_id.unchecked_ancestor().is_some_and(|anc| {
                    unlocked_map.contains_key(&anc) ||
                        sender_txs.is_some_and(|s| s.contains_nonce(anc.nonce))
                });
                if !has_ancestor {
                    extra_independent.push(ExtraEntry::plain(transaction.clone()));
                }
                unlocked_map.insert(tx_id, transaction);
            }
        }

        let (independent, all) = self.make_best_parts(extra_independent, unlocked_total);
        let has_extra_non_consecutive = independent.has_extra_non_consecutive();
        let best = BestTransactions {
            all,
            unlocked: unlocked_map,
            independent,
            invalid: Default::default(),
            invalid_bloom: [0; 8],
            popped: Vec::new(),
            skipped_desc_ranges: Vec::new(),
            popped_count: 0,
            has_extra_non_consecutive,
            received_live_update: false,
            dedup_unlocked: !is_sorted,
            new_transaction_receiver: Some(self.subscribe_live_receiver()),
            last_priority: None,
            skip_blobs: false,
            allow_updates_out_of_order: false,
        };

        BestTransactionsWithFees { best, base_fee, base_fee_per_blob_gas }
    }

    /// Returns an iterator over all transactions in the pool in ascending `TransactionId` order.
    pub(crate) fn all(
        &self,
    ) -> impl ExactSizeIterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        PendingAllIter {
            senders: self.by_sender.sorted_values(),
            current: PendingSenderEntriesIter::Empty,
            remaining: self.len,
        }
    }

    /// Returns a cloned `Vec` of all transactions in `by_id` order, using a lazy flat cache on
    /// repeated reads without intervening mutations.
    pub(crate) fn all_vec(&self) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        if let Some(cached) = self.read_cache.read().as_ref().and_then(|c| c.all_txs.as_ref()) {
            return cached.clone()
        }
        let mut guard = self.read_cache.write();
        let cache = guard.get_or_insert_with(|| PendingReadCache {
            best_snapshot: None,
            dirty_overlay: None,
            pending_dirty: FxHashSet::default(),
            dirty_sender_count: 0,
            all_txs: None,
        });
        cache
            .all_txs
            .get_or_insert_with(|| {
                let mut out = Vec::with_capacity(self.len);
                self.by_sender.for_each_in_order_max(usize::MAX, |sender_txs| {
                    match sender_txs {
                        PendingSenderTxs::Single(e) => out.push(Arc::clone(&e.tx.transaction)),
                        PendingSenderTxs::Multi(txs) => {
                            for e in txs {
                                out.push(Arc::clone(&e.tx.transaction));
                            }
                        }
                        PendingSenderTxs::Tree(map) => {
                            for tx in map.values() {
                                out.push(Arc::clone(&tx.transaction));
                            }
                        }
                    }
                    true
                });
                out
            })
            .clone()
    }

    /// Returns up to the first `max` transactions in ascending `TransactionId` order.
    pub(crate) fn all_max(&self, max: usize) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        if max == 0 || self.len == 0 {
            return Vec::new()
        }
        if let Some(cached) = self.read_cache.read().as_ref().and_then(|c| c.all_txs.as_ref()) {
            return cached[..max.min(cached.len())].to_vec()
        }
        if max >= self.len {
            return self.all_vec()
        }
        let mut out = Vec::with_capacity(max);
        self.by_sender.for_each_in_order_max(max, |sender_txs| {
            match sender_txs {
                PendingSenderTxs::Single(e) => {
                    out.push(Arc::clone(&e.tx.transaction));
                    return out.len() < max
                }
                PendingSenderTxs::Multi(txs) => {
                    for e in txs {
                        out.push(Arc::clone(&e.tx.transaction));
                        if out.len() == max {
                            return false
                        }
                    }
                }
                PendingSenderTxs::Tree(map) => {
                    for tx in map.values() {
                        out.push(Arc::clone(&tx.transaction));
                        if out.len() == max {
                            return false
                        }
                    }
                }
            }
            true
        });
        out
    }

    /// Updates the pool with the new blob fee. Removes
    /// from the subpool all transactions and their dependents that no longer satisfy the given
    /// blob fee (`tx.max_blob_fee < blob_fee`).
    ///
    /// Note: the transactions are not returned in a particular order.
    ///
    /// # Returns
    ///
    /// Removed transactions that no longer satisfy the blob fee.
    pub(crate) fn update_blob_fee(
        &mut self,
        blob_fee: u128,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        let mut removed = Vec::new();
        let len = &mut self.len;
        let size_of = &mut self.size_of;
        let vec_pool = &mut self.vec_pool;

        self.by_sender.retain(|_, sender_txs| match sender_txs {
            PendingSenderTxs::Single(entry) => {
                if entry.tx.transaction.is_eip4844() &&
                    entry.tx.transaction.max_fee_per_blob_gas() < Some(blob_fee)
                {
                    *len -= 1;
                    *size_of -= entry.tx.transaction.size();
                    removed.push(Arc::clone(&entry.tx.transaction));
                    return false
                }
                true
            }
            PendingSenderTxs::Multi(txs) => {
                let mut cut = None;
                for (i, entry) in txs.iter().enumerate() {
                    if entry.tx.transaction.is_eip4844() &&
                        entry.tx.transaction.max_fee_per_blob_gas() < Some(blob_fee)
                    {
                        cut = Some(i);
                        break
                    }
                }
                if let Some(cut) = cut {
                    for entry in txs.drain(cut..) {
                        *len -= 1;
                        *size_of -= entry.tx.transaction.size();
                        removed.push(entry.tx.transaction);
                    }
                }
                if txs.is_empty() {
                    recycle_pending_vec(vec_pool, std::mem::take(txs));
                    false
                } else {
                    true
                }
            }
            PendingSenderTxs::Tree(map) => {
                let mut cut_nonce = None;
                for (&nonce, tx) in map.iter() {
                    if tx.transaction.is_eip4844() &&
                        tx.transaction.max_fee_per_blob_gas() < Some(blob_fee)
                    {
                        cut_nonce = Some(nonce);
                        break
                    }
                }
                if let Some(cut_nonce) = cut_nonce {
                    let split = map.split_off(&cut_nonce);
                    for (_, tx) in split {
                        *len -= 1;
                        *size_of -= tx.transaction.size();
                        removed.push(tx.transaction);
                    }
                }
                !map.is_empty()
            }
        });

        if !removed.is_empty() {
            self.invalidate_all_caches();
            self.highest_nonces_by_priority = None;
            if removed.len() > 1 {
                removed.sort_unstable_by_key(|tx| *tx.id());
            }
        }

        removed
    }

    /// Updates the pool with the new base fee. Reorders transactions by new priorities. Removes
    /// from the subpool all transactions and their dependents that no longer satisfy the given
    /// base fee (`tx.fee < base_fee`).
    ///
    /// Note: the transactions are not returned in a particular order.
    ///
    /// # Returns
    ///
    /// Removed transactions that no longer satisfy the base fee.
    pub(crate) fn update_base_fee(
        &mut self,
        base_fee: u64,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        let mut changed = self.dirty_priority.take().is_some();
        let mut removed = Vec::new();
        let ordering = &self.ordering;
        let len = &mut self.len;
        let size_of = &mut self.size_of;
        let vec_pool = &mut self.vec_pool;
        let base_fee_u128 = base_fee as u128;

        self.by_sender.retain(|_, sender_txs| match sender_txs {
            PendingSenderTxs::Single(entry) => {
                if entry.tx.transaction.max_fee_per_gas() < base_fee_u128 {
                    changed = true;
                    *len -= 1;
                    *size_of -= entry.tx.transaction.size();
                    removed.push(Arc::clone(&entry.tx.transaction));
                    return false
                }
                let new_priority = ordering.priority(&entry.tx.transaction.transaction, base_fee);
                if entry.tx.priority != new_priority {
                    entry.tx.priority = new_priority;
                    changed = true;
                }
                true
            }
            PendingSenderTxs::Multi(txs) => {
                let mut cut = None;
                for (i, entry) in txs.iter_mut().enumerate() {
                    if entry.tx.transaction.max_fee_per_gas() < base_fee_u128 {
                        cut = Some(i);
                        break
                    }
                    let new_priority =
                        ordering.priority(&entry.tx.transaction.transaction, base_fee);
                    if entry.tx.priority != new_priority {
                        entry.tx.priority = new_priority;
                        changed = true;
                    }
                }
                if let Some(cut) = cut {
                    changed = true;
                    for entry in txs.drain(cut..) {
                        *len -= 1;
                        *size_of -= entry.tx.transaction.size();
                        removed.push(entry.tx.transaction);
                    }
                }
                if txs.is_empty() {
                    recycle_pending_vec(vec_pool, std::mem::take(txs));
                    false
                } else {
                    true
                }
            }
            PendingSenderTxs::Tree(map) => {
                let mut cut_nonce = None;
                for (&nonce, tx) in map.iter_mut() {
                    if tx.transaction.max_fee_per_gas() < base_fee_u128 {
                        cut_nonce = Some(nonce);
                        break
                    }
                    let new_priority = ordering.priority(&tx.transaction.transaction, base_fee);
                    if tx.priority != new_priority {
                        tx.priority = new_priority;
                        changed = true;
                    }
                }
                if let Some(cut_nonce) = cut_nonce {
                    changed = true;
                    let split = map.split_off(&cut_nonce);
                    for (_, tx) in split {
                        *len -= 1;
                        *size_of -= tx.transaction.size();
                        removed.push(tx.transaction);
                    }
                }
                !map.is_empty()
            }
        });

        if changed {
            self.invalidate_all_caches();
            self.highest_nonces_by_priority = None;
        }

        if removed.len() > 1 {
            removed.sort_unstable_by_key(|tx| *tx.id());
        }

        removed
    }

    /// Defers priority recomputation after a base-fee increase whose underpriced transactions have
    /// already been purged from the pending pool.
    pub(crate) fn mark_priorities_dirty(&mut self, base_fee: u64) {
        if self.len == 0 {
            self.dirty_priority = None;
            return
        }
        self.dirty_priority = Some((base_fee, self.submission_id));
        self.invalidate_all_caches();
        self.clear_highest_nonces_by_priority();
    }

    /// Materializes deferred priority updates in place.
    fn flush_priorities(&mut self) {
        let Some((base_fee, cutoff)) = self.dirty_priority.take() else { return };
        let ordering = &self.ordering;
        for sender_txs in self.by_sender.values_mut() {
            match sender_txs {
                PendingSenderTxs::Single(entry) => {
                    if entry.tx.submission_id < cutoff {
                        entry.tx.priority =
                            ordering.priority(&entry.tx.transaction.transaction, base_fee);
                    }
                }
                PendingSenderTxs::Multi(txs) => {
                    for entry in txs.iter_mut() {
                        if entry.tx.submission_id < cutoff {
                            entry.tx.priority =
                                ordering.priority(&entry.tx.transaction.transaction, base_fee);
                        }
                    }
                }
                PendingSenderTxs::Tree(map) => {
                    for tx in map.values_mut() {
                        if tx.submission_id < cutoff {
                            tx.priority = ordering.priority(&tx.transaction.transaction, base_fee);
                        }
                    }
                }
            }
        }
    }

    /// Adds a new transactions to the pending queue.
    ///
    /// # Panics
    ///
    /// if the transaction is already included
    pub fn add_transaction(
        &mut self,
        tx: Arc<ValidPoolTransaction<T::Transaction>>,
        base_fee: u64,
    ) {
        let has_receivers = self.has_live_receivers();
        self.add_transaction_with_notifier(tx, base_fee, has_receivers);
    }

    /// Adds a new transaction to the pending queue, reusing a caller-cached `has_receivers` flag.
    pub(crate) fn add_transaction_with_notifier(
        &mut self,
        tx: Arc<ValidPoolTransaction<T::Transaction>>,
        base_fee: u64,
        has_receivers: bool,
    ) {
        let tx_id = *tx.id();
        debug_assert!(
            !self.contains(&tx_id),
            "transaction already included {:?}",
            self.get(&tx_id).unwrap().transaction
        );

        // keep track of size
        self.size_of += tx.size();
        self.len += 1;
        self.mark_sender_dirty(tx_id.sender);

        let submission_id = self.next_id();
        let priority = self.ordering.priority(&tx.transaction, base_fee);
        let pending = PendingTransaction { submission_id, transaction: tx, priority };

        if has_receivers {
            let _ = self.new_transaction_notifier.send(pending.clone());
            self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
        }

        let hnbp = &mut self.highest_nonces_by_priority;
        let vec_pool = &mut self.vec_pool;

        match self.by_sender.entry(tx_id.sender) {
            SenderMapEntry::Vacant(entry) => {
                if let Some(index) = hnbp {
                    index.insert(&pending);
                }
                entry.insert(PendingSenderTxs::single(tx_id.nonce, pending));
            }
            SenderMapEntry::Occupied(mut entry) => {
                let sender_txs = entry.get_mut();
                let old_last_nonce = sender_txs.last_nonce();
                if tx_id.nonce > old_last_nonce {
                    if let Some(index) = hnbp {
                        index.remove(sender_txs.last().expect("non-empty"));
                        index.insert(&pending);
                    }
                    sender_txs.push_back(tx_id.nonce, pending, vec_pool);
                } else {
                    sender_txs.insert(tx_id.nonce, pending, vec_pool);
                }
            }
        }
    }

    /// Replaces an existing transaction in place at the same [`TransactionId`], avoiding a
    /// structural remove + re-insert and double per-sender lookups.
    pub(crate) fn replace_transaction(
        &mut self,
        tx: Arc<ValidPoolTransaction<T::Transaction>>,
        base_fee: u64,
    ) {
        let tx_id = *tx.id();
        let new_size = tx.size();
        let submission_id = self.next_id();
        let priority = self.ordering.priority(&tx.transaction, base_fee);
        let new_pending = PendingTransaction { submission_id, transaction: tx, priority };

        let Some(sender_txs) = self.by_sender.get_mut(&tx_id.sender) else {
            self.add_transaction(new_pending.transaction, base_fee);
            return
        };
        let last_nonce = sender_txs.last_nonce();
        let Some(slot) = sender_txs.get_mut(tx_id.nonce) else {
            self.add_transaction(new_pending.transaction, base_fee);
            return
        };

        let old_pending = std::mem::replace(slot, new_pending.clone());
        let old_size = old_pending.transaction.size();
        if new_size >= old_size {
            self.size_of += new_size - old_size;
        } else {
            self.size_of -= old_size - new_size;
        }
        self.mark_sender_dirty(tx_id.sender);

        if tx_id.nonce == last_nonce &&
            let Some(index) = &mut self.highest_nonces_by_priority
        {
            index.remove(&old_pending);
            index.insert(&new_pending);
        }

        if self.has_live_receivers() {
            let _ = self.new_transaction_notifier.send(new_pending);
            self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
        }
    }

    /// Returns whether any live `BestTransactions` iterator is listening for newly added pending
    /// transactions.
    #[inline]
    pub(crate) fn has_live_receivers(&self) -> bool {
        if self.has_external_receivers.load(AtomicOrdering::Relaxed) {
            self.new_transaction_notifier.receiver_count() > 0
        } else {
            self.notifier_state.active_receivers.load(AtomicOrdering::Acquire) > 0
        }
    }

    /// Removes the transaction from the pool.
    ///
    /// Note: If the transaction has a descendant transaction
    /// it will advance it to the best queue.
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(id.sender) else {
            return None
        };
        if matches!(entry.get(), PendingSenderTxs::Single(e) if e.nonce == id.nonce) {
            let PendingSenderTxs::Single(e) = entry.remove() else { unreachable!() };
            self.len -= 1;
            self.size_of -= e.tx.transaction.size();
            if let Some(hnbp) = &mut self.highest_nonces_by_priority {
                hnbp.remove(&e.tx);
            }
            self.mark_sender_dirty(id.sender);
            return Some(e.tx.transaction)
        }
        let sender_txs = entry.get_mut();
        let old_last_nonce = sender_txs.last_nonce();
        let tx = sender_txs.remove(id.nonce)?;

        self.len -= 1;
        self.size_of -= tx.transaction.size();

        let was_last = id.nonce == old_last_nonce;

        if sender_txs.is_empty() {
            if let PendingSenderTxs::Multi(v) = entry.remove() {
                recycle_pending_vec(&mut self.vec_pool, v);
            }
            if let Some(hnbp) = &mut self.highest_nonces_by_priority {
                hnbp.remove(&tx);
            }
        } else if was_last && let Some(hnbp) = &mut self.highest_nonces_by_priority {
            hnbp.remove(&tx);
            hnbp.insert(sender_txs.last().expect("non-empty"));
        }

        self.mark_sender_dirty(id.sender);
        Some(tx.transaction)
    }

    /// Removes the highest-nonce transaction of `sender` in O(1) without binary search,
    /// assuming its old entry was already popped from `highest_nonces_by_priority`.
    fn remove_highest_of_sender_unindexed(
        &mut self,
        sender: SenderId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(sender) else { return None };
        if matches!(entry.get(), PendingSenderTxs::Single(_)) {
            let PendingSenderTxs::Single(e) = entry.remove() else { unreachable!() };
            self.len -= 1;
            self.size_of -= e.tx.transaction.size();
            self.mark_sender_dirty(sender);
            return Some(e.tx.transaction)
        }
        let sender_txs = entry.get_mut();
        let tx = sender_txs.pop_last()?;

        self.len -= 1;
        self.size_of -= tx.transaction.size();

        if sender_txs.is_empty() {
            if let PendingSenderTxs::Multi(v) = entry.remove() {
                recycle_pending_vec(&mut self.vec_pool, v);
            }
        } else if let Some(hnbp) = &mut self.highest_nonces_by_priority {
            hnbp.insert(sender_txs.last().expect("non-empty"));
        }

        self.mark_sender_dirty(sender);
        Some(tx.transaction)
    }

    /// Removes all pending transactions belonging to `sender` in a single `by_sender` lookup.
    pub(crate) fn remove_sender(&mut self, sender: SenderId) {
        let Some(sender_txs) = self.by_sender.remove(&sender) else { return };
        self.len -= sender_txs.len();
        self.mark_sender_dirty(sender);
        if let Some(hnbp) = &mut self.highest_nonces_by_priority &&
            let Some(last) = sender_txs.last()
        {
            hnbp.remove(last);
        }
        for (_, tx) in sender_txs.iter_entries() {
            self.size_of -= tx.transaction.size();
        }
        if let PendingSenderTxs::Multi(v) = sender_txs {
            recycle_pending_vec(&mut self.vec_pool, v);
        }
    }

    /// Removes a sorted slice of nonces belonging to `sender` in a single `by_sender` lookup,
    /// appending the removed transactions to `out` in ascending nonce order.
    pub(crate) fn remove_sender_nonces(
        &mut self,
        sender: SenderId,
        nonces: &[u64],
        out: &mut SmallVec<[Arc<ValidPoolTransaction<T::Transaction>>; 8]>,
    ) {
        if nonces.is_empty() {
            return
        }
        let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(sender) else { return };
        let whole_match = match entry.get() {
            PendingSenderTxs::Single(e) => {
                (nonces.len() == 1 && e.nonce == nonces[0]) ||
                    nonces.binary_search(&e.nonce).is_ok()
            }
            PendingSenderTxs::Multi(txs) => {
                txs.len() == nonces.len() && txs.iter().zip(nonces).all(|(e, &n)| e.nonce == n)
            }
            PendingSenderTxs::Tree(map) => {
                map.len() == nonces.len() && map.keys().zip(nonces).all(|(&k, &n)| k == n)
            }
        };
        if whole_match {
            let removed_txs = entry.remove();
            self.len -= removed_txs.len();
            self.mark_sender_dirty(sender);
            if let Some(hnbp) = &mut self.highest_nonces_by_priority &&
                let Some(last) = removed_txs.last()
            {
                hnbp.remove(last);
            }
            match removed_txs {
                PendingSenderTxs::Single(e) => {
                    self.size_of -= e.tx.transaction.size();
                    out.push(e.tx.transaction);
                }
                PendingSenderTxs::Multi(txs) => {
                    for e in &txs {
                        self.size_of -= e.tx.transaction.size();
                        out.push(Arc::clone(&e.tx.transaction));
                    }
                    recycle_pending_vec(&mut self.vec_pool, txs);
                }
                PendingSenderTxs::Tree(map) => {
                    for tx in map.into_values() {
                        self.size_of -= tx.transaction.size();
                        out.push(tx.transaction);
                    }
                }
            }
            return
        }

        let sender_txs = entry.get_mut();
        let old_last =
            self.highest_nonces_by_priority.is_some().then(|| sender_txs.last().cloned()).flatten();
        let old_last_nonce = sender_txs.last_nonce();
        let mut removed_count = 0usize;
        let mut removed_last = false;

        match sender_txs {
            PendingSenderTxs::Single(_) => return,
            PendingSenderTxs::Multi(txs) => {
                let tlen = txs.len();
                let nlen = nonces.len();
                let is_suffix = nlen <= tlen &&
                    txs[tlen - nlen..].iter().zip(nonces).all(|(e, &n)| e.nonce == n);
                if is_suffix {
                    for e in txs.drain(tlen - nlen..) {
                        self.size_of -= e.tx.transaction.size();
                        removed_count += 1;
                        if e.nonce == old_last_nonce {
                            removed_last = true;
                        }
                        out.push(e.tx.transaction);
                    }
                } else if nlen <= tlen && txs[..nlen].iter().zip(nonces).all(|(e, &n)| e.nonce == n)
                {
                    for e in txs.drain(..nlen) {
                        self.size_of -= e.tx.transaction.size();
                        removed_count += 1;
                        if e.nonce == old_last_nonce {
                            removed_last = true;
                        }
                        out.push(e.tx.transaction);
                    }
                } else {
                    let mut ni = 0usize;
                    let mut kept = take_pending_vec(&mut self.vec_pool, tlen.saturating_sub(nlen));
                    for e in txs.drain(..) {
                        while ni < nlen && nonces[ni] < e.nonce {
                            ni += 1;
                        }
                        if ni < nlen && nonces[ni] == e.nonce {
                            ni += 1;
                            self.size_of -= e.tx.transaction.size();
                            removed_count += 1;
                            if e.nonce == old_last_nonce {
                                removed_last = true;
                            }
                            out.push(e.tx.transaction);
                        } else {
                            kept.push(e);
                        }
                    }
                    let old = std::mem::replace(txs, kept);
                    recycle_pending_vec(&mut self.vec_pool, old);
                }
            }
            PendingSenderTxs::Tree(map) => {
                for &nonce in nonces {
                    if let Some(tx) = map.remove(&nonce) {
                        self.size_of -= tx.transaction.size();
                        removed_count += 1;
                        if nonce == old_last_nonce {
                            removed_last = true;
                        }
                        out.push(tx.transaction);
                    }
                }
            }
        }

        if removed_count == 0 {
            return
        }
        self.len -= removed_count;
        if entry.get().is_empty() {
            if let PendingSenderTxs::Multi(v) = entry.remove() {
                recycle_pending_vec(&mut self.vec_pool, v);
            }
            if let Some(hnbp) = &mut self.highest_nonces_by_priority &&
                let Some(last) = &old_last
            {
                hnbp.remove(last);
            }
        } else if removed_last &&
            let Some(hnbp) = &mut self.highest_nonces_by_priority &&
            let Some(old_l) = &old_last
        {
            hnbp.remove(old_l);
            hnbp.insert(entry.get().last().expect("non-empty"));
        }
        self.mark_sender_dirty(sender);
    }

    /// Inserts a newly-added transaction followed immediately by its promoted descendants for the
    /// same sender in a single `by_sender` lookup, pushing only the promoted descendants (not the
    /// leading `first_tx`) into `promoted`.
    pub(crate) fn add_tx_and_promoted_for_sender(
        &mut self,
        sender: SenderId,
        first_tx: Arc<ValidPoolTransaction<T::Transaction>>,
        promoted_txs: &mut SmallVec<[Arc<ValidPoolTransaction<T::Transaction>>; 8]>,
        base_fee: u64,
        has_receivers: bool,
        promoted: &mut Vec<Arc<ValidPoolTransaction<T::Transaction>>>,
    ) {
        let extra_count = promoted_txs.len();
        let total_count = 1 + extra_count;
        promoted.reserve(extra_count);

        let ordering = &self.ordering;
        let hnbp = &mut self.highest_nonces_by_priority;
        let vec_pool = &mut self.vec_pool;

        match self.by_sender.entry(sender) {
            SenderMapEntry::Vacant(entry) => {
                self.len += total_count;
                if total_count > PENDING_SENDER_TREE_THRESHOLD {
                    let mut map = BTreeMap::new();
                    let f_nonce = first_tx.nonce();
                    self.size_of += first_tx.size();
                    let f_sub = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    let f_prio = ordering.priority(&first_tx.transaction, base_fee);
                    let f_pending = PendingTransaction {
                        submission_id: f_sub,
                        transaction: first_tx,
                        priority: f_prio,
                    };
                    if has_receivers {
                        let _ = self.new_transaction_notifier.send(f_pending.clone());
                        self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                    }
                    map.insert(f_nonce, f_pending);
                    for tx in promoted_txs.drain(..) {
                        let nonce = tx.nonce();
                        self.size_of += tx.size();
                        let submission_id = self.submission_id;
                        self.submission_id = self.submission_id.wrapping_add(1);
                        let priority = ordering.priority(&tx.transaction, base_fee);
                        promoted.push(Arc::clone(&tx));
                        let pending =
                            PendingTransaction { submission_id, transaction: tx, priority };
                        if has_receivers {
                            let _ = self.new_transaction_notifier.send(pending.clone());
                            self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                        }
                        map.insert(nonce, pending);
                    }
                    if let Some(index) = hnbp.as_mut() &&
                        let Some(last) = map.values().next_back()
                    {
                        index.insert(last);
                    }
                    entry.insert(PendingSenderTxs::Tree(map));
                } else {
                    let mut vec = take_pending_vec(vec_pool, total_count.max(8));
                    let f_nonce = first_tx.nonce();
                    self.size_of += first_tx.size();
                    let f_sub = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    let f_prio = ordering.priority(&first_tx.transaction, base_fee);
                    let f_pending = PendingTransaction {
                        submission_id: f_sub,
                        transaction: first_tx,
                        priority: f_prio,
                    };
                    if has_receivers {
                        let _ = self.new_transaction_notifier.send(f_pending.clone());
                        self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                    }
                    vec.push(PendingSenderEntry { nonce: f_nonce, tx: f_pending });
                    for tx in promoted_txs.drain(..) {
                        let nonce = tx.nonce();
                        self.size_of += tx.size();
                        let submission_id = self.submission_id;
                        self.submission_id = self.submission_id.wrapping_add(1);
                        let priority = ordering.priority(&tx.transaction, base_fee);
                        promoted.push(Arc::clone(&tx));
                        let pending =
                            PendingTransaction { submission_id, transaction: tx, priority };
                        if has_receivers {
                            let _ = self.new_transaction_notifier.send(pending.clone());
                            self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                        }
                        vec.push(PendingSenderEntry { nonce, tx: pending });
                    }
                    if let Some(index) = hnbp.as_mut() &&
                        let Some(last) = vec.last()
                    {
                        index.insert(&last.tx);
                    }
                    entry.insert(PendingSenderTxs::Multi(vec));
                }
            }
            SenderMapEntry::Occupied(mut entry) => {
                let sender_txs = entry.get_mut();
                if first_tx.nonce() <= sender_txs.last_nonce() {
                    self.add_transaction_with_notifier(first_tx, base_fee, has_receivers);
                    for tx in promoted_txs.drain(..) {
                        self.add_transaction_with_notifier(
                            Arc::clone(&tx),
                            base_fee,
                            has_receivers,
                        );
                        promoted.push(tx);
                    }
                    return
                }
                self.len += total_count;
                if let Some(index) = hnbp.as_mut() {
                    index.remove(sender_txs.last().expect("non-empty"));
                }
                if let PendingSenderTxs::Multi(vec) = sender_txs {
                    vec.reserve(total_count);
                }
                let f_nonce = first_tx.nonce();
                self.size_of += first_tx.size();
                let f_sub = self.submission_id;
                self.submission_id = self.submission_id.wrapping_add(1);
                let f_prio = ordering.priority(&first_tx.transaction, base_fee);
                let f_pending = PendingTransaction {
                    submission_id: f_sub,
                    transaction: first_tx,
                    priority: f_prio,
                };
                if has_receivers {
                    let _ = self.new_transaction_notifier.send(f_pending.clone());
                    self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                }
                sender_txs.push_back(f_nonce, f_pending, vec_pool);
                for tx in promoted_txs.drain(..) {
                    let nonce = tx.nonce();
                    self.size_of += tx.size();
                    let submission_id = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    let priority = ordering.priority(&tx.transaction, base_fee);
                    promoted.push(Arc::clone(&tx));
                    let pending = PendingTransaction { submission_id, transaction: tx, priority };
                    if has_receivers {
                        let _ = self.new_transaction_notifier.send(pending.clone());
                        self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                    }
                    sender_txs.push_back(nonce, pending, vec_pool);
                }
                if let Some(index) = hnbp.as_mut() {
                    index.insert(sender_txs.last().expect("non-empty"));
                }
            }
        }
        self.mark_sender_dirty(sender);
    }

    /// Adds a sorted batch of transactions belonging to `sender` in a single `by_sender` lookup,
    /// pushing each added transaction to `promoted` in order.
    pub(crate) fn add_sender_transactions(
        &mut self,
        sender: SenderId,
        txs: &mut SmallVec<[Arc<ValidPoolTransaction<T::Transaction>>; 8]>,
        base_fee: u64,
        has_receivers: bool,
        promoted: &mut Vec<Arc<ValidPoolTransaction<T::Transaction>>>,
    ) {
        if txs.is_empty() {
            return
        }
        let count = txs.len();
        promoted.reserve(count);

        let ordering = &self.ordering;
        let hnbp = &mut self.highest_nonces_by_priority;
        let vec_pool = &mut self.vec_pool;

        match self.by_sender.entry(sender) {
            SenderMapEntry::Vacant(entry) => {
                self.len += count;
                if count == 1 {
                    let tx = txs.pop().unwrap();
                    let nonce = tx.nonce();
                    self.size_of += tx.size();
                    let submission_id = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    let priority = ordering.priority(&tx.transaction, base_fee);
                    promoted.push(Arc::clone(&tx));
                    let pending = PendingTransaction { submission_id, transaction: tx, priority };
                    if has_receivers {
                        let _ = self.new_transaction_notifier.send(pending.clone());
                        self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                    }
                    if let Some(index) = hnbp.as_mut() {
                        index.insert(&pending);
                    }
                    entry.insert(PendingSenderTxs::Single(PendingSenderEntry {
                        nonce,
                        tx: pending,
                    }));
                } else if count > PENDING_SENDER_TREE_THRESHOLD {
                    let mut map = BTreeMap::new();
                    for tx in txs.drain(..) {
                        let nonce = tx.nonce();
                        self.size_of += tx.size();
                        let submission_id = self.submission_id;
                        self.submission_id = self.submission_id.wrapping_add(1);
                        let priority = ordering.priority(&tx.transaction, base_fee);
                        promoted.push(Arc::clone(&tx));
                        let pending =
                            PendingTransaction { submission_id, transaction: tx, priority };
                        if has_receivers {
                            let _ = self.new_transaction_notifier.send(pending.clone());
                            self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                        }
                        map.insert(nonce, pending);
                    }
                    if let Some(index) = hnbp.as_mut() &&
                        let Some(last) = map.values().next_back()
                    {
                        index.insert(last);
                    }
                    entry.insert(PendingSenderTxs::Tree(map));
                } else {
                    let mut vec = take_pending_vec(vec_pool, count.max(8));
                    for tx in txs.drain(..) {
                        let nonce = tx.nonce();
                        self.size_of += tx.size();
                        let submission_id = self.submission_id;
                        self.submission_id = self.submission_id.wrapping_add(1);
                        let priority = ordering.priority(&tx.transaction, base_fee);
                        promoted.push(Arc::clone(&tx));
                        let pending =
                            PendingTransaction { submission_id, transaction: tx, priority };
                        if has_receivers {
                            let _ = self.new_transaction_notifier.send(pending.clone());
                            self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                        }
                        vec.push(PendingSenderEntry { nonce, tx: pending });
                    }
                    if let Some(index) = hnbp.as_mut() &&
                        let Some(last) = vec.last()
                    {
                        index.insert(&last.tx);
                    }
                    entry.insert(PendingSenderTxs::Multi(vec));
                }
            }
            SenderMapEntry::Occupied(mut entry) => {
                let sender_txs = entry.get_mut();
                if txs[0].nonce() <= sender_txs.last_nonce() {
                    for tx in txs.drain(..) {
                        self.add_transaction_with_notifier(
                            Arc::clone(&tx),
                            base_fee,
                            has_receivers,
                        );
                        promoted.push(tx);
                    }
                    return
                }
                self.len += count;
                if let Some(index) = hnbp.as_mut() {
                    index.remove(sender_txs.last().expect("non-empty"));
                }
                if let PendingSenderTxs::Multi(vec) = sender_txs {
                    vec.reserve(count);
                }
                for tx in txs.drain(..) {
                    let nonce = tx.nonce();
                    self.size_of += tx.size();
                    let submission_id = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    let priority = ordering.priority(&tx.transaction, base_fee);
                    promoted.push(Arc::clone(&tx));
                    let pending = PendingTransaction { submission_id, transaction: tx, priority };
                    if has_receivers {
                        let _ = self.new_transaction_notifier.send(pending.clone());
                        self.notifier_state.seq.fetch_add(1, AtomicOrdering::Release);
                    }
                    sender_txs.push_back(nonce, pending, vec_pool);
                }
                if let Some(index) = hnbp.as_mut() {
                    index.insert(sender_txs.last().expect("non-empty"));
                }
            }
        }
        self.mark_sender_dirty(sender);
    }

    const fn next_id(&mut self) -> u64 {
        let id = self.submission_id;
        self.submission_id = self.submission_id.wrapping_add(1);
        id
    }

    /// Traverses the pool, starting at the highest nonce set, removing the transactions which
    /// would put the pool under the specified limits.
    ///
    /// This attempts to remove transactions by roughly the same amount for each sender. This is
    /// done by removing the highest-nonce transactions for each sender.
    ///
    /// If the `remove_locals` flag is unset, transactions will be removed per-sender until a
    /// local transaction is the highest nonce transaction for that sender. If all senders have a
    /// local highest-nonce transaction, the pool will not be truncated further.
    ///
    /// Otherwise, if the `remove_locals` flag is set, transactions will be removed per-sender
    /// until the pool is under the given limits.
    ///
    /// Any removed transactions will be added to the `end_removed` vector.
    pub fn remove_to_limit(
        &mut self,
        limit: &SubPoolLimit,
        remove_locals: bool,
        end_removed: &mut Vec<Arc<ValidPoolTransaction<T::Transaction>>>,
    ) {
        self.flush_priorities();
        // keep track of transactions to remove and how many have been removed so far
        let original_length = self.len();
        let mut removed = SmallVec::<[SenderId; 16]>::new();
        let mut total_removed = 0;

        // track total `size` of transactions to remove
        let original_size = self.size();
        let mut total_size = 0;

        loop {
            // we can reuse the temp array
            removed.clear();

            // Each pass removes at most one transaction per sender (its highest nonce), so only
            // the worst few senders can be relevant in this pass. The estimate may fall short for
            // size-based limits, in which case the outer loop runs another pass.
            let current_len = original_length - total_removed;
            let current_size = original_size - total_size;
            let excess_txs = current_len.saturating_sub(limit.max_txs);
            let avg_tx_size = (current_size / current_len.max(1)).max(1);
            let excess_size_txs = current_size.saturating_sub(limit.max_size).div_ceil(avg_tx_size);
            // Number of worst senders to consider for removal in this pass: enough to cover the
            // count and (estimated) size excess.
            let removal_candidates = excess_txs.max(excess_size_txs).max(1);

            // Build the eviction index lazily and pop the worst candidates directly via O(1)
            // amortized `pop_first()` instead of re-searching the BTreeSet per removal.
            let hnbp = self.highest_nonces_by_priority.get_or_insert_with(|| {
                HighestNoncesByPriority::from_pending_iter(
                    self.by_sender.values().filter_map(|txs| txs.last()),
                )
            });

            for _ in 0..removal_candidates {
                if !limit.is_exceeded(original_length - total_removed, original_size - total_size) {
                    break
                }
                let Some(tx) = hnbp.pop_worst(remove_locals) else { break };
                total_size += tx.tx_size;
                total_removed += 1;
                removed.push(tx.sender);
            }

            if removed.is_empty() {
                return
            }

            // remove the transactions from this iteration
            for &sender in &removed {
                if let Some(tx) = self.remove_highest_of_sender_unindexed(sender) {
                    end_removed.push(tx);
                }
            }

            if !self.exceeds(limit) {
                return
            }
        }
    }

    /// Truncates the pool to the given [`SubPoolLimit`], removing transactions until the subpool
    /// limits are met.
    ///
    /// This attempts to remove transactions by roughly the same amount for each sender. For more
    /// information on this exact process see docs for
    /// [`remove_to_limit`](PendingPool::remove_to_limit).
    ///
    /// This first truncates all of the non-local transactions in the pool. If the subpool is still
    /// not under the limit, this truncates the entire pool, including non-local transactions. The
    /// removed transactions are returned.
    pub fn truncate_pool(
        &mut self,
        limit: SubPoolLimit,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        let mut removed = Vec::new();
        // return early if the pool is already under the limits
        if !self.exceeds(&limit) {
            return removed
        }

        // first truncate only non-local transactions, returning if the pool end up under the limit
        self.remove_to_limit(&limit, false, &mut removed);
        if !self.exceeds(&limit) {
            return removed
        }

        // now repeat for local transactions, since local transactions must be removed now for the
        // pool to be under the limit
        self.remove_to_limit(&limit, true, &mut removed);

        removed
    }

    /// Drops `highest_nonces_by_priority`. The next call of [`Self::remove_to_limit`] builds it
    /// again.
    ///
    /// Call this before an update that changes many transactions and does not evict, such as a
    /// block update. Building the order once is cheaper than keeping it up to date through such
    /// an update.
    pub(crate) fn clear_highest_nonces_by_priority(&mut self) {
        self.highest_nonces_by_priority = None;
    }

    /// Returns true if the pool exceeds the given limit
    #[inline]
    pub(crate) fn exceeds(&self, limit: &SubPoolLimit) -> bool {
        limit.is_exceeded(self.len(), self.size())
    }

    /// The reported size of all transactions in this pool.
    pub(crate) fn size(&self) -> usize {
        self.size_of.into()
    }

    /// Number of transactions in the entire pool
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Pre-reserves direct sender storage for an incoming batch of transactions.
    #[inline]
    pub(crate) fn reserve_senders(&mut self, additional: usize) {
        self.by_sender.reserve_direct(additional);
    }

    /// All transactions grouped by id
    pub fn by_id(&self) -> &OrdMap<TransactionId, PendingTransaction<T>> {
        self.by_id_cache.get_or_init(|| {
            let dirty_prio = self.dirty_priority;
            let mut map = OrdMap::new();
            for (&sender, sender_txs) in &self.by_sender {
                for (nonce, tx) in sender_txs.iter_entries() {
                    let entry = match dirty_prio {
                        Some((bf, cutoff)) if tx.submission_id < cutoff => PendingTransaction {
                            submission_id: tx.submission_id,
                            priority: self.ordering.priority(&tx.transaction.transaction, bf),
                            transaction: Arc::clone(&tx.transaction),
                        },
                        _ => tx.clone(),
                    };
                    map.insert(TransactionId::new(sender, nonce), entry);
                }
            }
            map
        })
    }

    /// Independent transactions
    pub fn independent_transactions(&self) -> &FxHashMap<SenderId, PendingTransaction<T>> {
        self.independent_cache.get_or_init(|| {
            let dirty_prio = self.dirty_priority;
            self.by_sender
                .iter()
                .filter_map(|(&sender, txs)| {
                    txs.first().map(|tx| {
                        let entry = match dirty_prio {
                            Some((bf, cutoff)) if tx.submission_id < cutoff => PendingTransaction {
                                submission_id: tx.submission_id,
                                priority: self.ordering.priority(&tx.transaction.transaction, bf),
                                transaction: Arc::clone(&tx.transaction),
                            },
                            _ => tx.clone(),
                        };
                        (sender, entry)
                    })
                })
                .collect()
        })
    }

    /// Subscribes to new transactions
    pub fn new_transaction_receiver(&self) -> broadcast::Receiver<PendingTransaction<T>> {
        self.has_external_receivers.store(true, AtomicOrdering::Release);
        self.new_transaction_notifier.subscribe()
    }

    /// Whether the pool is empty
    #[cfg(test)]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` if the transaction with the given id is already included in this pool.
    pub(crate) fn contains(&self, id: &TransactionId) -> bool {
        self.by_sender.get(&id.sender).is_some_and(|s| s.contains_nonce(id.nonce))
    }

    /// Get transactions by sender
    pub(crate) fn get_txs_by_sender(&self, sender: SenderId) -> Vec<TransactionId> {
        self.iter_txs_by_sender(sender).copied().collect()
    }

    /// Returns an iterator over all transaction with the sender id
    pub(crate) fn iter_txs_by_sender(
        &self,
        sender: SenderId,
    ) -> impl Iterator<Item = &TransactionId> + '_ {
        let iter = match self.by_sender.get(&sender) {
            Some(txs) => txs.iter_entries(),
            None => PendingSenderEntriesIter::Empty,
        };
        iter.map(|(_, tx)| tx.transaction.id())
    }

    /// Returns all transactions for the given sender in ascending nonce order.
    pub(crate) fn txs_by_sender_vec(
        &self,
        sender: SenderId,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        let Some(txs) = self.by_sender.get(&sender) else { return Vec::new() };
        let mut out = Vec::with_capacity(txs.len());
        for (_, tx) in txs.iter_entries() {
            out.push(Arc::clone(&tx.transaction));
        }
        out
    }

    /// Retrieves a transaction with the given ID from the pool, if it exists.
    fn get(&self, id: &TransactionId) -> Option<&PendingTransaction<T>> {
        self.by_sender.get(&id.sender)?.get(id.nonce)
    }

    /// Returns a reference to the independent transactions in the pool
    #[cfg(test)]
    pub(crate) fn independent(&self) -> &FxHashMap<SenderId, PendingTransaction<T>> {
        self.independent_transactions()
    }

    /// Returns the highest-nonce pending transaction for `sender`, if any.
    #[cfg(test)]
    fn highest_nonce(&self, sender: &SenderId) -> Option<&PendingTransaction<T>> {
        self.by_sender.get(sender)?.last()
    }

    /// Asserts that all per-sender structures and lazy indices are consistent.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        let mut total_len = 0usize;
        let mut total_size = 0usize;
        let cache_guard = self.read_cache.read();

        for (&sender, sender_txs) in &self.by_sender {
            assert!(!sender_txs.is_empty(), "empty sender entry in PendingPool for {sender:?}");
            if let PendingSenderTxs::Tree(map) = sender_txs {
                for (&key_nonce, tx) in map {
                    assert_eq!(key_nonce, tx.transaction.nonce(), "Tree key != tx nonce");
                }
            }
            let mut prev_nonce: Option<u64> = None;
            let mut last: Option<&PendingTransaction<T>> = None;
            for (nonce, tx) in sender_txs.iter_entries() {
                assert_eq!(tx.transaction.sender_id(), sender, "sender mismatch in PendingPool");
                assert_eq!(nonce, tx.transaction.nonce(), "cached nonce mismatch in PendingPool");
                if let Some(prev) = prev_nonce {
                    assert!(nonce > prev, "non-ascending nonces in PendingPool for {sender:?}");
                }
                prev_nonce = Some(nonce);
                last = Some(tx);
                total_len += 1;
                total_size += tx.transaction.size();
            }
            let tracked_highest = last.expect("non-empty");
            if let Some(index) = &self.highest_nonces_by_priority {
                let by_priority = if tracked_highest.transaction.is_local() {
                    &index.local
                } else {
                    &index.non_local
                };
                let key = HighestNonceEntry::from_pending(tracked_highest);
                assert!(
                    by_priority.contains(&key),
                    "highest nonce of {sender:?} is not tracked in highest_nonces_by_priority"
                );
            }
        }

        let senders = self.by_sender.len();
        assert_eq!(total_len, self.len, "PendingPool len mismatch");
        if let Some(index) = &self.highest_nonces_by_priority {
            assert_eq!(
                index.non_local.len() + index.local.len(),
                senders,
                "highest_nonces_by_priority tracks transactions that are not a highest nonce"
            );
        }
        if let Some(cache) = cache_guard.as_ref() {
            if let Some(snap) = cache.best_snapshot.as_ref() &&
                cache.dirty_overlay.is_none() &&
                cache.pending_dirty.is_empty()
            {
                assert_eq!(snap.total_len, self.len, "best_snapshot len mismatch");
            }
            if let Some(ov) = cache.dirty_overlay.as_ref() &&
                cache.pending_dirty.is_empty()
            {
                assert_eq!(ov.total_len, self.len, "dirty_overlay len mismatch");
            }
        }
        assert_eq!(self.size(), total_size, "size_of does not match the size of all transactions");
    }
}

/// A transaction that is ready to be included in a block.
#[derive(Debug)]
pub struct PendingTransaction<T: TransactionOrdering> {
    /// Identifier that tags when transaction was submitted in the pool.
    pub submission_id: u64,
    /// Actual transaction.
    pub transaction: Arc<ValidPoolTransaction<T::Transaction>>,
    /// The priority value assigned by the used `Ordering` function.
    pub priority: Priority<T::PriorityValue>,
}

impl<T: TransactionOrdering> PendingTransaction<T> {
    /// The next transaction of the sender: `nonce + 1`
    pub fn unlocks(&self) -> TransactionId {
        self.transaction.transaction_id.descendant()
    }
}

impl<T: TransactionOrdering> Clone for PendingTransaction<T> {
    fn clone(&self) -> Self {
        Self {
            submission_id: self.submission_id,
            transaction: Arc::clone(&self.transaction),
            priority: self.priority.clone(),
        }
    }
}

impl<T: TransactionOrdering> Eq for PendingTransaction<T> {}

impl<T: TransactionOrdering> PartialEq<Self> for PendingTransaction<T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<T: TransactionOrdering> PartialOrd<Self> for PendingTransaction<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: TransactionOrdering> Ord for PendingTransaction<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        // This compares by `priority` and only if two tx have the exact same priority this compares
        // the unique `submission_id`. This ensures that transactions with same priority are not
        // equal, so they're not replaced in the set
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.submission_id.cmp(&self.submission_id))
    }
}

/// Lightweight, zero-`Arc` entry in [`HighestNoncesByPriority`] representing a sender's highest
/// nonce pending transaction, ordered identically to [`PendingTransaction`].
#[derive(Debug, Clone)]
struct HighestNonceEntry<T: TransactionOrdering> {
    priority_val: T::PriorityValue,
    submission_id: u64,
    sender: SenderId,
    tx_size: usize,
    has_priority: bool,
}

impl<T: TransactionOrdering> HighestNonceEntry<T> {
    #[inline]
    fn from_pending(tx: &PendingTransaction<T>) -> Self {
        let (priority_val, has_priority) = match &tx.priority {
            Priority::Value(v) => (v.clone(), true),
            Priority::None => (T::PriorityValue::default(), false),
        };
        Self {
            priority_val,
            submission_id: tx.submission_id,
            sender: tx.transaction.sender_id(),
            tx_size: tx.transaction.size(),
            has_priority,
        }
    }
}

impl<T: TransactionOrdering> Eq for HighestNonceEntry<T> {}

impl<T: TransactionOrdering> PartialEq for HighestNonceEntry<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<T: TransactionOrdering> PartialOrd for HighestNonceEntry<T> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: TransactionOrdering> Ord for HighestNonceEntry<T> {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        let p_cmp = match (self.has_priority, other.has_priority) {
            (true, true) => self.priority_val.cmp(&other.priority_val),
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => Ordering::Equal,
        };
        p_cmp.then_with(|| other.submission_id.cmp(&self.submission_id))
    }
}

/// The highest nonce transaction of each sender in a [`PendingPool`], ordered from worst to best.
///
/// Local transactions are kept in their own set, so that an iteration without them never visits
/// them. The origin of a pooled transaction never changes, so a transaction is always looked up in
/// the set it was inserted into.
#[derive(Debug, Clone)]
struct HighestNoncesByPriority<T: TransactionOrdering> {
    /// The transactions that are not local.
    non_local: BTreeSet<HighestNonceEntry<T>>,
    /// The local transactions.
    local: BTreeSet<HighestNonceEntry<T>>,
}

impl<T: TransactionOrdering> HighestNoncesByPriority<T> {
    /// Inserts the transaction into the set of its origin.
    fn insert(&mut self, tx: &PendingTransaction<T>) {
        self.set_mut(tx).insert(HighestNonceEntry::from_pending(tx));
    }

    /// Removes the transaction from the set of its origin.
    fn remove(&mut self, tx: &PendingTransaction<T>) {
        self.set_mut(tx).remove(&HighestNonceEntry::from_pending(tx));
    }

    /// Pops the worst (minimum) entry via O(1) amortized `pop_first()`.
    #[inline]
    fn pop_worst(&mut self, include_locals: bool) -> Option<HighestNonceEntry<T>> {
        if !include_locals {
            return self.non_local.pop_first()
        }
        match (self.non_local.first(), self.local.first()) {
            (Some(nl), Some(l)) if l < nl => self.local.pop_first(),
            (Some(_), _) => self.non_local.pop_first(),
            (None, _) => self.local.pop_first(),
        }
    }

    /// Returns the set that holds the transactions with the origin of the given transaction.
    fn set_mut(&mut self, tx: &PendingTransaction<T>) -> &mut BTreeSet<HighestNonceEntry<T>> {
        if tx.transaction.is_local() {
            &mut self.local
        } else {
            &mut self.non_local
        }
    }

    /// Bulk-builds the index from references to each sender's highest-nonce transaction without
    /// cloning any `Arc`.
    fn from_pending_iter<'a>(iter: impl IntoIterator<Item = &'a PendingTransaction<T>>) -> Self {
        let mut local = Vec::new();
        let mut non_local = Vec::new();
        for tx in iter {
            let entry = HighestNonceEntry::from_pending(tx);
            if tx.transaction.is_local() {
                local.push(entry);
            } else {
                non_local.push(entry);
            }
        }
        non_local.sort_unstable();
        local.sort_unstable();
        Self { non_local: non_local.into_iter().collect(), local: local.into_iter().collect() }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::{
        test_utils::{
            MockOrdering, MockTransaction, MockTransactionFactory, MockTransactionSet, MockValidTx,
        },
        PoolTransaction, TransactionOrigin,
    };
    use alloy_consensus::{Transaction, TxType};
    use alloy_primitives::Address;
    use std::collections::HashSet;

    #[test]
    fn test_enforce_basefee() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let tx = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx.clone(), 0);

        assert!(pool.contains(tx.id()));
        assert_eq!(pool.len(), 1);

        let removed = pool.update_base_fee(0);
        assert!(removed.is_empty());

        let removed = pool.update_base_fee((tx.max_fee_per_gas() + 1) as u64);
        assert_eq!(removed.len(), 1);
        assert!(pool.is_empty());
    }

    #[test]
    fn test_enforce_basefee_descendant() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let t = MockTransaction::eip1559().inc_price_by(10);
        let root_tx = f.validated_arc(t.clone());
        pool.add_transaction(root_tx.clone(), 0);

        let descendant_tx = f.validated_arc(t.inc_nonce().decr_price());
        pool.add_transaction(descendant_tx.clone(), 0);

        assert!(pool.contains(root_tx.id()));
        assert!(pool.contains(descendant_tx.id()));
        assert_eq!(pool.len(), 2);

        assert_eq!(pool.independent_transactions().len(), 1);
        assert_eq!(pool.by_sender.len(), 1);

        let removed = pool.update_base_fee(0);
        assert!(removed.is_empty());

        // two dependent tx in the pool with decreasing fee

        {
            let mut pool2 = pool.clone();
            let removed = pool2.update_base_fee((descendant_tx.max_fee_per_gas() + 1) as u64);
            assert_eq!(removed.len(), 1);
            assert_eq!(pool2.len(), 1);
            // descendant got popped
            assert!(pool2.contains(root_tx.id()));
            assert!(!pool2.contains(descendant_tx.id()));
        }

        // remove root transaction via fee
        let removed = pool.update_base_fee((root_tx.max_fee_per_gas() + 1) as u64);
        assert_eq!(removed.len(), 2);
        assert!(pool.is_empty());
        pool.assert_invariants();
    }

    #[test]
    fn test_enforce_basefee_tracks_highest_nonce_of_partially_removed_sender() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // sender a keeps its first transaction but its descendant is priced out
        let a = MockTransaction::eip1559().inc_price_by(20);
        let a0 = f.validated_arc(a.clone());
        let a1 = f.validated_arc(a.inc_nonce().rng_hash().decr_price_by(15));
        // sender b keeps both of its transactions
        let b = MockTransaction::eip1559().inc_price_by(20);
        let b0 = f.validated_arc(b.clone());
        let b1 = f.validated_arc(b.inc_nonce().rng_hash());

        for tx in [&a0, &a1, &b0, &b1] {
            pool.add_transaction(tx.clone(), 0);
        }

        let removed = pool.update_base_fee((a1.max_fee_per_gas() + 1) as u64);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), a1.hash());

        pool.assert_invariants();
        assert_eq!(pool.highest_nonce(&a0.sender_id()).unwrap().transaction.nonce(), a0.nonce());
        assert_eq!(
            pool.independent_transactions()[&a0.sender_id()].transaction.nonce(),
            a0.nonce()
        );
        assert_eq!(pool.highest_nonce(&b1.sender_id()).unwrap().transaction.nonce(), b1.nonce());
        assert_eq!(
            pool.independent_transactions()[&b0.sender_id()].transaction.nonce(),
            b0.nonce()
        );
    }

    #[test]
    fn test_enforce_blobfee_tracks_highest_nonce_of_partially_removed_sender() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // sender a keeps its first transaction but its descendant is priced out
        let a = MockTransaction::eip4844().with_blob_fee(150);
        let a0 = f.validated_arc(a.clone());
        let a1 = f.validated_arc(a.inc_nonce().rng_hash().with_blob_fee(50));
        // sender b keeps both of its transactions
        let b = MockTransaction::eip4844().with_blob_fee(150);
        let b0 = f.validated_arc(b.clone());
        let b1 = f.validated_arc(b.inc_nonce().rng_hash());

        for tx in [&a0, &a1, &b0, &b1] {
            pool.add_transaction(tx.clone(), 0);
        }

        let removed = pool.update_blob_fee(100);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), a1.hash());
        pool.assert_invariants();
    }

    #[test]
    fn evict_worst() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        let t = MockTransaction::eip1559();
        pool.add_transaction(f.validated_arc(t.clone()), 0);

        let t2 = MockTransaction::eip1559().inc_price_by(10);
        pool.add_transaction(f.validated_arc(t2), 0);

        // First transaction should be evicted.
        assert_eq!(
            pool.by_sender.values().filter_map(|s| s.last()).min().map(|tx| *tx.transaction.hash()),
            Some(*t.hash())
        );

        // truncate pool with max size = 1, ensure it's the same transaction
        let removed = pool.truncate_pool(SubPoolLimit { max_txs: 1, max_size: usize::MAX });
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), t.hash());
    }

    #[test]
    fn correct_independent_descendants() {
        // this test ensures that we set the right highest nonces set for each sender
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        let a_sender = Address::with_last_byte(0x0a);
        let b_sender = Address::with_last_byte(0x0b);
        let c_sender = Address::with_last_byte(0x0c);
        let d_sender = Address::with_last_byte(0x0d);

        // create a chain of transactions by sender A, B, C
        let mut tx_set = MockTransactionSet::dependent(a_sender, 0, 4, TxType::Eip1559);
        let a = tx_set.clone().into_vec();

        let b = MockTransactionSet::dependent(b_sender, 0, 3, TxType::Eip1559).into_vec();
        tx_set.extend(b.clone());

        // C has the same number of txs as B
        let c = MockTransactionSet::dependent(c_sender, 0, 3, TxType::Eip1559).into_vec();
        tx_set.extend(c.clone());

        let d = MockTransactionSet::dependent(d_sender, 0, 1, TxType::Eip1559).into_vec();
        tx_set.extend(d.clone());

        // add all the transactions to the pool
        let all_txs = tx_set.into_vec();
        for tx in all_txs {
            pool.add_transaction(f.validated_arc(tx), 0);
        }

        pool.assert_invariants();

        // the independent set is the roots of each of these tx chains, these are the highest
        // nonces for each sender
        let expected_highest_nonces = [d[0].clone(), c[2].clone(), b[2].clone(), a[3].clone()]
            .iter()
            .map(|tx| (tx.sender(), tx.nonce()))
            .collect::<HashSet<_>>();
        let actual_highest_nonces = pool
            .by_sender
            .values()
            .filter_map(|s| s.last())
            .map(|tx| (tx.transaction.sender(), tx.transaction.nonce()))
            .collect::<HashSet<_>>();
        assert_eq!(expected_highest_nonces, actual_highest_nonces);
        pool.assert_invariants();
    }

    #[test]
    fn truncate_by_sender() {
        // This test ensures that transactions are removed from the pending pool by sender.
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Addresses for simulated senders A, B, C, and D.
        let a = Address::with_last_byte(0x0a);
        let b = Address::with_last_byte(0x0b);
        let c = Address::with_last_byte(0x0c);
        let d = Address::with_last_byte(0x0d);

        // Create transaction chains for senders A, B, C, and D.
        let a_txs = MockTransactionSet::sequential_transactions_by_sender(a, 4, TxType::Eip1559);
        let b_txs = MockTransactionSet::sequential_transactions_by_sender(b, 3, TxType::Eip1559);
        let c_txs = MockTransactionSet::sequential_transactions_by_sender(c, 3, TxType::Eip1559);
        let d_txs = MockTransactionSet::sequential_transactions_by_sender(d, 1, TxType::Eip1559);

        // Set up expected pending transactions.
        let expected_pending = vec![
            a_txs.transactions[0].clone(),
            b_txs.transactions[0].clone(),
            c_txs.transactions[0].clone(),
            a_txs.transactions[1].clone(),
        ]
        .into_iter()
        .map(|tx| (tx.sender(), tx.nonce()))
        .collect::<HashSet<_>>();

        // Set up expected removed transactions, in the order of removal.
        let expected_removed = vec![
            d_txs.transactions[0].clone(),
            c_txs.transactions[2].clone(),
            b_txs.transactions[2].clone(),
            a_txs.transactions[3].clone(),
            c_txs.transactions[1].clone(),
            b_txs.transactions[1].clone(),
            a_txs.transactions[2].clone(),
        ]
        .into_iter()
        .map(|tx| (tx.sender(), tx.nonce()))
        .collect::<Vec<_>>();

        // Consolidate all transactions into a single vector.
        let all_txs =
            [a_txs.into_vec(), b_txs.into_vec(), c_txs.into_vec(), d_txs.into_vec()].concat();

        // Add all the transactions to the pool.
        for tx in all_txs {
            pool.add_transaction(f.validated_arc(tx), 0);
        }

        // Sanity check, ensuring everything is consistent.
        pool.assert_invariants();

        // Define the maximum total transactions to be 4, removing transactions for each sender.
        // Expected order of removal:
        // * d1, c3, b3, a4
        // * c2, b2, a3
        //
        // Remaining transactions:
        // * a1, a2
        // * b1
        // * c1
        let pool_limit = SubPoolLimit { max_txs: 4, max_size: usize::MAX };

        // Truncate the pool based on the defined limit.
        let removed = pool.truncate_pool(pool_limit);
        pool.assert_invariants();
        assert_eq!(removed.len(), expected_removed.len());

        // Get the removed transactions and compare with the expected order of removal.
        let removed = removed.into_iter().map(|tx| (tx.sender(), tx.nonce())).collect::<Vec<_>>();
        assert_eq!(removed, expected_removed);

        // Retrieve the current pending transactions after truncation.
        let pending = pool.all().collect::<Vec<_>>();
        assert_eq!(pending.len(), expected_pending.len());

        // Get the set of pending transactions and compare with the expected set.
        let pending =
            pending.into_iter().map(|tx| (tx.sender(), tx.nonce())).collect::<HashSet<_>>();
        assert_eq!(pending, expected_pending);
    }

    #[test]
    fn truncate_by_size() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Sender a ranks below senders b and c. Its first tx is large and its second tx is small.
        let a = MockTransaction::eip1559().with_size(100);
        let a0 = f.validated_arc(a.clone());
        let a1 = f.validated_arc(a.inc_nonce().rng_hash().with_size(1));
        let b0 = f.validated_arc(MockTransaction::eip1559().inc_price_by(10).with_size(1));
        let c0 = f.validated_arc(MockTransaction::eip1559().inc_price_by(20).with_size(1));
        for tx in [&a0, &a1, &b0, &c0] {
            pool.add_transaction(tx.clone(), 0);
        }
        pool.assert_invariants();

        // The size excess is below the average tx size, so each pass removes one tx. The first
        // pass removes a1, which does not free enough, and the second pass removes a0.
        let removed = pool.truncate_pool(SubPoolLimit { max_txs: usize::MAX, max_size: 101 });
        pool.assert_invariants();

        assert_eq!(removed.len(), 2);
        assert_eq!(removed[0].hash(), a1.hash());
        assert_eq!(removed[1].hash(), a0.hash());
        assert_eq!(pool.size(), 2);
    }

    #[test]
    fn truncate_skips_local_heads_ranked_below_non_local() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // many local senders that rank below every non-local sender
        let num_locals = 3_000;
        for _ in 0..num_locals {
            let tx = f.validated_with_origin(TransactionOrigin::Local, MockTransaction::eip1559());
            pool.add_transaction(Arc::new(tx), 0);
        }

        let non_locals: Vec<_> = (1..=3u128)
            .map(|i| {
                let tx = f.validated_arc(MockTransaction::eip1559().inc_price_by(10 * i));
                pool.add_transaction(tx.clone(), 0);
                tx
            })
            .collect();
        pool.assert_invariants();

        let removed =
            pool.truncate_pool(SubPoolLimit { max_txs: num_locals + 2, max_size: usize::MAX });
        pool.assert_invariants();

        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), non_locals[0].hash());
        assert_eq!(pool.len(), num_locals + 2);
    }

    #[test]
    fn truncate_removes_non_local_head_above_local_tx() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // the sender's highest nonce tx is non-local, so it is removed even though a local tx
        // of the same sender stays behind
        let local = MockTransaction::eip1559();
        let local_tx = f.validated_with_origin(TransactionOrigin::Local, local.clone());
        let head_tx = f.validated_arc(local.inc_nonce().rng_hash());
        pool.add_transaction(Arc::new(local_tx), 0);
        pool.add_transaction(head_tx.clone(), 0);

        let removed = pool.truncate_pool(SubPoolLimit { max_txs: 1, max_size: usize::MAX });
        pool.assert_invariants();

        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), head_tx.hash());
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn remove_to_limit_merges_local_and_non_local_heads() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // The highest nonce txs rank a1 (local), m1 (local), b0 (non-local), c0 (local). Once a1
        // and m1 are removed, the non-local m0 ranks below the local a0.
        let a = MockTransaction::eip1559();
        let m = MockTransaction::eip1559();
        let [a0, a1, m0, m1, b0, c0] = [
            (TransactionOrigin::Local, a.clone().with_gas_price(40)),
            (TransactionOrigin::Local, a.inc_nonce().rng_hash().with_gas_price(10)),
            (TransactionOrigin::External, m.clone().with_gas_price(25)),
            (TransactionOrigin::Local, m.inc_nonce().rng_hash().with_gas_price(20)),
            (TransactionOrigin::External, MockTransaction::eip1559().with_gas_price(30)),
            (TransactionOrigin::Local, MockTransaction::eip1559().with_gas_price(50)),
        ]
        .map(|(origin, tx)| {
            let tx = Arc::new(f.validated_with_origin(origin, tx));
            pool.add_transaction(tx.clone(), 0);
            tx
        });
        pool.assert_invariants();

        let limit = SubPoolLimit { max_txs: 1, max_size: usize::MAX };
        let mut removed = Vec::new();
        pool.remove_to_limit(&limit, true, &mut removed);
        pool.assert_invariants();

        // The first pass removes the four highest nonce txs. The second pass removes m0.
        let removed = removed.iter().map(|tx| *tx.id()).collect::<Vec<_>>();
        assert_eq!(removed, [a1, m1, b0, c0, m0].map(|tx| *tx.id()));
        assert!(pool.contains(a0.id()));
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn truncate_follows_updates_of_highest_nonces() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let limit = |max_txs| SubPoolLimit { max_txs, max_size: usize::MAX };
        let mock = |max_fee, priority_fee| {
            MockTransaction::eip1559().with_max_fee(max_fee).with_priority_fee(priority_fee)
        };
        let next = |tx: &MockValidTx, priority_fee| {
            tx.transaction.clone().inc_nonce().rng_hash().with_priority_fee(priority_fee)
        };

        let a0 = f.validated_arc(mock(100, 50));
        let a1 = f.validated_arc(next(&a0, 40));
        let b0 = f.validated_arc(mock(100, 30));
        let c0 = f.validated_arc(mock(100, 10));
        for tx in [&a0, &a1, &b0, &c0] {
            pool.add_transaction(tx.clone(), 0);
        }

        // The first truncation builds `highest_nonces_by_priority`.
        let removed = pool.truncate_pool(limit(3));
        pool.assert_invariants();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id(), c0.id());

        // Add a new sender and the next nonce of a sender. Remove one highest nonce tx that has
        // a lower nonce tx below it and one that has none.
        let d0 = f.validated_arc(mock(100, 20));
        let b1 = f.validated_arc(next(&b0, 15));
        let e0 = f.validated_arc(mock(100, 5));
        for tx in [&d0, &b1, &e0] {
            pool.add_transaction(tx.clone(), 0);
            pool.assert_invariants();
        }
        for tx in [&a1, &e0] {
            pool.remove_transaction(tx.id());
            pool.assert_invariants();
        }

        // The highest nonce txs now rank b1, d0, a0.
        let removed = pool.truncate_pool(limit(2));
        pool.assert_invariants();
        let removed = removed.iter().map(|tx| *tx.id()).collect::<Vec<_>>();
        assert_eq!(removed, [*b1.id(), *d0.id()]);

        // The fee update removes h0 and moves g0 below b0.
        let g0 = f.validated_arc(mock(40, 40));
        let h0 = f.validated_arc(mock(12, 12));
        for tx in [&g0, &h0] {
            pool.add_transaction(tx.clone(), 0);
        }
        let removed = pool.update_base_fee(20);
        pool.assert_invariants();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id(), h0.id());

        let removed = pool.truncate_pool(limit(2));
        pool.assert_invariants();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id(), g0.id());

        // Changes made while the order is dropped are part of the next build.
        pool.clear_highest_nonces_by_priority();
        let i0 = f.validated_arc(mock(100, 5));
        pool.add_transaction(i0.clone(), 20);
        pool.assert_invariants();
        let removed = pool.truncate_pool(limit(2));
        pool.assert_invariants();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id(), i0.id());
    }

    // <https://github.com/paradigmxyz/reth/issues/12340>
    #[test]
    fn test_eligible_updates_promoted() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let num_senders = 10;

        let first_txs: Vec<_> = (0..num_senders) //
            .map(|_| MockTransaction::eip1559())
            .collect();
        let second_txs: Vec<_> =
            first_txs.iter().map(|tx| tx.clone().rng_hash().inc_nonce()).collect();

        for tx in first_txs {
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        let mut best = pool.best();

        for _ in 0..num_senders {
            if let Some(tx) = best.next() {
                assert_eq!(tx.nonce(), 0);
            } else {
                panic!("cannot read one of first_txs");
            }
        }

        for tx in second_txs {
            let valid_tx = f.validated(tx);
            pool.add_transaction(Arc::new(valid_tx), 0);
        }

        for _ in 0..num_senders {
            if let Some(tx) = best.next() {
                assert_eq!(tx.nonce(), 1);
            } else {
                panic!("cannot read one of second_txs");
            }
        }
    }

    #[test]
    fn test_empty_pool_behavior() {
        let mut pool = PendingPool::<MockOrdering>::new(MockOrdering::default());

        // Ensure the pool is empty
        assert!(pool.is_empty());
        assert_eq!(pool.len(), 0);
        assert_eq!(pool.size(), 0);

        // Verify that attempting to truncate an empty pool does not panic and returns an empty vec
        let removed = pool.truncate_pool(SubPoolLimit { max_txs: 10, max_size: 1000 });
        assert!(removed.is_empty());

        // Verify that retrieving transactions from an empty pool yields nothing
        assert!(pool.all().next().is_none());
    }

    #[test]
    fn test_add_remove_transaction() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Add a transaction and check if it's in the pool
        let tx = f.validated_arc(MockTransaction::eip1559());
        pool.add_transaction(tx.clone(), 0);
        assert!(pool.contains(tx.id()));
        assert_eq!(pool.len(), 1);

        // Remove the transaction and ensure it's no longer in the pool
        let removed_tx = pool.remove_transaction(tx.id()).unwrap();
        assert_eq!(removed_tx.id(), tx.id());
        assert!(!pool.contains(tx.id()));
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn test_reorder_on_basefee_update() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Add two transactions with different fees
        let tx1 = f.validated_arc(MockTransaction::eip1559().inc_price());
        let tx2 = f.validated_arc(MockTransaction::eip1559().inc_price_by(20));
        pool.add_transaction(tx1.clone(), 0);
        pool.add_transaction(tx2.clone(), 0);

        // Ensure the transactions are in the correct order
        let mut best = pool.best();
        assert_eq!(best.next().unwrap().hash(), tx2.hash());
        assert_eq!(best.next().unwrap().hash(), tx1.hash());

        // Update the base fee to a value higher than tx1's fee, causing it to be removed
        let removed = pool.update_base_fee((tx1.max_fee_per_gas() + 1) as u64);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), tx1.hash());

        // Verify that only tx2 remains in the pool
        assert_eq!(pool.len(), 1);
        assert!(pool.contains(tx2.id()));
        assert!(!pool.contains(tx1.id()));
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "transaction already included")]
    fn test_handle_duplicates() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Add the same transaction twice and ensure it only appears once
        let tx = f.validated_arc(MockTransaction::eip1559());
        pool.add_transaction(tx.clone(), 0);
        assert!(pool.contains(tx.id()));
        assert_eq!(pool.len(), 1);

        // Attempt to add the same transaction again, which should be ignored
        pool.add_transaction(tx, 0);
    }

    #[test]
    fn test_update_blob_fee() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Add transactions with varying blob fees
        let tx1 = f.validated_arc(MockTransaction::eip4844().set_blob_fee(50).clone());
        let tx2 = f.validated_arc(MockTransaction::eip4844().set_blob_fee(150).clone());
        pool.add_transaction(tx1.clone(), 0);
        pool.add_transaction(tx2.clone(), 0);

        // Update the blob fee to a value that causes tx1 to be removed
        let removed = pool.update_blob_fee(100);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), tx1.hash());

        // Verify that only tx2 remains in the pool
        assert!(pool.contains(tx2.id()));
        assert!(!pool.contains(tx1.id()));
    }

    #[test]
    fn local_senders_tracking() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        // Addresses for simulated senders A, B, C
        let a = Address::with_last_byte(0x0a);
        let b = Address::with_last_byte(0x0b);
        let c = Address::with_last_byte(0x0c);

        // sender A (local) - 11+ transactions (large enough to keep limit exceeded)
        // sender B (external) - 2 transactions
        // sender C (external) - 2 transactions

        // Create transaction chains for senders A, B, C
        let a_txs = MockTransactionSet::sequential_transactions_by_sender(a, 11, TxType::Eip1559);
        let b_txs = MockTransactionSet::sequential_transactions_by_sender(b, 2, TxType::Eip1559);
        let c_txs = MockTransactionSet::sequential_transactions_by_sender(c, 2, TxType::Eip1559);

        // create local txs for sender A
        for tx in a_txs.into_vec() {
            let final_tx = Arc::new(f.validated_with_origin(crate::TransactionOrigin::Local, tx));

            pool.add_transaction(final_tx, 0);
        }

        // create external txs for senders B and C
        let remaining_txs = [b_txs.into_vec(), c_txs.into_vec()].concat();
        for tx in remaining_txs {
            let final_tx = f.validated_arc(tx);

            pool.add_transaction(final_tx, 0);
        }

        // Sanity check, ensuring everything is consistent.
        pool.assert_invariants();

        let pool_limit = SubPoolLimit { max_txs: 10, max_size: usize::MAX };
        pool.truncate_pool(pool_limit);

        let sender_a = f.ids.sender_id(&a).unwrap();
        let sender_b = f.ids.sender_id(&b).unwrap();
        let sender_c = f.ids.sender_id(&c).unwrap();

        assert_eq!(pool.get_txs_by_sender(sender_a).len(), 10);
        assert!(pool.get_txs_by_sender(sender_b).is_empty());
        assert!(pool.get_txs_by_sender(sender_c).is_empty());
    }

    #[test]
    fn test_remove_non_highest_keeps_highest() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let sender = Address::with_last_byte(0xaa);
        let txs = MockTransactionSet::dependent(sender, 0, 3, TxType::Eip1559).into_vec();
        for tx in txs {
            pool.add_transaction(f.validated_arc(tx), 0);
        }
        pool.assert_invariants();
        let sender_id = f.ids.sender_id(&sender).unwrap();
        let mid_id = TransactionId::new(sender_id, 1);
        let _ = pool.remove_transaction(&mid_id);
        let highest = pool.highest_nonce(&sender_id).unwrap();
        assert_eq!(highest.transaction.nonce(), 2);
        pool.assert_invariants();
    }

    #[test]
    fn test_cascade_removal_recomputes_highest() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let sender = Address::with_last_byte(0xbb);
        let txs = MockTransactionSet::dependent(sender, 0, 4, TxType::Eip1559).into_vec();
        for tx in txs {
            pool.add_transaction(f.validated_arc(tx), 0);
        }
        pool.assert_invariants();
        let sender_id = f.ids.sender_id(&sender).unwrap();
        let id3 = TransactionId::new(sender_id, 3);
        let _ = pool.remove_transaction(&id3);
        let highest = pool.highest_nonce(&sender_id).unwrap();
        assert_eq!(highest.transaction.nonce(), 2);
        let id2 = TransactionId::new(sender_id, 2);
        let _ = pool.remove_transaction(&id2);
        let highest = pool.highest_nonce(&sender_id).unwrap();
        assert_eq!(highest.transaction.nonce(), 1);
        pool.assert_invariants();
    }

    #[test]
    fn test_remove_only_tx_clears_highest() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let sender = Address::with_last_byte(0xcc);
        let txs = MockTransactionSet::dependent(sender, 0, 1, TxType::Eip1559).into_vec();
        for tx in txs {
            pool.add_transaction(f.validated_arc(tx), 0);
        }
        pool.assert_invariants();
        let sender_id = f.ids.sender_id(&sender).unwrap();
        let id0 = TransactionId::new(sender_id, 0);
        let _ = pool.remove_transaction(&id0);
        assert!(pool.highest_nonce(&sender_id).is_none());
        pool.assert_invariants();
    }

    #[test]
    fn removing_the_lowest_nonce_past_a_gap_keeps_the_next_one_independent() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        let t0 = MockTransaction::eip1559();
        let t1 = t0.next();
        let t2 = t1.next();
        let [v0, v1, v2] = [t0, t1, t2].map(|tx| f.validated_arc(tx));
        for tx in [&v0, &v1, &v2] {
            pool.add_transaction(tx.clone(), 0);
        }

        // A canonical update prunes the mined nonce 1 before it discards the stale nonce 0.
        pool.remove_transaction(v1.id());
        pool.remove_transaction(v0.id());
        pool.assert_invariants();
        assert_eq!(pool.best().next().map(|tx| *tx.id()), Some(*v2.id()));
    }

    #[test]
    fn update_blob_fee_keeps_transactions_that_satisfy_the_fee() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        let blob = f.validated_arc(MockTransaction::eip4844().with_blob_fee(150));
        // a transaction without blobs has no blob fee to compare
        let plain = f.validated_arc(MockTransaction::eip1559());
        for tx in [&blob, &plain] {
            pool.add_transaction(tx.clone(), 0);
        }

        assert!(pool.update_blob_fee(100).is_empty());
        assert_eq!(pool.len(), 2);
        pool.assert_invariants();
    }
}
