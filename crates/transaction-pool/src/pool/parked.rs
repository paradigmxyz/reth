use crate::{
    identifier::{SenderId, SenderMap, SenderMapEntry, SenderMapSortedValues, TransactionId},
    pool::size::SizeTracker,
    PoolTransaction, SubPoolLimit, ValidPoolTransaction, TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER,
};
use smallvec::SmallVec;
use std::{
    cmp::Ordering,
    collections::{btree_map, BTreeMap, BTreeSet},
    ops::Deref,
    sync::Arc,
};

/// Threshold above which a sender's parked transactions spill from inline `SmallVec` storage to a
/// `BTreeMap` so insertion and removal remain `O(log n)` for accounts with many transactions.
const PARKED_SENDER_TREE_THRESHOLD: usize = 64;
/// Maximum number of per-sender `Vec` buffers retained in `ParkedPool::vec_pool` for reuse.
const MAX_RECYCLED_PARKED_VECS: usize = 2048;

/// Transactions for a single sender inside a [`ParkedPool`], sorted by ascending nonce.
#[derive(Debug, Clone)]
enum ParkedSenderTxs<T: ParkedOrd> {
    Single(ParkedPoolTransaction<T>),
    Multi(Vec<ParkedPoolTransaction<T>>),
    Tree(BTreeMap<u64, ParkedPoolTransaction<T>>),
}

impl<T: ParkedOrd> Default for ParkedSenderTxs<T> {
    fn default() -> Self {
        Self::Multi(Vec::new())
    }
}

#[inline]
fn take_parked_vec<T: ParkedOrd>(
    pool: &mut Vec<Vec<ParkedPoolTransaction<T>>>,
    min_cap: usize,
) -> Vec<ParkedPoolTransaction<T>> {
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
fn recycle_parked_vec<T: ParkedOrd>(
    pool: &mut Vec<Vec<ParkedPoolTransaction<T>>>,
    mut v: Vec<ParkedPoolTransaction<T>>,
) {
    let cap = v.capacity();
    if cap > 0 && cap <= PARKED_SENDER_TREE_THRESHOLD && pool.len() < MAX_RECYCLED_PARKED_VECS {
        v.clear();
        pool.push(v);
    }
}

impl<T: ParkedOrd> ParkedSenderTxs<T> {
    #[inline]
    const fn single(tx: ParkedPoolTransaction<T>) -> Self {
        Self::Single(tx)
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
    fn last_nonce(&self) -> Option<u64> {
        match self {
            Self::Single(e) => Some(e.nonce),
            Self::Multi(txs) => txs.last().map(|e| e.nonce),
            Self::Tree(map) => map.keys().next_back().copied(),
        }
    }

    #[inline]
    fn push_back(
        &mut self,
        tx: ParkedPoolTransaction<T>,
        vec_pool: &mut Vec<Vec<ParkedPoolTransaction<T>>>,
    ) {
        match self {
            Self::Single(_) => {
                let mut v = take_parked_vec(vec_pool, 8);
                if let Self::Single(first) = std::mem::replace(self, Self::Multi(Vec::new())) {
                    v.push(first);
                }
                v.push(tx);
                *self = Self::Multi(v);
            }
            Self::Multi(txs) => {
                txs.push(tx);
                if txs.len() > PARKED_SENDER_TREE_THRESHOLD {
                    let map = txs.drain(..).map(|item| (item.nonce, item)).collect();
                    recycle_parked_vec(vec_pool, std::mem::take(txs));
                    *self = Self::Tree(map);
                }
            }
            Self::Tree(map) => {
                map.insert(tx.nonce, tx);
            }
        }
    }

    #[inline]
    fn find_inline(txs: &[ParkedPoolTransaction<T>], nonce: u64) -> Result<usize, usize> {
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
        txs.binary_search_by_key(&nonce, |tx| tx.nonce)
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
    fn get(&self, nonce: u64) -> Option<&ParkedPoolTransaction<T>> {
        match self {
            Self::Single(e) => (e.nonce == nonce).then_some(e),
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|i| &txs[i]),
            Self::Tree(map) => map.get(&nonce),
        }
    }

    #[inline]
    fn get_mut(&mut self, nonce: u64) -> Option<&mut ParkedPoolTransaction<T>> {
        match self {
            Self::Single(e) => (e.nonce == nonce).then_some(e),
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|i| &mut txs[i]),
            Self::Tree(map) => map.get_mut(&nonce),
        }
    }

    fn insert(
        &mut self,
        tx: ParkedPoolTransaction<T>,
        vec_pool: &mut Vec<Vec<ParkedPoolTransaction<T>>>,
    ) {
        let nonce = tx.nonce;
        match self {
            Self::Single(e) => match nonce.cmp(&e.nonce) {
                Ordering::Equal => *e = tx,
                Ordering::Greater => {
                    let mut v = take_parked_vec(vec_pool, 8);
                    if let Self::Single(first) = std::mem::replace(self, Self::Multi(Vec::new())) {
                        v.push(first);
                    }
                    v.push(tx);
                    *self = Self::Multi(v);
                }
                Ordering::Less => {
                    let mut v = take_parked_vec(vec_pool, 8);
                    v.push(tx);
                    if let Self::Single(second) = std::mem::replace(self, Self::Multi(Vec::new())) {
                        v.push(second);
                    }
                    *self = Self::Multi(v);
                }
            },
            Self::Multi(txs) => match Self::find_inline(txs, nonce) {
                Ok(idx) => {
                    txs[idx] = tx;
                }
                Err(idx) => {
                    txs.insert(idx, tx);
                    if txs.len() > PARKED_SENDER_TREE_THRESHOLD {
                        let map = txs.drain(..).map(|item| (item.nonce, item)).collect();
                        recycle_parked_vec(vec_pool, std::mem::take(txs));
                        *self = Self::Tree(map);
                    }
                }
            },
            Self::Tree(map) => {
                map.insert(nonce, tx);
            }
        }
    }

    #[inline]
    fn remove(&mut self, nonce: u64) -> Option<ParkedPoolTransaction<T>> {
        match self {
            Self::Single(e) => {
                if e.nonce == nonce &&
                    let Self::Single(e) = std::mem::replace(self, Self::Multi(Vec::new()))
                {
                    return Some(e)
                }
                None
            }
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|i| txs.remove(i)),
            Self::Tree(map) => map.remove(&nonce),
        }
    }

    #[inline]
    fn pop_last(&mut self) -> Option<ParkedPoolTransaction<T>> {
        match self {
            Self::Single(_) => {
                if let Self::Single(e) = std::mem::replace(self, Self::Multi(Vec::new())) {
                    return Some(e)
                }
                None
            }
            Self::Multi(txs) => txs.pop(),
            Self::Tree(map) => map.pop_last().map(|(_, tx)| tx),
        }
    }

    fn iter(&self) -> ParkedSenderTxsIter<'_, T> {
        match self {
            Self::Single(e) => ParkedSenderTxsIter::Inline(std::slice::from_ref(e).iter()),
            Self::Multi(txs) => ParkedSenderTxsIter::Inline(txs.iter()),
            Self::Tree(map) => ParkedSenderTxsIter::Tree(map.values()),
        }
    }
}

enum ParkedSenderTxsIter<'a, T: ParkedOrd> {
    Empty,
    Inline(std::slice::Iter<'a, ParkedPoolTransaction<T>>),
    Tree(btree_map::Values<'a, u64, ParkedPoolTransaction<T>>),
}

impl<'a, T: ParkedOrd> Iterator for ParkedSenderTxsIter<'a, T> {
    type Item = &'a ParkedPoolTransaction<T>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Inline(iter) => iter.next(),
            Self::Tree(iter) => iter.next(),
        }
    }
}

/// Exact-size iterator over all transactions in a [`ParkedPool`].
struct ParkedAllIter<'a, T: ParkedOrd> {
    senders: SenderMapSortedValues<'a, ParkedSender<T>>,
    current: ParkedSenderTxsIter<'a, T>,
    remaining: usize,
}

impl<'a, T: ParkedOrd> Iterator for ParkedAllIter<'a, T> {
    type Item = Arc<ValidPoolTransaction<T::Transaction>>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(tx) = self.current.next() {
                self.remaining -= 1;
                return Some(tx.transaction.clone().into())
            }
            let next_sender = self.senders.next()?;
            self.current = next_sender.txs.iter();
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<T: ParkedOrd> ExactSizeIterator for ParkedAllIter<'_, T> {
    #[inline]
    fn len(&self) -> usize {
        self.remaining
    }
}

/// Per-sender state in a [`ParkedPool`].
#[derive(Debug, Clone)]
struct ParkedSender<T: ParkedOrd> {
    /// Number of transactions tracked for this sender.
    count: u64,
    /// Latest submission id assigned to a transaction from this sender.
    last_submission_id: u64,
    /// All parked transactions of this sender, sorted by ascending nonce.
    txs: ParkedSenderTxs<T>,
}

/// A pool of transactions that are currently parked and are waiting for external changes (e.g.
/// basefee, ancestor transactions, balance) that eventually move the transaction into the pending
/// pool.
///
/// Note: This type is generic over [`ParkedPool`] which enforces that the underlying transaction
/// type is [`ValidPoolTransaction`] wrapped in an [Arc].
#[derive(Debug, Clone)]
pub struct ParkedPool<T: ParkedOrd> {
    /// Keeps track of transactions inserted in the pool.
    ///
    /// This way we can determine when transactions were submitted to the pool.
    submission_id: u64,
    /// _All_ transactions currently inside the pool grouped by sender, alongside each sender's
    /// count and latest submission id.
    by_sender: SenderMap<ParkedSender<T>>,
    /// Total number of transactions currently inside the pool.
    len: usize,
    /// Lazily-built index of each sender's last submission id, built only when truncation is
    /// needed.
    ///
    /// Sorted in reverse order, so the last (highest) submission id is first, and the
    /// lowest (oldest) is the last.
    last_sender_submission: Option<BTreeSet<SubmissionSenderId>>,
    /// Keeps track of the size of this pool.
    ///
    /// See also [`reth_primitives_traits::InMemorySize::size`].
    size_of: SizeTracker,
    /// Bounded freelist of recycled per-sender `Vec` buffers to avoid malloc/free churn on mass
    /// promotions and demotions.
    vec_pool: Vec<Vec<ParkedPoolTransaction<T>>>,
}

// === impl ParkedPool ===

impl<T: ParkedOrd> ParkedPool<T> {
    /// Adds a new transactions to the pending queue.
    pub fn add_transaction(&mut self, tx: Arc<ValidPoolTransaction<T::Transaction>>) {
        let id = *tx.id();
        debug_assert!(
            !self.contains(&id),
            "transaction already included {:?}",
            self.get(&id).unwrap().transaction.transaction
        );
        let sender = id.sender;
        let nonce = id.nonce;
        let submission_id = self.next_id();

        // keep track of size
        self.size_of += tx.size();
        self.len += 1;

        let max_fee_per_gas_sat = tx.max_fee_per_gas().min(u64::MAX as u128) as u64;
        let transaction = ParkedPoolTransaction {
            submission_id,
            nonce,
            max_fee_per_gas_sat,
            transaction: tx.into(),
        };
        match self.by_sender.entry(sender) {
            SenderMapEntry::Occupied(mut entry) => {
                let s = entry.get_mut();
                if let Some(set) = &mut self.last_sender_submission {
                    set.remove(&SubmissionSenderId::new(sender, s.last_submission_id));
                    set.insert(SubmissionSenderId::new(sender, submission_id));
                }
                s.count += 1;
                s.last_submission_id = submission_id;
                s.txs.insert(transaction, &mut self.vec_pool);
            }
            SenderMapEntry::Vacant(entry) => {
                if let Some(set) = &mut self.last_sender_submission {
                    set.insert(SubmissionSenderId::new(sender, submission_id));
                }
                entry.insert(ParkedSender {
                    count: 1,
                    last_submission_id: submission_id,
                    txs: ParkedSenderTxs::single(transaction),
                });
            }
        }
    }

    /// Replaces an existing transaction at the same [`TransactionId`] in a single `by_sender`
    /// lookup without removing/re-inserting the sender entry.
    pub(crate) fn replace_transaction(&mut self, tx: Arc<ValidPoolTransaction<T::Transaction>>) {
        let id = *tx.id();
        let sender = id.sender;
        let nonce = id.nonce;
        let new_size = tx.size();
        let max_fee_per_gas_sat = tx.max_fee_per_gas().min(u64::MAX as u128) as u64;
        if let Some(s) = self.by_sender.get_mut(&sender) &&
            let Some(slot) = s.txs.get_mut(nonce)
        {
            let submission_id = self.submission_id;
            self.submission_id = self.submission_id.wrapping_add(1);
            let old_size = slot.transaction.size();
            if new_size >= old_size {
                self.size_of += new_size - old_size;
            } else {
                self.size_of -= old_size - new_size;
            }
            *slot = ParkedPoolTransaction {
                submission_id,
                nonce,
                max_fee_per_gas_sat,
                transaction: tx.into(),
            };
            if let Some(set) = &mut self.last_sender_submission {
                set.remove(&SubmissionSenderId::new(sender, s.last_submission_id));
                set.insert(SubmissionSenderId::new(sender, submission_id));
            }
            s.last_submission_id = submission_id;
            return
        }
        self.add_transaction(tx);
    }

    /// Increments the count of transactions for the given sender and updates the tracked submission
    /// id.
    #[cfg(test)]
    fn add_sender_count(&mut self, sender: SenderId, submission_id: u64) {
        match self.by_sender.entry(sender) {
            SenderMapEntry::Occupied(mut entry) => {
                let value = entry.get_mut();
                if let Some(set) = &mut self.last_sender_submission {
                    set.remove(&SubmissionSenderId::new(sender, value.last_submission_id));
                }
                value.count += 1;
                value.last_submission_id = submission_id;
            }
            SenderMapEntry::Vacant(entry) => {
                entry.insert(ParkedSender {
                    count: 1,
                    last_submission_id: submission_id,
                    txs: ParkedSenderTxs::default(),
                });
            }
        }
        if let Some(set) = &mut self.last_sender_submission {
            set.insert(SubmissionSenderId::new(sender, submission_id));
        }
    }

    /// Decrements the count of transactions for the given sender.
    ///
    /// If the count reaches zero, the sender is removed from the map.
    #[cfg(test)]
    fn remove_sender_count(&mut self, sender_id: SenderId) {
        let removed_sender = match self.by_sender.entry(sender_id) {
            SenderMapEntry::Occupied(mut entry) => {
                let value = entry.get_mut();
                value.count -= 1;
                if value.count == 0 {
                    entry.remove()
                } else {
                    return
                }
            }
            SenderMapEntry::Vacant(_) => {
                unreachable!("sender count not found {:?}", sender_id);
            }
        };

        if let Some(set) = &mut self.last_sender_submission {
            assert!(
                set.remove(&SubmissionSenderId::new(sender_id, removed_sender.last_submission_id)),
                "last sender transaction not found {sender_id:?}"
            );
        }
    }

    /// Drops the lazily-built sender submission index so bulk updates (such as canonical state
    /// changes) don't pay to maintain it unless eviction is needed.
    pub(crate) fn clear_ordered(&mut self) {
        self.last_sender_submission = None;
    }

    /// Returns an iterator over all transactions in the pool in ascending `TransactionId` order.
    pub(crate) fn all(
        &self,
    ) -> impl ExactSizeIterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        ParkedAllIter {
            senders: self.by_sender.sorted_values(),
            current: ParkedSenderTxsIter::Empty,
            remaining: self.len,
        }
    }

    /// Removes the transaction from the pool
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(id.sender) else {
            return None
        };
        if matches!(&entry.get().txs, ParkedSenderTxs::Single(e) if e.nonce == id.nonce) {
            let removed_sender = entry.remove();
            let ParkedSenderTxs::Single(tx) = removed_sender.txs else { unreachable!() };
            self.len -= 1;
            self.size_of -= tx.transaction.size();
            if let Some(set) = &mut self.last_sender_submission {
                assert!(
                    set.remove(&SubmissionSenderId::new(
                        id.sender,
                        removed_sender.last_submission_id
                    )),
                    "last sender transaction not found {:?}",
                    id.sender
                );
            }
            return Some(tx.transaction.into())
        }
        let tx = entry.get_mut().txs.remove(id.nonce)?;
        self.len -= 1;
        self.size_of -= tx.transaction.size();

        let s = entry.get_mut();
        s.count -= 1;
        if s.count == 0 {
            let removed_sender = entry.remove();
            if let ParkedSenderTxs::Multi(v) = removed_sender.txs {
                recycle_parked_vec(&mut self.vec_pool, v);
            }
            if let Some(set) = &mut self.last_sender_submission {
                assert!(
                    set.remove(&SubmissionSenderId::new(
                        id.sender,
                        removed_sender.last_submission_id
                    )),
                    "last sender transaction not found {:?}",
                    id.sender
                );
            }
        }
        Some(tx.transaction.into())
    }

    /// Removes all transactions belonging to `sender` in a single `by_sender` lookup.
    pub(crate) fn remove_sender(&mut self, sender: SenderId) {
        let Some(removed_sender) = self.by_sender.remove(&sender) else { return };
        self.len -= removed_sender.count as usize;
        for tx in removed_sender.txs.iter() {
            self.size_of -= tx.transaction.size();
        }
        if let ParkedSenderTxs::Multi(v) = removed_sender.txs {
            recycle_parked_vec(&mut self.vec_pool, v);
        }
        if let Some(set) = &mut self.last_sender_submission {
            assert!(
                set.remove(&SubmissionSenderId::new(sender, removed_sender.last_submission_id)),
                "last sender transaction not found {:?}",
                sender
            );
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
        let whole_match = match &entry.get().txs {
            ParkedSenderTxs::Single(e) => {
                (nonces.len() == 1 && e.nonce == nonces[0]) ||
                    nonces.binary_search(&e.nonce).is_ok()
            }
            ParkedSenderTxs::Multi(txs) => {
                txs.len() == nonces.len() && txs.iter().zip(nonces).all(|(e, &n)| e.nonce == n)
            }
            ParkedSenderTxs::Tree(map) => {
                map.len() == nonces.len() && map.keys().zip(nonces).all(|(&k, &n)| k == n)
            }
        };
        if whole_match {
            let removed_sender = entry.remove();
            self.len -= removed_sender.count as usize;
            if let Some(set) = &mut self.last_sender_submission {
                assert!(
                    set.remove(&SubmissionSenderId::new(sender, removed_sender.last_submission_id)),
                    "last sender transaction not found {:?}",
                    sender
                );
            }
            match removed_sender.txs {
                ParkedSenderTxs::Single(tx) => {
                    self.size_of -= tx.transaction.size();
                    out.push(tx.transaction.into());
                }
                ParkedSenderTxs::Multi(txs) => {
                    for tx in &txs {
                        self.size_of -= tx.transaction.size();
                        out.push(Arc::clone(&tx.transaction));
                    }
                    recycle_parked_vec(&mut self.vec_pool, txs);
                }
                ParkedSenderTxs::Tree(map) => {
                    for tx in map.into_values() {
                        self.size_of -= tx.transaction.size();
                        out.push(tx.transaction.into());
                    }
                }
            }
            return
        }

        let s = entry.get_mut();
        let mut removed_count = 0usize;
        match &mut s.txs {
            ParkedSenderTxs::Single(_) => return,
            ParkedSenderTxs::Multi(txs) => {
                let tlen = txs.len();
                let nlen = nonces.len();
                let is_suffix = nlen <= tlen &&
                    txs[tlen - nlen..].iter().zip(nonces).all(|(e, &n)| e.nonce == n);
                if is_suffix {
                    for e in txs.drain(tlen - nlen..) {
                        self.size_of -= e.transaction.size();
                        removed_count += 1;
                        out.push(e.transaction.into());
                    }
                } else if nlen <= tlen && txs[..nlen].iter().zip(nonces).all(|(e, &n)| e.nonce == n)
                {
                    for e in txs.drain(..nlen) {
                        self.size_of -= e.transaction.size();
                        removed_count += 1;
                        out.push(e.transaction.into());
                    }
                } else {
                    let mut ni = 0usize;
                    let mut kept = take_parked_vec(&mut self.vec_pool, tlen.saturating_sub(nlen));
                    for e in txs.drain(..) {
                        while ni < nlen && nonces[ni] < e.nonce {
                            ni += 1;
                        }
                        if ni < nlen && nonces[ni] == e.nonce {
                            ni += 1;
                            self.size_of -= e.transaction.size();
                            removed_count += 1;
                            out.push(e.transaction.into());
                        } else {
                            kept.push(e);
                        }
                    }
                    let old = std::mem::replace(txs, kept);
                    recycle_parked_vec(&mut self.vec_pool, old);
                }
            }
            ParkedSenderTxs::Tree(map) => {
                for &nonce in nonces {
                    if let Some(tx) = map.remove(&nonce) {
                        self.size_of -= tx.transaction.size();
                        removed_count += 1;
                        out.push(tx.transaction.into());
                    }
                }
            }
        }
        self.len -= removed_count;
        s.count -= removed_count as u64;
        if s.count == 0 {
            let removed_sender = entry.remove();
            if let ParkedSenderTxs::Multi(v) = removed_sender.txs {
                recycle_parked_vec(&mut self.vec_pool, v);
            }
            if let Some(set) = &mut self.last_sender_submission {
                assert!(
                    set.remove(&SubmissionSenderId::new(sender, removed_sender.last_submission_id)),
                    "last sender transaction not found {:?}",
                    sender
                );
            }
        }
    }

    /// Adds a sorted batch of transactions belonging to `sender` in a single `by_sender` lookup.
    pub(crate) fn add_sender_transactions(
        &mut self,
        sender: SenderId,
        txs: &mut SmallVec<[Arc<ValidPoolTransaction<T::Transaction>>; 8]>,
    ) {
        if txs.is_empty() {
            return
        }
        let count = txs.len();
        self.len += count;
        let vec_pool = &mut self.vec_pool;
        match self.by_sender.entry(sender) {
            SenderMapEntry::Vacant(entry) => {
                let mut last_sub = 0u64;
                let sender_txs = if count == 1 {
                    let tx = txs.pop().unwrap();
                    let nonce = tx.nonce();
                    self.size_of += tx.size();
                    let submission_id = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    last_sub = submission_id;
                    let max_fee_per_gas_sat = tx.max_fee_per_gas().min(u64::MAX as u128) as u64;
                    ParkedSenderTxs::Single(ParkedPoolTransaction {
                        submission_id,
                        nonce,
                        max_fee_per_gas_sat,
                        transaction: tx.into(),
                    })
                } else if count > PARKED_SENDER_TREE_THRESHOLD {
                    let mut map = BTreeMap::new();
                    for tx in txs.drain(..) {
                        let nonce = tx.nonce();
                        self.size_of += tx.size();
                        let submission_id = self.submission_id;
                        self.submission_id = self.submission_id.wrapping_add(1);
                        last_sub = submission_id;
                        let max_fee_per_gas_sat = tx.max_fee_per_gas().min(u64::MAX as u128) as u64;
                        map.insert(
                            nonce,
                            ParkedPoolTransaction {
                                submission_id,
                                nonce,
                                max_fee_per_gas_sat,
                                transaction: tx.into(),
                            },
                        );
                    }
                    ParkedSenderTxs::Tree(map)
                } else {
                    let mut vec = take_parked_vec(vec_pool, count.max(8));
                    for tx in txs.drain(..) {
                        let nonce = tx.nonce();
                        self.size_of += tx.size();
                        let submission_id = self.submission_id;
                        self.submission_id = self.submission_id.wrapping_add(1);
                        last_sub = submission_id;
                        let max_fee_per_gas_sat = tx.max_fee_per_gas().min(u64::MAX as u128) as u64;
                        vec.push(ParkedPoolTransaction {
                            submission_id,
                            nonce,
                            max_fee_per_gas_sat,
                            transaction: tx.into(),
                        });
                    }
                    ParkedSenderTxs::Multi(vec)
                };
                if let Some(set) = &mut self.last_sender_submission {
                    set.insert(SubmissionSenderId::new(sender, last_sub));
                }
                entry.insert(ParkedSender {
                    count: count as u64,
                    last_submission_id: last_sub,
                    txs: sender_txs,
                });
            }
            SenderMapEntry::Occupied(mut entry) => {
                let s = entry.get_mut();
                let old_sub = s.last_submission_id;
                let mut last_sub = old_sub;
                let append_only = s.txs.last_nonce().is_none_or(|last| txs[0].nonce() > last);
                if let ParkedSenderTxs::Multi(vec) = &mut s.txs {
                    vec.reserve(count);
                }
                for tx in txs.drain(..) {
                    let nonce = tx.nonce();
                    self.size_of += tx.size();
                    let submission_id = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    last_sub = submission_id;
                    let max_fee_per_gas_sat = tx.max_fee_per_gas().min(u64::MAX as u128) as u64;
                    let pt = ParkedPoolTransaction {
                        submission_id,
                        nonce,
                        max_fee_per_gas_sat,
                        transaction: tx.into(),
                    };
                    if append_only {
                        s.txs.push_back(pt, vec_pool);
                    } else {
                        s.txs.insert(pt, vec_pool);
                    }
                }
                s.count += count as u64;
                s.last_submission_id = last_sub;
                if let Some(set) = &mut self.last_sender_submission {
                    set.remove(&SubmissionSenderId::new(sender, old_sub));
                    set.insert(SubmissionSenderId::new(sender, last_sub));
                }
            }
        }
    }

    /// Retrieves transactions by sender, using `SmallVec` to efficiently handle up to
    /// `TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER` transactions.
    pub(crate) fn get_txs_by_sender(
        &self,
        sender: SenderId,
    ) -> SmallVec<[TransactionId; TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER]> {
        let Some(entry) = self.by_sender.get(&sender) else { return SmallVec::new() };
        entry.txs.iter().map(|tx| TransactionId::new(sender, tx.nonce)).collect()
    }

    /// Returns an iterator over all transactions for the given sender.
    pub(crate) fn txs_by_sender(
        &self,
        sender: SenderId,
    ) -> impl Iterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        let iter = match self.by_sender.get(&sender) {
            Some(entry) => entry.txs.iter(),
            None => ParkedSenderTxsIter::Empty,
        };
        iter.map(|tx| Arc::clone(&tx.transaction))
    }

    #[cfg(test)]
    pub(crate) fn get_senders_by_submission_id(&self) -> impl Iterator<Item = SubmissionSenderId> {
        let set: BTreeSet<SubmissionSenderId> = match &self.last_sender_submission {
            Some(set) => set.clone(),
            None => self
                .by_sender
                .iter()
                .map(|(&sender_id, s)| SubmissionSenderId::new(sender_id, s.last_submission_id))
                .collect(),
        };
        set.into_iter()
    }

    /// Truncates the pool by removing transactions, until the given [`SubPoolLimit`] has been met.
    ///
    /// This is done by first ordering senders by the last time they have submitted a transaction
    ///
    /// Uses sender ids sorted by each sender's last submission id. Senders with older last
    /// submission ids are first. Note that _last_ submission ids are the newest submission id for
    /// that sender, so this sorts senders by the last time they submitted a transaction in
    /// descending order. Senders that have least recently submitted a transaction are first.
    ///
    /// Then, for each sender, all transactions for that sender are removed, until the pool limits
    /// have been met.
    ///
    /// Any removed transactions are returned.
    pub fn truncate_pool(
        &mut self,
        limit: SubPoolLimit,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        if !self.exceeds(&limit) {
            // if we are below the limits, we don't need to drop anything
            return Vec::new()
        }

        let mut removed = Vec::with_capacity(limit.tx_excess(self.len()).unwrap_or(1));

        if self.last_sender_submission.is_none() {
            self.last_sender_submission = Some(
                self.by_sender
                    .iter()
                    .map(|(&sender_id, s)| SubmissionSenderId::new(sender_id, s.last_submission_id))
                    .collect(),
            );
        }

        while limit.is_exceeded(self.len(), self.size()) {
            let Some(oldest) = self.last_sender_submission.as_ref().and_then(|s| s.last()).copied()
            else {
                break
            };
            let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(oldest.sender_id) else {
                unreachable!("sender in last_sender_submission must exist in by_sender");
            };

            // Drop transactions from this sender until the pool is under limits
            while let Some(tx) = entry.get_mut().txs.pop_last() {
                self.len -= 1;
                self.size_of -= tx.transaction.size();
                entry.get_mut().count -= 1;
                removed.push(tx.transaction.into());
                if !limit.is_exceeded(self.len, self.size_of.into()) {
                    break
                }
            }
            if entry.get().count == 0 {
                if let ParkedSenderTxs::Multi(v) = entry.remove().txs {
                    recycle_parked_vec(&mut self.vec_pool, v);
                }
                self.last_sender_submission.as_mut().unwrap().pop_last();
            }
        }

        removed
    }

    const fn next_id(&mut self) -> u64 {
        let id = self.submission_id;
        self.submission_id = self.submission_id.wrapping_add(1);
        id
    }

    /// The reported size of all transactions in this pool.
    pub(crate) fn size(&self) -> usize {
        self.size_of.into()
    }

    /// Number of transactions in the entire pool
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    /// Returns true if the pool exceeds the given limit
    #[inline]
    pub(crate) fn exceeds(&self, limit: &SubPoolLimit) -> bool {
        limit.is_exceeded(self.len(), self.size())
    }

    /// Returns whether the pool is empty
    #[cfg(test)]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns `true` if the transaction with the given id is already included in this pool.
    pub(crate) fn contains(&self, id: &TransactionId) -> bool {
        self.by_sender.get(&id.sender).is_some_and(|s| s.txs.contains_nonce(id.nonce))
    }

    /// Retrieves a transaction with the given ID from the pool, if it exists.
    fn get(&self, id: &TransactionId) -> Option<&ParkedPoolTransaction<T>> {
        self.by_sender.get(&id.sender)?.txs.get(id.nonce)
    }

    /// Asserts that all subpool invariants
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        let mut total_len = 0usize;
        let mut total_size = 0usize;
        for (&sender, entry) in &self.by_sender {
            assert!(!entry.txs.is_empty(), "empty sender entry in ParkedPool for {sender:?}");
            assert_eq!(entry.count as usize, entry.txs.len(), "sender count mismatch");
            if let ParkedSenderTxs::Tree(map) = &entry.txs {
                for (&key_nonce, tx) in map {
                    assert_eq!(key_nonce, tx.nonce, "ParkedPool tree key mismatch");
                }
            }
            let mut prev_nonce: Option<u64> = None;
            for tx in entry.txs.iter() {
                assert_eq!(tx.transaction.sender_id(), sender, "ParkedPool sender mismatch");
                assert_eq!(tx.nonce, tx.transaction.nonce(), "ParkedPool nonce mismatch");
                if let Some(prev) = prev_nonce {
                    assert!(tx.nonce > prev, "non-ascending nonces in ParkedPool");
                }
                prev_nonce = Some(tx.nonce);
                total_len += 1;
                total_size += tx.transaction.size();
            }
            if let Some(set) = &self.last_sender_submission {
                assert!(
                    set.contains(&SubmissionSenderId::new(sender, entry.last_submission_id)),
                    "ParkedPool sender missing from last_sender_submission for {sender:?}"
                );
            }
        }
        assert_eq!(total_len, self.len, "ParkedPool len mismatch");
        assert_eq!(total_size, self.size(), "ParkedPool size mismatch");
        if let Some(set) = &self.last_sender_submission {
            assert_eq!(
                set.len(),
                self.by_sender.len(),
                "last_sender_submission.len() != by_sender.len()"
            );
        }
    }
}

impl<T: PoolTransaction> ParkedPool<BasefeeOrd<T>> {
    /// Returns all transactions that satisfy the given basefee.
    ///
    /// Note: this does _not_ remove the transactions
    pub(crate) fn satisfy_base_fee_transactions(
        &self,
        basefee: u64,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut txs = Vec::new();
        let sorted = self.by_sender.for_each_sorted(|_, sender| {
            for tx in sender.txs.iter() {
                if tx.max_fee_per_gas_sat < basefee {
                    break
                }
                txs.push(Arc::clone(&tx.transaction));
            }
        });
        if !sorted && txs.len() > 1 {
            txs.sort_unstable_by_key(|tx| *tx.id());
        }
        txs
    }

    /// Removes all transactions from this subpool that can afford the given basefee,
    /// invoking the provided handler for each transaction as it is removed.
    ///
    /// This method enforces the basefee constraint by identifying transactions that now
    /// satisfy the basefee requirement (typically after a basefee decrease) and processing
    /// them via the provided transaction handler closure.
    ///
    /// Respects per-sender nonce ordering: if the lowest-nonce transaction for a sender
    /// still cannot afford the basefee, higher-nonce transactions from that sender are skipped.
    ///
    /// Note: the transactions are not returned in a particular order.
    pub(crate) fn enforce_basefee_with<F>(&mut self, basefee: u64, mut tx_handler: F)
    where
        F: FnMut(Arc<ValidPoolTransaction<T>>),
    {
        let mut promoted: Vec<Arc<ValidPoolTransaction<T>>> = Vec::new();
        let len = &mut self.len;
        let size_of = &mut self.size_of;
        let last_sender_submission = &mut self.last_sender_submission;
        let vec_pool = &mut self.vec_pool;

        self.by_sender.retain(|&sender_id, sender| {
            let mut take_count = 0usize;
            for tx in sender.txs.iter() {
                if tx.max_fee_per_gas_sat < basefee {
                    break
                }
                take_count += 1;
            }
            if take_count == 0 {
                return true
            }
            match &mut sender.txs {
                ParkedSenderTxs::Single(_) => {
                    if let ParkedSenderTxs::Single(tx) =
                        std::mem::replace(&mut sender.txs, ParkedSenderTxs::Multi(Vec::new()))
                    {
                        *len -= 1;
                        *size_of -= tx.transaction.size();
                        sender.count -= 1;
                        promoted.push(tx.transaction.into());
                    }
                }
                ParkedSenderTxs::Multi(txs) => {
                    for tx in txs.drain(..take_count) {
                        *len -= 1;
                        *size_of -= tx.transaction.size();
                        sender.count -= 1;
                        promoted.push(tx.transaction.into());
                    }
                }
                ParkedSenderTxs::Tree(map) => {
                    for _ in 0..take_count {
                        if let Some((_, tx)) = map.pop_first() {
                            *len -= 1;
                            *size_of -= tx.transaction.size();
                            sender.count -= 1;
                            promoted.push(tx.transaction.into());
                        }
                    }
                }
            }
            if sender.count == 0 {
                if let ParkedSenderTxs::Multi(v) =
                    std::mem::replace(&mut sender.txs, ParkedSenderTxs::Multi(Vec::new()))
                {
                    recycle_parked_vec(vec_pool, v);
                }
                if let Some(set) = last_sender_submission {
                    assert!(
                        set.remove(&SubmissionSenderId::new(sender_id, sender.last_submission_id)),
                        "last sender transaction not found {:?}",
                        sender_id
                    );
                }
                false
            } else {
                true
            }
        });

        if promoted.len() > 1 {
            promoted.sort_unstable_by_key(|tx| *tx.id());
        }
        for tx in promoted {
            tx_handler(tx);
        }
    }

    /// Removes all transactions and their dependent transaction from the subpool that no longer
    /// satisfy the given basefee.
    ///
    /// Legacy method maintained for compatibility with read-only queries.
    /// For basefee enforcement, prefer `enforce_basefee_with` for better performance.
    ///
    /// Note: the transactions are not returned in a particular order.
    #[cfg(test)]
    pub(crate) fn enforce_basefee(&mut self, basefee: u64) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut removed = Vec::new();
        self.enforce_basefee_with(basefee, |tx| {
            removed.push(tx);
        });
        removed
    }
}

impl<T: ParkedOrd> Default for ParkedPool<T> {
    fn default() -> Self {
        Self {
            submission_id: 0,
            by_sender: Default::default(),
            len: 0,
            last_sender_submission: None,
            size_of: Default::default(),
            vec_pool: Vec::new(),
        }
    }
}

/// Represents a transaction in this pool.
#[derive(Debug)]
struct ParkedPoolTransaction<T: ParkedOrd> {
    /// Identifier that tags when transaction was submitted in the pool.
    submission_id: u64,
    /// Cached nonce for inline binary search without dereferencing the transaction `Arc`.
    nonce: u64,
    /// Saturated `max_fee_per_gas` (`min(max_fee_per_gas, u64::MAX)`) for inline fee checks.
    max_fee_per_gas_sat: u64,
    /// Actual transaction.
    transaction: T,
}

impl<T: ParkedOrd> Clone for ParkedPoolTransaction<T> {
    fn clone(&self) -> Self {
        Self {
            submission_id: self.submission_id,
            nonce: self.nonce,
            max_fee_per_gas_sat: self.max_fee_per_gas_sat,
            transaction: self.transaction.clone(),
        }
    }
}

impl<T: ParkedOrd> Eq for ParkedPoolTransaction<T> {}

impl<T: ParkedOrd> PartialEq<Self> for ParkedPoolTransaction<T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<T: ParkedOrd> PartialOrd<Self> for ParkedPoolTransaction<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: ParkedOrd> Ord for ParkedPoolTransaction<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        // This compares by the transactions first, and only if two tx are equal this compares
        // the unique `submission_id`.
        // "better" transactions are Greater
        self.transaction
            .cmp(&other.transaction)
            .then_with(|| other.submission_id.cmp(&self.submission_id))
    }
}

/// Includes a [`SenderId`] and `submission_id`. This is used to sort senders by their last
/// submission id.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub(crate) struct SubmissionSenderId {
    /// The sender id
    pub(crate) sender_id: SenderId,
    /// The submission id
    pub(crate) submission_id: u64,
}

impl SubmissionSenderId {
    /// Creates a new [`SubmissionSenderId`] based on the [`SenderId`] and `submission_id`.
    const fn new(sender_id: SenderId, submission_id: u64) -> Self {
        Self { sender_id, submission_id }
    }
}

impl Ord for SubmissionSenderId {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse ordering for `submission_id`
        other.submission_id.cmp(&self.submission_id)
    }
}

impl PartialOrd for SubmissionSenderId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Helper trait used for custom `Ord` wrappers around a transaction.
///
/// This is effectively a wrapper for `Arc<ValidPoolTransaction>` with custom `Ord` implementation.
pub trait ParkedOrd:
    Ord
    + Clone
    + From<Arc<ValidPoolTransaction<Self::Transaction>>>
    + Into<Arc<ValidPoolTransaction<Self::Transaction>>>
    + Deref<Target = Arc<ValidPoolTransaction<Self::Transaction>>>
{
    /// The wrapper transaction type.
    type Transaction: PoolTransaction;
}

/// Helper macro to implement necessary conversions for `ParkedOrd` trait
macro_rules! impl_ord_wrapper {
    ($name:ident) => {
        impl<T: PoolTransaction> Clone for $name<T> {
            fn clone(&self) -> Self {
                Self(self.0.clone())
            }
        }

        impl<T: PoolTransaction> Eq for $name<T> {}

        impl<T: PoolTransaction> PartialEq<Self> for $name<T> {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other) == Ordering::Equal
            }
        }

        impl<T: PoolTransaction> PartialOrd<Self> for $name<T> {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl<T: PoolTransaction> Deref for $name<T> {
            type Target = Arc<ValidPoolTransaction<T>>;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl<T: PoolTransaction> ParkedOrd for $name<T> {
            type Transaction = T;
        }

        impl<T: PoolTransaction> From<Arc<ValidPoolTransaction<T>>> for $name<T> {
            fn from(value: Arc<ValidPoolTransaction<T>>) -> Self {
                Self(value)
            }
        }

        impl<T: PoolTransaction> From<$name<T>> for Arc<ValidPoolTransaction<T>> {
            fn from(value: $name<T>) -> Arc<ValidPoolTransaction<T>> {
                value.0
            }
        }
    };
}

/// A new type wrapper for [`ValidPoolTransaction`]
///
/// This sorts transactions by their base fee.
///
/// Caution: This assumes all transaction in the `BaseFee` sub-pool have a fee value.
#[derive(Debug)]
pub struct BasefeeOrd<T: PoolTransaction>(Arc<ValidPoolTransaction<T>>);

impl_ord_wrapper!(BasefeeOrd);

impl<T: PoolTransaction> Ord for BasefeeOrd<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.transaction.max_fee_per_gas().cmp(&other.0.transaction.max_fee_per_gas())
    }
}

/// A new type wrapper for [`ValidPoolTransaction`]
///
/// This sorts transactions by their distance.
///
/// `Queued` transactions are transactions that are currently blocked by other parked (basefee,
/// queued) or missing transactions.
///
/// The primary order function always compares the transaction costs first. In case these
/// are equal, it compares the timestamps when the transactions were created.
#[derive(Debug)]
pub struct QueuedOrd<T: PoolTransaction>(Arc<ValidPoolTransaction<T>>);

impl_ord_wrapper!(QueuedOrd);

impl<T: PoolTransaction> Ord for QueuedOrd<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Higher fee is better
        self.max_fee_per_gas().cmp(&other.max_fee_per_gas()).then_with(||
            // Lower timestamp is better
            other.timestamp.cmp(&self.timestamp))
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::test_utils::{MockTransaction, MockTransactionFactory, MockTransactionSet};
    use alloy_consensus::{Transaction, TxType};
    use alloy_primitives::Address;
    use std::collections::HashSet;

    #[test]
    fn test_enforce_parked_basefee() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let tx = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx.clone());

        assert!(pool.contains(tx.id()));
        assert_eq!(pool.len(), 1);

        let removed = pool.enforce_basefee(u64::MAX);
        assert!(removed.is_empty());

        let removed = pool.enforce_basefee((tx.max_fee_per_gas() - 1) as u64);
        assert_eq!(removed.len(), 1);
        assert!(pool.is_empty());
    }

    #[test]
    fn test_enforce_parked_basefee_descendant() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let t = MockTransaction::eip1559().inc_price_by(10);
        let root_tx = f.validated_arc(t.clone());
        pool.add_transaction(root_tx.clone());

        let descendant_tx = f.validated_arc(t.inc_nonce().decr_price());
        pool.add_transaction(descendant_tx.clone());

        assert!(pool.contains(root_tx.id()));
        assert!(pool.contains(descendant_tx.id()));
        assert_eq!(pool.len(), 2);

        let removed = pool.enforce_basefee(u64::MAX);
        assert!(removed.is_empty());
        assert_eq!(pool.len(), 2);
        // two dependent tx in the pool with decreasing fee

        // remove root transaction via descendant tx fee
        let removed = pool.enforce_basefee(descendant_tx.max_fee_per_gas() as u64);
        assert_eq!(removed.len(), 2);
        assert!(pool.is_empty());
    }

    #[test]
    fn test_enforce_parked_basefee_removes_only_eligible_ancestor() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let t = MockTransaction::eip1559().inc_price_by(10);

        let root_tx = f.validated_arc(t.clone());
        pool.add_transaction(root_tx.clone());

        let descendant_tx = f.validated_arc(t.inc_nonce().decr_price());
        pool.add_transaction(descendant_tx.clone());

        let removed = pool.enforce_basefee(root_tx.max_fee_per_gas() as u64);

        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id(), root_tx.id());
        assert_eq!(pool.len(), 1);
        assert!(!pool.contains(root_tx.id()));
        assert!(pool.contains(descendant_tx.id()));
    }

    #[test]
    fn truncate_parked_by_submission_id() {
        // this test ensures that we evict from the pending pool by sender
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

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

        let all_txs = tx_set.into_vec();

        // just construct a list of all txs to add
        let expected_parked = vec![c[0].clone(), c[1].clone(), c[2].clone(), d[0].clone()]
            .into_iter()
            .map(|tx| (tx.sender(), tx.nonce()))
            .collect::<HashSet<_>>();

        // we expect the truncate operation to go through the senders with the most txs, removing
        // txs based on when they were submitted, removing the oldest txs first, until the pool is
        // not over the limit
        let expected_removed = vec![
            a[0].clone(),
            a[1].clone(),
            a[2].clone(),
            a[3].clone(),
            b[0].clone(),
            b[1].clone(),
            b[2].clone(),
        ]
        .into_iter()
        .map(|tx| (tx.sender(), tx.nonce()))
        .collect::<HashSet<_>>();

        // add all the transactions to the pool
        for tx in all_txs {
            pool.add_transaction(f.validated_arc(tx));
        }

        // we should end up with the most recently submitted transactions
        let pool_limit = SubPoolLimit { max_txs: 4, max_size: usize::MAX };

        // truncate the pool
        let removed = pool.truncate_pool(pool_limit);
        assert_eq!(removed.len(), expected_removed.len());

        // get the inner txs from the removed txs
        let removed =
            removed.into_iter().map(|tx| (tx.sender(), tx.nonce())).collect::<HashSet<_>>();
        assert_eq!(removed, expected_removed);

        // get the parked pool
        let parked = pool.all().collect::<Vec<_>>();
        assert_eq!(parked.len(), expected_parked.len());

        // get the inner txs from the parked txs
        let parked = parked.into_iter().map(|tx| (tx.sender(), tx.nonce())).collect::<HashSet<_>>();
        assert_eq!(parked, expected_parked);
    }

    #[test]
    fn test_truncate_parked_with_large_tx() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let default_limits = SubPoolLimit::default();

        // create a chain of transactions by sender A
        // make sure they are all one over half the limit
        let a_sender = Address::with_last_byte(0x0a);

        // 2 txs, that should put the pool over the size limit but not max txs
        let a_txs = MockTransactionSet::dependent(a_sender, 0, 2, TxType::Eip1559)
            .into_iter()
            .map(|mut tx| {
                tx.set_size(default_limits.max_size / 2 + 1);
                tx
            })
            .collect::<Vec<_>>();

        // add all the transactions to the pool
        for tx in a_txs {
            pool.add_transaction(f.validated_arc(tx));
        }

        // truncate the pool, it should remove at least one transaction
        let removed = pool.truncate_pool(default_limits);
        assert_eq!(removed.len(), 1);
    }

    #[test]
    fn test_senders_by_submission_id() {
        // this test ensures that we evict from the pending pool by sender
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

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

        let all_txs = tx_set.into_vec();

        // add all the transactions to the pool
        for tx in all_txs {
            pool.add_transaction(f.validated_arc(tx));
        }

        // get senders by submission id - a4, b3, c3, d1, reversed
        let senders = pool.get_senders_by_submission_id().map(|s| s.sender_id).collect::<Vec<_>>();
        assert_eq!(senders.len(), 4);
        let expected_senders = vec![d_sender, c_sender, b_sender, a_sender]
            .into_iter()
            .map(|s| f.ids.sender_id(&s).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(senders, expected_senders);

        // manually order the txs
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let all_txs = vec![d[0].clone(), b[0].clone(), c[0].clone(), a[0].clone()];

        // add all the transactions to the pool
        for tx in all_txs {
            pool.add_transaction(f.validated_arc(tx));
        }

        let senders = pool.get_senders_by_submission_id().map(|s| s.sender_id).collect::<Vec<_>>();
        assert_eq!(senders.len(), 4);
        let expected_senders = vec![a_sender, c_sender, b_sender, d_sender]
            .into_iter()
            .map(|s| f.ids.sender_id(&s).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(senders, expected_senders);
    }

    #[test]
    fn test_add_sender_count_new_sender() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>> {
            last_sender_submission: Some(BTreeSet::new()),
            ..Default::default()
        };
        let tx = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx);

        let sender: SenderId = 11.into();
        let submission_id = 1;

        pool.add_sender_count(sender, submission_id);

        assert_eq!(pool.by_sender.len(), 2);
        let sender_info = pool.by_sender.get(&sender).unwrap();
        assert_eq!(sender_info.count, 1);
        assert_eq!(sender_info.last_submission_id, submission_id);

        let set = pool.last_sender_submission.as_ref().unwrap();
        assert_eq!(set.len(), 2);
        let submission_info = set.iter().next().unwrap();
        assert_eq!(submission_info.sender_id, sender);
        assert_eq!(submission_info.submission_id, submission_id);
    }

    #[test]
    fn test_add_sender_count_existing_sender() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>> {
            last_sender_submission: Some(BTreeSet::new()),
            ..Default::default()
        };
        let tx = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx);

        let sender: SenderId = 11.into();
        let initial_submission_id = 1;

        pool.add_sender_count(sender, initial_submission_id);

        let new_submission_id = 2;
        pool.add_sender_count(sender, new_submission_id);

        assert_eq!(pool.by_sender.len(), 2);
        let sender_info = pool.by_sender.get(&sender).unwrap();
        assert_eq!(sender_info.count, 2);
        assert_eq!(sender_info.last_submission_id, new_submission_id);

        let set = pool.last_sender_submission.as_ref().unwrap();
        assert_eq!(set.len(), 2);
        let submission_info = set.iter().next().unwrap();
        assert_eq!(submission_info.sender_id, sender);
        assert_eq!(submission_info.submission_id, new_submission_id);
    }

    #[test]
    fn test_add_sender_count_multiple_senders() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>> {
            last_sender_submission: Some(BTreeSet::new()),
            ..Default::default()
        };
        let tx1 = f.validated_arc(MockTransaction::eip1559().inc_price());
        let tx2 = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx1);
        pool.add_transaction(tx2);

        let sender1: SenderId = 11.into();
        let sender2: SenderId = 22.into();

        pool.add_sender_count(sender1, 1);
        pool.add_sender_count(sender2, 2);

        assert_eq!(pool.by_sender.len(), 4);

        let sender1_info = pool.by_sender.get(&sender1).unwrap();
        assert_eq!(sender1_info.count, 1);
        assert_eq!(sender1_info.last_submission_id, 1);

        let sender2_info = pool.by_sender.get(&sender2).unwrap();
        assert_eq!(sender2_info.count, 1);
        assert_eq!(sender2_info.last_submission_id, 2);

        let set = pool.last_sender_submission.as_ref().unwrap();
        assert_eq!(set.len(), 3);

        let submission_info1 = set.iter().find(|info| info.sender_id == sender1);
        assert!(submission_info1.is_none());

        let submission_info2 = set.iter().find(|info| info.sender_id == sender2).unwrap();
        assert_eq!(submission_info2.sender_id, sender2);
        assert_eq!(submission_info2.submission_id, 2);
    }

    #[test]
    fn test_remove_sender_count() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>> {
            last_sender_submission: Some(BTreeSet::new()),
            ..Default::default()
        };
        let tx1 = f.validated_arc(MockTransaction::eip1559().inc_price());
        let tx2 = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx1);
        pool.add_transaction(tx2);

        let sender1: SenderId = 11.into();
        let sender2: SenderId = 22.into();

        pool.add_sender_count(sender1, 1);
        pool.add_sender_count(sender2, 2);
        pool.add_sender_count(sender2, 3);

        assert_eq!(pool.by_sender.len(), 4);
        assert!(pool.by_sender.contains_key(&sender1));
        assert_eq!(pool.by_sender.get(&sender1).unwrap().count, 1);

        pool.remove_sender_count(sender1);

        assert_eq!(pool.by_sender.len(), 3);
        assert!(!pool.by_sender.contains_key(&sender1));

        let sender2_info = pool.by_sender.get(&sender2).unwrap();
        assert_eq!(sender2_info.count, 2);
        assert_eq!(sender2_info.last_submission_id, 3);

        pool.remove_sender_count(sender2);

        assert_eq!(pool.by_sender.len(), 3);
        assert!(pool.by_sender.contains_key(&sender2));

        let sender2_info = pool.by_sender.get(&sender2).unwrap();
        assert_eq!(sender2_info.count, 1);
        assert_eq!(sender2_info.last_submission_id, 3);
    }

    #[test]
    fn test_pool_size() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Create a transaction with a specific size and add it to the pool
        let tx = f.validated_arc(MockTransaction::eip1559().set_size(1024).clone());
        pool.add_transaction(tx);

        // Assert that the reported size of the pool is correct
        assert_eq!(pool.size(), 1024);
    }

    #[test]
    fn test_pool_len() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Initially, the pool should have zero transactions
        assert_eq!(pool.len(), 0);

        // Add a transaction to the pool and check the length
        let tx = f.validated_arc(MockTransaction::eip1559());
        pool.add_transaction(tx);
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn test_pool_contains() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Create a transaction and get its ID
        let tx = f.validated_arc(MockTransaction::eip1559());
        let tx_id = *tx.id();

        // Before adding, the transaction should not be in the pool
        assert!(!pool.contains(&tx_id));

        // After adding, the transaction should be present in the pool
        pool.add_transaction(tx);
        assert!(pool.contains(&tx_id));
    }

    #[test]
    fn test_get_transaction() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Add a transaction to the pool and get its ID
        let tx = f.validated_arc(MockTransaction::eip1559());
        let tx_id = *tx.id();
        pool.add_transaction(tx.clone());

        // Retrieve the transaction using `get()` and assert it matches the added transaction
        let retrieved = pool.get(&tx_id).expect("Transaction should exist in the pool");
        assert_eq!(retrieved.transaction.id(), tx.id());
    }

    #[test]
    fn test_all_transactions() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Add two transactions to the pool
        let tx1 = f.validated_arc(MockTransaction::eip1559());
        let tx2 = f.validated_arc(MockTransaction::eip1559());
        pool.add_transaction(tx1.clone());
        pool.add_transaction(tx2.clone());

        // Collect all transaction IDs from the pool
        let all_txs: Vec<_> = pool.all().map(|tx| *tx.id()).collect();
        assert_eq!(all_txs.len(), 2);

        // Check that the IDs of both transactions are present
        assert!(all_txs.contains(tx1.id()));
        assert!(all_txs.contains(tx2.id()));
    }

    #[test]
    fn test_truncate_pool_edge_case() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Add two transactions to the pool
        let tx1 = f.validated_arc(MockTransaction::eip1559());
        let tx2 = f.validated_arc(MockTransaction::eip1559());
        pool.add_transaction(tx1);
        pool.add_transaction(tx2);

        // Set a limit that matches the current number of transactions
        let limit = SubPoolLimit { max_txs: 2, max_size: usize::MAX };
        let removed = pool.truncate_pool(limit);

        // No transactions should be removed
        assert!(removed.is_empty());

        // Set a stricter limit that requires truncating one transaction
        let limit = SubPoolLimit { max_txs: 1, max_size: usize::MAX };
        let removed = pool.truncate_pool(limit);

        // One transaction should be removed, and the pool should have one left
        assert_eq!(removed.len(), 1);
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn test_satisfy_base_fee_transactions() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Add two transactions with different max fees
        let tx1 = f.validated_arc(MockTransaction::eip1559().set_max_fee(100).clone());
        let tx2 = f.validated_arc(MockTransaction::eip1559().set_max_fee(200).clone());
        pool.add_transaction(tx1);
        pool.add_transaction(tx2.clone());

        // Check that only the second transaction satisfies the base fee requirement
        let satisfied = pool.satisfy_base_fee_transactions(150);
        assert_eq!(satisfied.len(), 1);
        assert_eq!(satisfied[0].id(), tx2.id())
    }

    #[test]
    fn test_remove_transaction() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Add a transaction to the pool and get its ID
        let tx = f.validated_arc(MockTransaction::eip1559());
        let tx_id = *tx.id();
        pool.add_transaction(tx);

        // Ensure the transaction is in the pool before removal
        assert!(pool.contains(&tx_id));

        // Remove the transaction and check that it is no longer in the pool
        let removed = pool.remove_transaction(&tx_id);
        assert!(removed.is_some());
        assert!(!pool.contains(&tx_id));
    }

    #[test]
    fn test_enforce_basefee_with_handler_zero_allocation() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Add multiple transactions across different fee ranges
        let sender_a = Address::with_last_byte(0x0a);
        let sender_b = Address::with_last_byte(0x0b);

        // Add transactions where nonce ordering allows proper processing:
        // Sender A: both transactions can afford basefee (500 >= 400, 600 >= 400)
        // Sender B: transaction cannot afford basefee (300 < 400)
        let txs = vec![
            f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(sender_a)
                    .set_nonce(0)
                    .set_max_fee(500)
                    .clone(),
            ),
            f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(sender_a)
                    .set_nonce(1)
                    .set_max_fee(600)
                    .clone(),
            ),
            f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(sender_b)
                    .set_nonce(0)
                    .set_max_fee(300)
                    .clone(),
            ),
        ];

        let expected_affordable = vec![txs[0].clone(), txs[1].clone()]; // Both sender A txs
        for tx in txs {
            pool.add_transaction(tx);
        }

        // Test the handler approach with zero allocations
        let mut processed_txs = Vec::new();
        let mut handler_call_count = 0;

        pool.enforce_basefee_with(400, |tx| {
            processed_txs.push(tx);
            handler_call_count += 1;
        });

        // Verify correct number of transactions processed
        assert_eq!(handler_call_count, 2);
        assert_eq!(processed_txs.len(), 2);

        // Verify the correct transactions were processed (those with fee >= 400)
        let processed_ids: Vec<_> = processed_txs.iter().map(|tx| *tx.id()).collect();
        for expected_tx in expected_affordable {
            assert!(processed_ids.contains(expected_tx.id()));
        }

        // Verify transactions were removed from pool
        assert_eq!(pool.len(), 1); // Only the 300 fee tx should remain
    }
}
