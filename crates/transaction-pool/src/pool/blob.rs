use super::txpool::PendingFees;
use crate::{
    identifier::{SenderId, SenderMap, SenderMapEntry, SenderMapSortedValues, TransactionId},
    pool::size::SizeTracker,
    traits::BestTransactionsAttributes,
    PoolTransaction, SubPoolLimit, ValidPoolTransaction,
};
use smallvec::SmallVec;
use std::{
    cmp::Ordering,
    collections::{btree_map, BTreeMap},
    sync::Arc,
};

/// Threshold above which a sender's blob transactions spill from inline `SmallVec` storage to a
/// `BTreeMap`.
const BLOB_SENDER_TREE_THRESHOLD: usize = 64;

/// Blob transactions for a single sender, sorted by ascending nonce.
#[derive(Debug, Clone)]
enum BlobSenderTxs<T: PoolTransaction> {
    Inline(SmallVec<[BlobTransaction<T>; 1]>),
    Tree(BTreeMap<u64, BlobTransaction<T>>),
}

impl<T: PoolTransaction> BlobSenderTxs<T> {
    #[inline]
    fn single(tx: BlobTransaction<T>) -> Self {
        let mut v = SmallVec::new();
        v.push(tx);
        Self::Inline(v)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Inline(txs) => txs.is_empty(),
            Self::Tree(map) => map.is_empty(),
        }
    }

    #[inline]
    fn find_inline(txs: &[BlobTransaction<T>], nonce: u64) -> Result<usize, usize> {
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
            Self::Inline(txs) => Self::find_inline(txs, nonce).is_ok(),
            Self::Tree(map) => map.contains_key(&nonce),
        }
    }

    #[inline]
    fn get(&self, nonce: u64) -> Option<&BlobTransaction<T>> {
        match self {
            Self::Inline(txs) => Self::find_inline(txs, nonce).ok().map(|i| &txs[i]),
            Self::Tree(map) => map.get(&nonce),
        }
    }

    #[inline]
    fn get_mut(&mut self, nonce: u64) -> Option<&mut BlobTransaction<T>> {
        match self {
            Self::Inline(txs) => Self::find_inline(txs, nonce).ok().map(|i| &mut txs[i]),
            Self::Tree(map) => map.get_mut(&nonce),
        }
    }

    fn insert(&mut self, tx: BlobTransaction<T>) {
        let nonce = tx.nonce;
        match self {
            Self::Inline(txs) => match Self::find_inline(txs, nonce) {
                Ok(idx) => {
                    txs[idx] = tx;
                }
                Err(idx) => {
                    if txs.len() == 1 {
                        txs.reserve(7);
                    }
                    txs.insert(idx, tx);
                    if txs.len() > BLOB_SENDER_TREE_THRESHOLD {
                        let mut map = BTreeMap::new();
                        for item in txs.drain(..) {
                            map.insert(item.nonce, item);
                        }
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
    fn remove(&mut self, nonce: u64) -> Option<BlobTransaction<T>> {
        match self {
            Self::Inline(txs) => Self::find_inline(txs, nonce).ok().map(|i| txs.remove(i)),
            Self::Tree(map) => map.remove(&nonce),
        }
    }

    fn iter(&self) -> BlobSenderTxsIter<'_, T> {
        match self {
            Self::Inline(txs) => BlobSenderTxsIter::Inline(txs.iter()),
            Self::Tree(map) => BlobSenderTxsIter::Tree(map.values()),
        }
    }

    fn iter_entries(&self) -> BlobSenderTxsIter<'_, T> {
        self.iter()
    }
}

enum BlobSenderTxsIter<'a, T: PoolTransaction> {
    Empty,
    Inline(std::slice::Iter<'a, BlobTransaction<T>>),
    Tree(btree_map::Values<'a, u64, BlobTransaction<T>>),
}

impl<'a, T: PoolTransaction> Iterator for BlobSenderTxsIter<'a, T> {
    type Item = &'a BlobTransaction<T>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Inline(iter) => iter.next(),
            Self::Tree(iter) => iter.next(),
        }
    }
}

/// Exact-size iterator over all transactions in [`BlobTransactions`].
struct BlobAllIter<'a, T: PoolTransaction> {
    senders: SenderMapSortedValues<'a, BlobSenderTxs<T>>,
    current: BlobSenderTxsIter<'a, T>,
    remaining: usize,
}

impl<'a, T: PoolTransaction> Iterator for BlobAllIter<'a, T> {
    type Item = Arc<ValidPoolTransaction<T>>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(tx) = self.current.next() {
                self.remaining -= 1;
                return Some(Arc::clone(&tx.transaction))
            }
            let next_sender = self.senders.next()?;
            self.current = next_sender.iter();
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<T: PoolTransaction> ExactSizeIterator for BlobAllIter<'_, T> {
    #[inline]
    fn len(&self) -> usize {
        self.remaining
    }
}

/// A set of validated blob transactions in the pool that are __not pending__.
///
/// The purpose of this pool is to keep track of blob transactions that are queued and to evict the
/// worst blob transactions once the sub-pool is full.
///
/// This expects that certain constraints are met:
///   - blob transactions are always gapless
#[derive(Debug, Clone)]
pub struct BlobTransactions<T: PoolTransaction> {
    /// Keeps track of transactions inserted in the pool.
    ///
    /// This way we can determine when transactions were submitted to the pool.
    submission_id: u64,
    /// _All_ transactions currently inside the pool grouped by sender.
    by_sender: SenderMap<BlobSenderTxs<T>>,
    /// Total number of transactions currently inside the pool.
    len: usize,
    /// _All_ transactions sorted by blob eviction order, built lazily when truncation is needed
    /// without cloning transaction `Arc`s.
    eviction_order: Option<BTreeMap<BlobOrd, TransactionId>>,
    /// Keeps track of the current fees, so transaction priority can be calculated on insertion.
    pending_fees: PendingFees,
    /// Keeps track of the size of this pool.
    ///
    /// See also [`reth_primitives_traits::InMemorySize::size`].
    size_of: SizeTracker,
}

// === impl BlobTransactions ===

impl<T: PoolTransaction> BlobTransactions<T> {
    /// Adds a new transactions to the pending queue.
    ///
    /// # Panics
    ///
    ///   - If the transaction is not a blob tx.
    ///   - If the transaction is already included.
    pub fn add_transaction(&mut self, tx: Arc<ValidPoolTransaction<T>>) {
        assert!(tx.is_eip4844(), "transaction is not a blob tx");
        let id = *tx.id();
        assert!(!self.contains(&id), "transaction already included {:?}", self.get(&id).unwrap());
        let submission_id = self.next_id();

        // keep track of size
        self.size_of += tx.size();
        self.len += 1;

        let transaction = BlobTransaction { nonce: id.nonce, submission_id, transaction: tx };
        if let Some(order) = &mut self.eviction_order {
            order.insert(transaction.ord(&self.pending_fees), id);
        }

        match self.by_sender.entry(id.sender) {
            SenderMapEntry::Occupied(mut entry) => entry.get_mut().insert(transaction),
            SenderMapEntry::Vacant(entry) => {
                entry.insert(BlobSenderTxs::single(transaction));
            }
        }
    }

    /// Replaces an existing blob transaction at the same [`TransactionId`] in a single
    /// `by_sender` lookup.
    pub(crate) fn replace_transaction(&mut self, tx: Arc<ValidPoolTransaction<T>>) {
        assert!(tx.is_eip4844(), "transaction is not a blob tx");
        let id = *tx.id();
        let submission_id = self.next_id();
        let new_size = tx.size();
        let new_tx = BlobTransaction { nonce: id.nonce, submission_id, transaction: tx };
        if let Some(sender_txs) = self.by_sender.get_mut(&id.sender) &&
            let Some(slot) = sender_txs.get_mut(id.nonce)
        {
            let old_size = slot.transaction.size();
            if new_size >= old_size {
                self.size_of += new_size - old_size;
            } else {
                self.size_of -= old_size - new_size;
            }
            let new_ord = self.eviction_order.is_some().then(|| new_tx.ord(&self.pending_fees));
            let old_tx = std::mem::replace(slot, new_tx);
            if let Some(order) = &mut self.eviction_order {
                order.remove(&old_tx.ord(&self.pending_fees));
                order.insert(new_ord.unwrap(), id);
            }
            return
        }
        self.add_transaction(new_tx.transaction);
    }

    const fn next_id(&mut self) -> u64 {
        let id = self.submission_id;
        self.submission_id = self.submission_id.wrapping_add(1);
        id
    }

    /// Returns an iterator over all transactions in the pool in ascending `TransactionId` order.
    pub(crate) fn all(&self) -> impl ExactSizeIterator<Item = Arc<ValidPoolTransaction<T>>> + '_ {
        BlobAllIter {
            senders: self.by_sender.sorted_values(),
            current: BlobSenderTxsIter::Empty,
            remaining: self.len,
        }
    }

    /// Returns an iterator over all transactions for the given sender.
    pub(crate) fn txs_by_sender(
        &self,
        sender: SenderId,
    ) -> impl Iterator<Item = Arc<ValidPoolTransaction<T>>> + '_ {
        let iter = match self.by_sender.get(&sender) {
            Some(txs) => txs.iter(),
            None => BlobSenderTxsIter::Empty,
        };
        iter.map(|tx| Arc::clone(&tx.transaction))
    }

    /// Removes the transaction from the pool
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(id.sender) else {
            return None
        };
        let tx = entry.get_mut().remove(id.nonce)?;
        if entry.get().is_empty() {
            entry.remove();
        }
        self.len -= 1;

        if let Some(order) = &mut self.eviction_order {
            order.remove(&tx.ord(&self.pending_fees));
        }

        // keep track of size
        self.size_of -= tx.transaction.size();

        Some(tx.transaction)
    }

    /// Removes all transactions belonging to `sender` in a single `by_sender` lookup.
    pub(crate) fn remove_sender(&mut self, sender: SenderId) {
        let Some(removed_txs) = self.by_sender.remove(&sender) else { return };
        for tx in removed_txs.iter() {
            self.len -= 1;
            self.size_of -= tx.transaction.size();
            if let Some(order) = &mut self.eviction_order {
                order.remove(&tx.ord(&self.pending_fees));
            }
        }
    }

    /// Removes a sorted slice of nonces belonging to `sender` in a single `by_sender` lookup,
    /// appending the removed transactions to `out` in ascending nonce order.
    pub(crate) fn remove_sender_nonces(
        &mut self,
        sender: SenderId,
        nonces: &[u64],
        out: &mut SmallVec<[Arc<ValidPoolTransaction<T>>; 8]>,
    ) {
        if nonces.is_empty() {
            return
        }
        let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(sender) else { return };
        let whole_match = match entry.get() {
            BlobSenderTxs::Inline(txs) => {
                txs.len() == nonces.len() && txs.iter().zip(nonces).all(|(e, &n)| e.nonce == n)
            }
            BlobSenderTxs::Tree(map) => {
                map.len() == nonces.len() && map.keys().zip(nonces).all(|(&k, &n)| k == n)
            }
        };
        if whole_match {
            let removed_txs = entry.remove();
            match removed_txs {
                BlobSenderTxs::Inline(txs) => {
                    self.len -= txs.len();
                    for tx in txs {
                        self.size_of -= tx.transaction.size();
                        if let Some(order) = &mut self.eviction_order {
                            order.remove(&tx.ord(&self.pending_fees));
                        }
                        out.push(tx.transaction);
                    }
                }
                BlobSenderTxs::Tree(map) => {
                    self.len -= map.len();
                    for tx in map.into_values() {
                        self.size_of -= tx.transaction.size();
                        if let Some(order) = &mut self.eviction_order {
                            order.remove(&tx.ord(&self.pending_fees));
                        }
                        out.push(tx.transaction);
                    }
                }
            }
            return
        }
        for &nonce in nonces {
            if let Some(tx) = entry.get_mut().remove(nonce) {
                self.len -= 1;
                self.size_of -= tx.transaction.size();
                if let Some(order) = &mut self.eviction_order {
                    order.remove(&tx.ord(&self.pending_fees));
                }
                out.push(tx.transaction);
            }
        }
        if entry.get().is_empty() {
            entry.remove();
        }
    }

    /// Adds a sorted batch of blob transactions belonging to `sender` in a single `by_sender`
    /// lookup.
    pub(crate) fn add_sender_transactions(
        &mut self,
        sender: SenderId,
        txs: &mut SmallVec<[Arc<ValidPoolTransaction<T>>; 8]>,
    ) {
        if txs.is_empty() {
            return
        }
        let count = txs.len();
        self.len += count;
        let pending_fees = self.pending_fees;
        match self.by_sender.entry(sender) {
            SenderMapEntry::Vacant(entry) => {
                let mut vec = SmallVec::<[BlobTransaction<T>; 1]>::with_capacity(count);
                for tx in txs.drain(..) {
                    assert!(tx.is_eip4844(), "transaction is not a blob tx");
                    let nonce = tx.nonce();
                    self.size_of += tx.size();
                    let submission_id = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    let bt = BlobTransaction { nonce, submission_id, transaction: tx };
                    if let Some(order) = &mut self.eviction_order {
                        order.insert(bt.ord(&pending_fees), TransactionId::new(sender, nonce));
                    }
                    vec.push(bt);
                }
                if vec.len() > BLOB_SENDER_TREE_THRESHOLD {
                    let mut map = BTreeMap::new();
                    for item in vec {
                        map.insert(item.nonce, item);
                    }
                    entry.insert(BlobSenderTxs::Tree(map));
                } else {
                    entry.insert(BlobSenderTxs::Inline(vec));
                }
            }
            SenderMapEntry::Occupied(mut entry) => {
                let sender_txs = entry.get_mut();
                for tx in txs.drain(..) {
                    assert!(tx.is_eip4844(), "transaction is not a blob tx");
                    let nonce = tx.nonce();
                    self.size_of += tx.size();
                    let submission_id = self.submission_id;
                    self.submission_id = self.submission_id.wrapping_add(1);
                    let bt = BlobTransaction { nonce, submission_id, transaction: tx };
                    if let Some(order) = &mut self.eviction_order {
                        order.insert(bt.ord(&pending_fees), TransactionId::new(sender, nonce));
                    }
                    sender_txs.insert(bt);
                }
            }
        }
    }

    /// Returns all transactions that satisfy the given basefee and blobfee.
    ///
    /// Note: This does not remove any of the transactions from the pool.
    pub(crate) fn satisfy_attributes(
        &self,
        best_transactions_attributes: BestTransactionsAttributes,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut transactions = Vec::new();
        if let Some(blob_fee_to_satisfy) =
            best_transactions_attributes.blob_fee.map(|fee| fee as u128)
        {
            let basefee = best_transactions_attributes.basefee as u128;
            let sorted = self.by_sender.for_each_sorted(|_, sender_txs| {
                for tx in sender_txs.iter() {
                    if tx.transaction.max_fee_per_blob_gas().unwrap_or_default() <
                        blob_fee_to_satisfy ||
                        tx.transaction.max_fee_per_gas() < basefee
                    {
                        break
                    }
                    transactions.push(Arc::clone(&tx.transaction));
                }
            });
            if !sorted && transactions.len() > 1 {
                transactions.sort_unstable_by_key(|tx| *tx.id());
            }
        }
        transactions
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

    /// Returns whether the pool is empty
    #[cfg(test)]
    pub(crate) const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Resorts the transactions in the pool based on the pool's current [`PendingFees`].
    pub(crate) fn reprioritize(&mut self) {
        let mut ordered = Vec::with_capacity(self.len);
        for (&sender, sender_txs) in &self.by_sender {
            for tx in sender_txs.iter_entries() {
                ordered.push((tx.ord(&self.pending_fees), TransactionId::new(sender, tx.nonce)));
            }
        }
        ordered.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.eviction_order = Some(ordered.into_iter().collect());
    }

    /// Drops the cached priority-ordered set so fee/block updates don't maintain it unless
    /// eviction is needed.
    pub(crate) fn clear_ordered(&mut self) {
        self.eviction_order = None;
    }

    /// Updates tracked pending fees without scanning (used when the blob pool is empty).
    pub(crate) fn set_pending_fees(&mut self, pending_fees: PendingFees) {
        if self.pending_fees != pending_fees {
            self.pending_fees = pending_fees;
            self.eviction_order = None;
        }
    }

    /// Returns whether any transaction currently in the blob pool satisfies `pending_fees`.
    #[cfg(debug_assertions)]
    pub(crate) fn has_eligible_for_fees(&self, pending_fees: &PendingFees) -> bool {
        let blob_fee = Some(pending_fees.blob_fee);
        let base_fee = pending_fees.base_fee as u128;
        self.by_sender.values().any(|sender_txs| {
            sender_txs.iter().next().is_some_and(|tx| {
                tx.transaction.max_fee_per_blob_gas() >= blob_fee &&
                    tx.transaction.max_fee_per_gas() >= base_fee
            })
        })
    }

    /// Removes all transactions (and their descendants) which:
    ///  * have a `max_fee_per_blob_gas` greater than or equal to the given `blob_fee`, _and_
    ///  * have a `max_fee_per_gas` greater than or equal to the given `base_fee`
    ///
    /// This also sets the [`PendingFees`] for the pool, resorting transactions based on their
    /// updated priority.
    pub(crate) fn enforce_pending_fees(
        &mut self,
        pending_fees: &PendingFees,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut removed = Vec::new();
        let blob_fee = Some(pending_fees.blob_fee);
        let base_fee = pending_fees.base_fee as u128;
        let len = &mut self.len;
        let size_of = &mut self.size_of;

        self.by_sender.retain(|_, sender_txs| {
            let mut take_count = 0usize;
            for tx in sender_txs.iter() {
                if tx.transaction.max_fee_per_blob_gas() < blob_fee ||
                    tx.transaction.max_fee_per_gas() < base_fee
                {
                    break
                }
                take_count += 1;
            }
            if take_count == 0 {
                return true
            }
            match sender_txs {
                BlobSenderTxs::Inline(txs) => {
                    for tx in txs.drain(..take_count) {
                        *len -= 1;
                        *size_of -= tx.transaction.size();
                        removed.push(tx.transaction);
                    }
                }
                BlobSenderTxs::Tree(map) => {
                    for _ in 0..take_count {
                        if let Some((_, tx)) = map.pop_first() {
                            *len -= 1;
                            *size_of -= tx.transaction.size();
                            removed.push(tx.transaction);
                        }
                    }
                }
            }
            !sender_txs.is_empty()
        });

        // Update pending fees and reprioritize
        self.pending_fees = *pending_fees;
        self.eviction_order = None;
        if removed.len() > 1 {
            removed.sort_unstable_by_key(|tx| *tx.id());
        }

        removed
    }

    /// Removes transactions until the pool satisfies its [`SubPoolLimit`].
    ///
    /// This is done by removing transactions according to their ordering in the pool, defined by
    /// the [`BlobOrd`] struct.
    ///
    /// Removed transactions are returned in the order they were removed.
    pub fn truncate_pool(&mut self, limit: SubPoolLimit) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut removed = Vec::new();
        if !self.exceeds(&limit) {
            return removed
        }
        if self.eviction_order.is_none() {
            self.reprioritize();
        }

        while self.exceeds(&limit) {
            let (_, id) = self
                .eviction_order
                .as_mut()
                .expect("eviction order built")
                .pop_last()
                .expect("pool is not empty");
            let SenderMapEntry::Occupied(mut entry) = self.by_sender.entry(id.sender) else {
                unreachable!("transaction in eviction_order must exist in by_sender");
            };
            let tx = entry.get_mut().remove(id.nonce).expect("transaction exists");
            if entry.get().is_empty() {
                entry.remove();
            }
            self.len -= 1;
            self.size_of -= tx.transaction.size();
            removed.push(tx.transaction);
        }

        removed
    }

    /// Returns `true` if the transaction with the given id is already included in this pool.
    pub(crate) fn contains(&self, id: &TransactionId) -> bool {
        self.by_sender.get(&id.sender).is_some_and(|txs| txs.contains_nonce(id.nonce))
    }

    /// Retrieves a transaction with the given ID from the pool, if it exists.
    fn get(&self, id: &TransactionId) -> Option<&BlobTransaction<T>> {
        self.by_sender.get(&id.sender)?.get(id.nonce)
    }

    /// Asserts that the bijection between `by_sender` and `all` is valid.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        let mut total_len = 0usize;
        let mut total_size = 0usize;
        for (&sender, sender_txs) in &self.by_sender {
            assert!(
                !sender_txs.is_empty(),
                "empty sender entry in BlobTransactions for {sender:?}"
            );
            if let BlobSenderTxs::Tree(map) = sender_txs {
                for (&key_nonce, tx) in map {
                    assert_eq!(key_nonce, tx.nonce, "BlobTransactions tree key mismatch");
                }
            }
            let mut prev_nonce: Option<u64> = None;
            for tx in sender_txs.iter() {
                assert_eq!(tx.transaction.sender_id(), sender, "BlobTransactions sender mismatch");
                assert_eq!(tx.nonce, tx.transaction.nonce(), "BlobTransactions nonce mismatch");
                if let Some(prev) = prev_nonce {
                    assert!(tx.nonce > prev, "non-ascending nonces in BlobTransactions");
                }
                prev_nonce = Some(tx.nonce);
                total_len += 1;
                total_size += tx.transaction.size();
                if let Some(order) = &self.eviction_order {
                    assert_eq!(
                        order.get(&tx.ord(&self.pending_fees)),
                        Some(tx.transaction.id()),
                        "BlobTransactions eviction order out of sync for {:?}",
                        tx.transaction.id()
                    );
                }
            }
        }
        assert_eq!(total_len, self.len, "BlobTransactions len mismatch");
        assert_eq!(total_size, self.size(), "BlobTransactions size mismatch");
        if let Some(order) = &self.eviction_order {
            assert_eq!(self.len, order.len(), "len != eviction_order.len()");
        }
    }
}

impl<T: PoolTransaction> Default for BlobTransactions<T> {
    fn default() -> Self {
        Self {
            submission_id: 0,
            by_sender: Default::default(),
            len: 0,
            eviction_order: None,
            size_of: Default::default(),
            pending_fees: Default::default(),
        }
    }
}

/// A blob transaction stored in the pool.
#[derive(Debug)]
struct BlobTransaction<T: PoolTransaction> {
    /// Cached nonce for inline binary search without dereferencing the transaction `Arc`.
    nonce: u64,
    /// Identifier that tags when transaction was submitted in the pool.
    submission_id: u64,
    /// Actual blob transaction.
    transaction: Arc<ValidPoolTransaction<T>>,
}

impl<T: PoolTransaction> BlobTransaction<T> {
    /// Computes the eviction ordering key of this transaction under `pending_fees`.
    #[inline]
    fn ord(&self, pending_fees: &PendingFees) -> BlobOrd {
        let priority = blob_tx_priority(
            self.transaction.max_fee_per_blob_gas().unwrap_or_default(),
            pending_fees.blob_fee,
            self.transaction.max_fee_per_gas(),
            pending_fees.base_fee as u128,
        );
        BlobOrd { priority, submission_id: self.submission_id }
    }
}

impl<T: PoolTransaction> Clone for BlobTransaction<T> {
    fn clone(&self) -> Self {
        Self {
            nonce: self.nonce,
            submission_id: self.submission_id,
            transaction: self.transaction.clone(),
        }
    }
}

/// This is the log base 2 of 1.125, which we'll use to calculate the priority
const LOG_2_1_125: f64 = 0.16992500144231237;

/// The blob step function, attempting to compute the delta given the `max_tx_fee`, and
/// `current_fee`.
///
/// The `max_tx_fee` is the maximum fee that the transaction is willing to pay, this
/// would be the priority fee for the EIP1559 component of transaction fees, and the blob fee cap
/// for the blob component of transaction fees.
///
/// The `current_fee` is the current value of the fee, this would be the base fee for the EIP1559
/// component, and the blob fee (computed from the current head) for the blob component.
///
/// This is supposed to get the number of fee jumps required to get from the current fee to the fee
/// cap, or where the transaction would not be executable any more.
///
/// A positive value means that the transaction will remain executable unless the current fee
/// increases.
///
/// A negative value means that the transaction is currently not executable, and requires the
/// current fee to decrease by some number of jumps before the max fee is greater than the current
/// fee.
pub fn fee_delta(max_tx_fee: u128, current_fee: u128) -> i64 {
    if max_tx_fee == current_fee {
        // if these are equal, then there's no fee jump
        return 0
    }

    let max_tx_fee_jumps = if max_tx_fee == 0 {
        // we can't take log2 of 0, so we set this to zero here
        0f64
    } else {
        (max_tx_fee.ilog2() as f64) / LOG_2_1_125
    };

    let current_fee_jumps = if current_fee == 0 {
        // we can't take log2 of 0, so we set this to zero here
        0f64
    } else {
        (current_fee.ilog2() as f64) / LOG_2_1_125
    };

    // jumps = log1.125(txfee) - log1.125(basefee)
    let jumps = max_tx_fee_jumps - current_fee_jumps;

    // delta = sign(jumps) * log(abs(jumps))
    match (jumps as i64).cmp(&0) {
        Ordering::Equal => {
            // can't take ilog2 of 0
            0
        }
        Ordering::Greater => (jumps.ceil() as i64).ilog2() as i64,
        Ordering::Less => -((-jumps.floor() as i64).ilog2() as i64),
    }
}

/// Returns the priority for the transaction, based on the "delta" blob fee and priority fee.
pub fn blob_tx_priority(
    blob_fee_cap: u128,
    blob_fee: u128,
    max_priority_fee: u128,
    base_fee: u128,
) -> i64 {
    let delta_blob_fee = fee_delta(blob_fee_cap, blob_fee);
    let delta_priority_fee = fee_delta(max_priority_fee, base_fee);

    // TODO: this could be u64:
    // * if all are positive, zero is returned
    // * if all are negative, the min negative value is returned
    // * if some are positive and some are negative, the min negative value is returned
    //
    // the BlobOrd could then just be a u64, and higher values represent worse transactions (more
    // jumps for one of the fees until the cap satisfies)
    //
    // priority = min(delta-basefee, delta-blobfee, 0)
    delta_blob_fee.min(delta_priority_fee).min(0)
}

/// A struct used to determine the ordering for a specific blob transaction in the pool. This uses
/// a `priority` value to determine the ordering, and uses the `submission_id` to break ties.
///
/// The `priority` value is calculated using the [`blob_tx_priority`] function, and should be
/// re-calculated on each block.
#[derive(Debug, Clone)]
pub struct BlobOrd {
    /// Identifier that tags when transaction was submitted in the pool.
    pub(crate) submission_id: u64,
    /// The priority for this transaction, calculated using the [`blob_tx_priority`] function,
    /// taking into account both the blob and priority fee.
    pub(crate) priority: i64,
}

impl Eq for BlobOrd {}

impl PartialEq<Self> for BlobOrd {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl PartialOrd<Self> for BlobOrd {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BlobOrd {
    /// Compares two `BlobOrd` instances.
    ///
    /// The comparison is performed in reverse order based on the priority field. This is
    /// because transactions with larger negative values in the priority field will take more fee
    /// jumps, making them take longer to become executable. Therefore, transactions with lower
    /// ordering should return `Greater`, ensuring they are evicted first.
    ///
    /// If the priority values are equal, the submission ID is used to break ties.
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .priority
            .cmp(&self.priority)
            .then_with(|| self.submission_id.cmp(&other.submission_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{MockTransaction, MockTransactionFactory};

    /// Represents the fees for a single transaction, which will be built inside of a test.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct TransactionFees {
        /// The blob fee cap for the transaction.
        max_blob_fee: u128,
        /// The max priority fee for the transaction.
        max_priority_fee_per_gas: u128,
        /// The base fee for the transaction.
        max_fee_per_gas: u128,
    }

    /// Represents an ordering of transactions based on their fees and the current network fees.
    #[derive(Debug, Clone)]
    struct TransactionOrdering {
        /// The transaction fees, in the order that they're expected to be returned
        fees: Vec<TransactionFees>,
        /// The network fees
        network_fees: PendingFees,
    }

    #[test]
    fn test_blob_ordering() {
        // Tests are from:
        // <https://github.com/ethereum/go-ethereum/blob/e91cdb49beb4b2a3872b5f2548bf2d6559e4f561/core/txpool/blobpool/evictheap_test.go>
        let mut factory = MockTransactionFactory::default();

        let vectors = vec![
            // If everything is above basefee and blobfee, order by miner tip
            TransactionOrdering {
                fees: vec![
                    TransactionFees {
                        max_blob_fee: 2,
                        max_priority_fee_per_gas: 0,
                        max_fee_per_gas: 2,
                    },
                    TransactionFees {
                        max_blob_fee: 3,
                        max_priority_fee_per_gas: 1,
                        max_fee_per_gas: 1,
                    },
                    TransactionFees {
                        max_blob_fee: 1,
                        max_priority_fee_per_gas: 2,
                        max_fee_per_gas: 3,
                    },
                ],
                network_fees: PendingFees { base_fee: 0, blob_fee: 0 },
            },
            // If only basefees are used (blob fee matches with network), return the ones
            // above the basefee first (best priority = 0), then the ones furthest below
            // the basefee last (worst priority). Ties broken by submission_id.
            TransactionOrdering {
                fees: vec![
                    TransactionFees {
                        max_blob_fee: 0,
                        max_priority_fee_per_gas: 1,
                        max_fee_per_gas: 2000,
                    },
                    TransactionFees {
                        max_blob_fee: 0,
                        max_priority_fee_per_gas: 2,
                        max_fee_per_gas: 2000,
                    },
                    TransactionFees {
                        max_blob_fee: 0,
                        max_priority_fee_per_gas: 3,
                        max_fee_per_gas: 2000,
                    },
                    TransactionFees {
                        max_blob_fee: 0,
                        max_priority_fee_per_gas: 50,
                        max_fee_per_gas: 1000,
                    },
                    TransactionFees {
                        max_blob_fee: 0,
                        max_priority_fee_per_gas: 100,
                        max_fee_per_gas: 1000,
                    },
                    TransactionFees {
                        max_blob_fee: 0,
                        max_priority_fee_per_gas: 50,
                        max_fee_per_gas: 500,
                    },
                    TransactionFees {
                        max_blob_fee: 0,
                        max_priority_fee_per_gas: 100,
                        max_fee_per_gas: 500,
                    },
                ],
                network_fees: PendingFees { base_fee: 1999, blob_fee: 0 },
            },
            // If only blobfees are used (base fee matches with network), return the ones
            // above the blobfee first (best priority = 0), then the ones furthest below
            // the blobfee last (worst priority). Ties broken by submission_id.
            TransactionOrdering {
                fees: vec![
                    TransactionFees {
                        max_blob_fee: 2000,
                        max_priority_fee_per_gas: 1,
                        max_fee_per_gas: 0,
                    },
                    TransactionFees {
                        max_blob_fee: 2000,
                        max_priority_fee_per_gas: 2,
                        max_fee_per_gas: 0,
                    },
                    TransactionFees {
                        max_blob_fee: 2000,
                        max_priority_fee_per_gas: 3,
                        max_fee_per_gas: 0,
                    },
                    TransactionFees {
                        max_blob_fee: 1000,
                        max_priority_fee_per_gas: 50,
                        max_fee_per_gas: 0,
                    },
                    TransactionFees {
                        max_blob_fee: 1000,
                        max_priority_fee_per_gas: 100,
                        max_fee_per_gas: 0,
                    },
                    TransactionFees {
                        max_blob_fee: 500,
                        max_priority_fee_per_gas: 50,
                        max_fee_per_gas: 0,
                    },
                    TransactionFees {
                        max_blob_fee: 500,
                        max_priority_fee_per_gas: 100,
                        max_fee_per_gas: 0,
                    },
                ],
                network_fees: PendingFees { base_fee: 0, blob_fee: 1999 },
            },
            // If both basefee and blobfee are specified, sort by the larger distance
            // of the two from the current network conditions.
            //
            // Basefee: 1000, Blobfee: 100
            //
            // Txs with blob_fee=80: fee_delta(80, 100) = 0 (ilog2 granularity) => priority 0
            // Txs with blob_fee=63: fee_delta(63, 100) = -2 => priority -2
            //
            // Priority 0 txs come first (best), then priority -2 (worst).
            // Within same priority, ties broken by submission_id.
            TransactionOrdering {
                fees: vec![
                    TransactionFees {
                        max_blob_fee: 80,
                        max_priority_fee_per_gas: 4,
                        max_fee_per_gas: 630,
                    },
                    TransactionFees {
                        max_blob_fee: 80,
                        max_priority_fee_per_gas: 1,
                        max_fee_per_gas: 800,
                    },
                    TransactionFees {
                        max_blob_fee: 63,
                        max_priority_fee_per_gas: 3,
                        max_fee_per_gas: 800,
                    },
                    TransactionFees {
                        max_blob_fee: 63,
                        max_priority_fee_per_gas: 2,
                        max_fee_per_gas: 630,
                    },
                ],
                network_fees: PendingFees { base_fee: 1000, blob_fee: 100 },
            },
        ];

        for ordering in vectors {
            // create a new pool each time
            let mut pool = BlobTransactions::default();

            // create tx from fees
            let txs = ordering
                .fees
                .iter()
                .map(|fees| {
                    MockTransaction::eip4844()
                        .with_blob_fee(fees.max_blob_fee)
                        .with_priority_fee(fees.max_priority_fee_per_gas)
                        .with_max_fee(fees.max_fee_per_gas)
                })
                .collect::<Vec<_>>();

            for tx in &txs {
                pool.add_transaction(factory.validated_arc(tx.clone()));
            }

            // update fees and resort the pool
            pool.pending_fees = ordering.network_fees;
            pool.reprioritize();

            // now iterate through the pool and make sure they're in the same order as the original
            // fees - map to TransactionFees so it's easier to compare the ordering without having
            // to see irrelevant fields
            let actual_txs = pool
                .eviction_order
                .as_ref()
                .expect("reprioritize builds ordered set")
                .values()
                .map(|id| {
                    let tx = pool.get(id).expect("tx exists");
                    TransactionFees {
                        max_blob_fee: tx.transaction.max_fee_per_blob_gas().unwrap_or_default(),
                        max_priority_fee_per_gas: tx.transaction.priority_fee_or_price(),
                        max_fee_per_gas: tx.transaction.max_fee_per_gas(),
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(
                ordering.fees, actual_txs,
                "ordering mismatch, expected: {:#?}, actual: {:#?}",
                ordering.fees, actual_txs
            );
        }
    }

    #[test]
    fn priority_tests() {
        // Test vectors from:
        // <https://github.com/ethereum/go-ethereum/blob/e91cdb49beb4b2a3872b5f2548bf2d6559e4f561/core/txpool/blobpool/priority_test.go#L27-L49>
        let vectors = vec![
            (7u128, 10u128, 2i64),
            (17_200_000_000, 17_200_000_000, 0),
            (9_853_941_692, 11_085_092_510, 0),
            (11_544_106_391, 10_356_781_100, 0),
            (17_200_000_000, 7, -7),
            (7, 17_200_000_000, 7),
        ];

        for (base_fee, tx_fee, expected) in vectors {
            let actual = fee_delta(tx_fee, base_fee);
            assert_eq!(
                actual, expected,
                "fee_delta({tx_fee}, {base_fee}) = {actual}, expected: {expected}"
            );
        }
    }

    #[test]
    fn test_empty_pool_operations() {
        let mut pool: BlobTransactions<MockTransaction> = BlobTransactions::default();

        // Ensure pool is empty
        assert!(pool.is_empty());
        assert_eq!(pool.len(), 0);
        assert_eq!(pool.size(), 0);

        // Attempt to remove a non-existent transaction
        let non_existent_id = TransactionId::new(0.into(), 0);
        assert!(pool.remove_transaction(&non_existent_id).is_none());

        // Check contains method on empty pool
        assert!(!pool.contains(&non_existent_id));
    }

    #[test]
    fn test_transaction_removal() {
        let mut factory = MockTransactionFactory::default();
        let mut pool = BlobTransactions::default();

        // Add a transaction
        let tx = factory.validated_arc(MockTransaction::eip4844());
        let tx_id = *tx.id();
        pool.add_transaction(tx);

        // Remove the transaction
        let removed = pool.remove_transaction(&tx_id);
        assert!(removed.is_some());
        assert_eq!(*removed.unwrap().id(), tx_id);
        assert!(pool.is_empty());
    }

    #[test]
    fn test_satisfy_attributes_empty_pool() {
        let pool: BlobTransactions<MockTransaction> = BlobTransactions::default();
        let attributes = BestTransactionsAttributes { blob_fee: Some(100), basefee: 100 };
        // Satisfy attributes on an empty pool should return an empty vector
        let satisfied = pool.satisfy_attributes(attributes);
        assert!(satisfied.is_empty());
    }

    #[test]
    #[should_panic(expected = "transaction is not a blob tx")]
    fn test_add_non_blob_transaction() {
        // Ensure that adding a non-blob transaction causes a panic
        let mut factory = MockTransactionFactory::default();
        let mut pool = BlobTransactions::default();
        let tx = factory.validated_arc(MockTransaction::eip1559()); // Not a blob transaction
        pool.add_transaction(tx);
    }

    #[test]
    #[should_panic(expected = "transaction already included")]
    fn test_add_duplicate_blob_transaction() {
        // Ensure that adding a duplicate blob transaction causes a panic
        let mut factory = MockTransactionFactory::default();
        let mut pool = BlobTransactions::default();
        let tx = factory.validated_arc(MockTransaction::eip4844());
        pool.add_transaction(tx.clone()); // First addition
        pool.add_transaction(tx); // Attempt to add the same transaction again
    }

    #[test]
    fn test_remove_transactions_until_limit() {
        // Test truncating the pool until it satisfies the given size limit
        let mut factory = MockTransactionFactory::default();
        let mut pool = BlobTransactions::default();
        let tx1 = factory.validated_arc(MockTransaction::eip4844().with_size(100));
        let tx2 = factory.validated_arc(MockTransaction::eip4844().with_size(200));
        let tx3 = factory.validated_arc(MockTransaction::eip4844().with_size(300));

        // Add transactions to the pool
        pool.add_transaction(tx1);
        pool.add_transaction(tx2);
        pool.add_transaction(tx3);

        // Set a size limit that requires truncation
        let limit = SubPoolLimit { max_txs: 2, max_size: 300 };
        let removed = pool.truncate_pool(limit);

        // Check that only one transaction was removed to satisfy the limit
        assert_eq!(removed.len(), 1);
        assert_eq!(pool.len(), 2);
        assert!(pool.size() <= limit.max_size);
    }

    #[test]
    fn test_empty_pool_invariants() {
        // Ensure that the invariants hold for an empty pool
        let pool: BlobTransactions<MockTransaction> = BlobTransactions::default();
        pool.assert_invariants();
        assert!(pool.is_empty());
        assert_eq!(pool.size(), 0);
        assert_eq!(pool.len(), 0);
    }
}
