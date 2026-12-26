//! Pending transactions

use crate::{
    identifier::{SenderId, TransactionId},
    pool::{
        best::{BestTransactions, BestTransactionsWithFees},
        size::SizeTracker,
    },
    LocalTransactionConfig, Priority, SubPoolLimit, TransactionOrdering, ValidPoolTransaction,
};
use imbl::OrdMap;
use rustc_hash::FxHashMap;
use std::{
    cmp::Ordering,
    collections::{btree_set, hash_map::Entry, BTreeSet},
    iter::Peekable,
    ops::Bound::{Excluded, Included, Unbounded},
    sync::Arc,
};
use tokio::sync::broadcast;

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
#[derive(Debug, Clone)]
pub struct PendingPool<T: TransactionOrdering> {
    /// How to order transactions.
    ordering: T,
    /// Keeps track of transactions inserted in the pool.
    ///
    /// This way we can determine when transactions were submitted to the pool.
    submission_id: u64,
    /// _All_ Transactions that are currently inside the pool grouped by their identifier.
    by_id: OrdMap<TransactionId, PendingTransaction<T>>,
    /// The highest nonce transactions for each sender - like the `independent` set, but the
    /// highest instead of lowest nonce.
    highest_nonces: FxHashMap<SenderId, PendingTransaction<T>>,
    /// The values of `highest_nonces`, ordered from worst to best.
    ///
    /// This is the order in which [`Self::remove_to_limit`] removes transactions. `None` means
    /// that it is not built. [`Self::remove_to_limit`] builds it and every later change of
    /// `highest_nonces` updates it. A fee update that rebuilds the pool drops it, and so does
    /// [`Self::clear_highest_nonces_by_priority`]. A pool that stays within its limit never
    /// builds it.
    highest_nonces_by_priority: Option<HighestNoncesByPriority<T>>,
    /// Independent transactions that can be included directly and don't require other
    /// transactions.
    independent_transactions: FxHashMap<SenderId, PendingTransaction<T>>,
    /// EIP-4844 transactions indexed by `(max_fee_per_blob_gas, id)` for fast `update_blob_fee`.
    pending_blobs: BTreeSet<(Option<u128>, TransactionId)>,
    /// Keeps track of the size of this pool.
    ///
    /// See also [`reth_primitives_traits::InMemorySize::size`].
    size_of: SizeTracker,
    /// Used to broadcast new transactions that have been added to the `PendingPool` to existing
    /// `static_files` of this pool.
    new_transaction_notifier: broadcast::Sender<PendingTransaction<T>>,
    /// Which transactions count as local, which `truncate_pool` removes last.
    local_transactions_config: Arc<LocalTransactionConfig>,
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
            by_id: Default::default(),
            independent_transactions: Default::default(),
            highest_nonces: Default::default(),
            highest_nonces_by_priority: Default::default(),
            pending_blobs: Default::default(),
            size_of: Default::default(),
            new_transaction_notifier,
            local_transactions_config: Default::default(),
        }
    }

    /// Sets which transactions are local and removed last by [`Self::truncate_pool`].
    ///
    /// By default, only transactions with a local origin are.
    pub fn with_local_transactions_config(mut self, config: Arc<LocalTransactionConfig>) -> Self {
        self.local_transactions_config = config;
        // The eviction order splits transactions by the old config.
        self.clear_highest_nonces_by_priority();
        self
    }

    /// Clear all transactions from the pool without resetting other values.
    /// Used for atomic reordering during basefee update.
    ///
    /// # Returns
    ///
    /// Returns all transactions by id.
    fn clear_transactions(&mut self) -> OrdMap<TransactionId, PendingTransaction<T>> {
        self.independent_transactions.clear();
        self.highest_nonces.clear();
        self.highest_nonces_by_priority = None;
        self.pending_blobs.clear();
        self.size_of.reset();
        std::mem::take(&mut self.by_id)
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
        BestTransactions {
            all: self.by_id.clone(),
            independent: self.independent_transactions.values().cloned().collect(),
            invalid: Default::default(),
            new_transaction_receiver: Some(self.new_transaction_notifier.subscribe()),
            last_priority: None,
            skip_blobs: false,
            allow_updates_out_of_order: false,
            submission_id_offset: 0,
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
        let mut best = self.best();
        best.submission_id_offset = unlocked.len() as u64;
        for (submission_id, tx) in (self.submission_id..).zip(unlocked) {
            debug_assert!(!best.all.contains_key(tx.id()), "transaction already included");
            let priority = self.ordering.priority(&tx.transaction, base_fee);
            let tx_id = *tx.id();
            let transaction = PendingTransaction { submission_id, transaction: tx, priority };
            if best.ancestor(&tx_id).is_none() {
                best.independent.insert(transaction.clone());
            }
            best.all.insert(tx_id, transaction);
        }

        BestTransactionsWithFees { best, base_fee, base_fee_per_blob_gas }
    }

    /// Returns an iterator over all transactions in the pool
    pub(crate) fn all(
        &self,
    ) -> impl ExactSizeIterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        self.by_id.values().map(|tx| tx.transaction.clone())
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
        if !self.pending_blobs.first().is_some_and(|&(fee, _)| fee < Some(blob_fee)) {
            return Vec::new()
        }

        let mut priced_out = Vec::new();
        while let Some(&(fee, id)) = self.pending_blobs.first() {
            if fee >= Some(blob_fee) {
                break
            }
            self.pending_blobs.pop_first();
            priced_out.push(id);
        }

        // Sort by transaction ID so lower nonces are removed first and downstream pools receive
        // them in nonce order.
        priced_out.sort_unstable();

        let mut removed = Vec::new();
        for id in priced_out {
            if !self.by_id.contains_key(&id) {
                continue
            }
            let descendants = self
                .by_id
                .range((Included(id), Included(TransactionId::new(id.sender, u64::MAX))))
                .map(|(&tx_id, _)| tx_id)
                .collect::<Vec<_>>();
            for tx_id in descendants {
                if let Some(tx) = self.remove_transaction(&tx_id) {
                    removed.push(tx);
                }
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
        // Create a collection for removed transactions.
        let mut removed = Vec::new();

        // Drain and iterate over all transactions.
        let mut transactions_iter = self.clear_transactions().into_iter().peekable();
        let mut highest: Option<TransactionId> = None;
        while let Some((id, mut tx)) = transactions_iter.next() {
            self.flush_highest_nonce(&mut highest, Some(id.sender));
            if tx.transaction.max_fee_per_gas() < base_fee as u128 {
                // Add this tx to the removed collection since it no longer satisfies the base fee
                // condition. Decrease the total pool size.
                removed.push(Arc::clone(&tx.transaction));

                // Remove all dependent transactions. Draining the rest of the sender here is what
                // keeps the tracked `highest` correct, see `flush_highest_nonce`.
                'this: while let Some((next_id, next_tx)) = transactions_iter.peek() {
                    if next_id.sender != id.sender {
                        break 'this
                    }
                    removed.push(Arc::clone(&next_tx.transaction));
                    transactions_iter.next();
                }
            } else {
                // Re-insert the transaction with new priority.
                tx.priority = self.ordering.priority(&tx.transaction.transaction, base_fee);

                self.size_of += tx.transaction.size();
                if highest.is_none() {
                    // first kept transaction of this sender, hence the independent one
                    self.independent_transactions.insert(id.sender, tx.clone());
                }
                if tx.transaction.is_eip4844() {
                    self.pending_blobs.insert((tx.transaction.max_fee_per_blob_gas(), id));
                }
                highest = Some(id);
                self.by_id.insert(id, tx);
            }
        }
        self.flush_highest_nonce(&mut highest, None);

        removed
    }

    /// Writes the transaction tracked by the `update_base_fee` rebuild loop to
    /// `highest_nonces` if the loop has moved on to `next_sender`.
    ///
    /// The pool is drained in ascending `(sender, nonce)` order, so the highest kept nonce of a
    /// sender is only known once the drain reaches the next sender or the end of the pool. This
    /// relies on the loops removing all remaining transactions of a sender once one of them no
    /// longer satisfies the fee, otherwise the tracked transaction would not be the highest kept
    /// one.
    fn flush_highest_nonce(
        &mut self,
        tracked: &mut Option<TransactionId>,
        next_sender: Option<SenderId>,
    ) {
        if let Some(id) = tracked.take_if(|id| Some(id.sender) != next_sender) &&
            let Some(tx) = self.by_id.get(&id).cloned()
        {
            self.highest_nonces.insert(id.sender, tx);
        }
    }

    /// Updates the independent transaction and highest nonces set, assuming the given transaction
    /// is being _added_ to the pool.
    fn update_independents_and_highest_nonces(&mut self, tx: &PendingTransaction<T>) {
        match self.highest_nonces.entry(tx.transaction.sender_id()) {
            Entry::Occupied(mut entry) => {
                if entry.get().transaction.nonce() < tx.transaction.nonce() {
                    if let Some(index) = &mut self.highest_nonces_by_priority {
                        index.remove(entry.get(), &self.local_transactions_config);
                        index.insert(tx.clone(), &self.local_transactions_config);
                    }
                    *entry.get_mut() = tx.clone();
                }
            }
            Entry::Vacant(entry) => {
                if let Some(index) = &mut self.highest_nonces_by_priority {
                    index.insert(tx.clone(), &self.local_transactions_config);
                }
                entry.insert(tx.clone());
            }
        }
        match self.independent_transactions.entry(tx.transaction.sender_id()) {
            Entry::Occupied(mut entry) => {
                if entry.get().transaction.nonce() > tx.transaction.nonce() {
                    *entry.get_mut() = tx.clone();
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(tx.clone());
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
        debug_assert!(
            !self.contains(tx.id()),
            "transaction already included {:?}",
            self.get(tx.id()).unwrap().transaction
        );

        // keep track of size
        self.size_of += tx.size();

        let tx_id = *tx.id();

        let submission_id = self.next_id();
        let priority = self.ordering.priority(&tx.transaction, base_fee);
        let tx = PendingTransaction { submission_id, transaction: tx, priority };

        self.update_independents_and_highest_nonces(&tx);

        // send the new transaction to any existing pendingpool static file iterators
        if self.new_transaction_notifier.receiver_count() > 0 {
            let _ = self.new_transaction_notifier.send(tx.clone());
        }

        if tx.transaction.is_eip4844() {
            self.pending_blobs.insert((tx.transaction.max_fee_per_blob_gas(), tx_id));
        }
        self.by_id.insert(tx_id, tx);
    }

    /// Removes the transaction from the pool.
    ///
    /// Note: If the sender has a transaction with a higher nonce, the lowest of them advances to
    /// the best queue.
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        if let Some(lowest) = self.independent_transactions.get(&id.sender) &&
            lowest.transaction.nonce() == id.nonce
        {
            self.independent_transactions.remove(&id.sender);
            // Mark the sender's next transaction as independent. It need not be the descendant: a
            // canonical update can prune a mined nonce before it discards the stale lower one.
            if let Some((_, unlocked)) = self
                .by_id
                .range((Excluded(*id), Included(TransactionId::new(id.sender, u64::MAX))))
                .next()
            {
                self.independent_transactions.insert(id.sender, unlocked.clone());
            }
        }

        let tx = self.by_id.remove(id)?;
        if tx.transaction.is_eip4844() {
            self.pending_blobs.remove(&(tx.transaction.max_fee_per_blob_gas(), *id));
        }
        self.size_of -= tx.transaction.size();

        match self.highest_nonces.entry(id.sender) {
            Entry::Occupied(mut entry) => {
                if entry.get().transaction.nonce() == id.nonce {
                    if let Some(index) = &mut self.highest_nonces_by_priority {
                        index.remove(entry.get(), &self.local_transactions_config);
                    }
                    // we just removed the tx with the highest nonce for this sender, find the
                    // highest remaining tx from that sender
                    if let Some((_, new_highest)) = self
                        .by_id
                        .range((
                            id.sender.start_bound(),
                            Included(TransactionId::new(id.sender, u64::MAX)),
                        ))
                        .next_back()
                    {
                        // insert the new highest nonce for this sender
                        if let Some(index) = &mut self.highest_nonces_by_priority {
                            index.insert(new_highest.clone(), &self.local_transactions_config);
                        }
                        entry.insert(new_highest.clone());
                    } else {
                        entry.remove();
                    }
                }
            }
            Entry::Vacant(_) => {
                debug_assert!(
                    false,
                    "removed transaction without a tracked highest nonce {:?}",
                    id
                );
            }
        }

        Some(tx.transaction)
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
        // keep track of transactions to remove and how many have been removed so far
        let original_length = self.len();
        let mut removed = Vec::new();
        let mut total_removed = 0;

        // track total `size` of transactions to remove
        let original_size = self.size();
        let mut total_size = 0;

        loop {
            // we can reuse the temp array
            removed.clear();

            // We prefer removing transactions with lower ordering. The first pass builds the
            // index if it is not built.
            let mut worst_transactions = self
                .highest_nonces_by_priority
                .get_or_insert_with(|| {
                    HighestNoncesByPriority::new(
                        self.highest_nonces.values().cloned(),
                        &self.local_transactions_config,
                    )
                })
                .iter(remove_locals)
                .peekable();

            // no eligible transactions left to remove
            if worst_transactions.peek().is_none() {
                return
            }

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

            // loop through the highest nonces set, removing transactions until we reach the limit
            for tx in worst_transactions.take(removal_candidates) {
                // return early if the pool is under limits
                if !limit.is_exceeded(original_length - total_removed, original_size - total_size) {
                    // need to remove remaining transactions before exiting
                    for id in &removed {
                        if let Some(tx) = self.remove_transaction(id) {
                            end_removed.push(tx);
                        }
                    }

                    return
                }

                total_size += tx.transaction.size();
                total_removed += 1;
                removed.push(*tx.transaction.id());
            }

            // remove the transactions from this iteration
            for id in &removed {
                if let Some(tx) = self.remove_transaction(id) {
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
    /// This first truncates all of the non-local transactions in the pool, as decided by the
    /// configured [`LocalTransactionConfig`]. If the subpool is still not under the limit, this
    /// truncates the entire pool, including local transactions. The removed transactions are
    /// returned.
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
    pub(crate) fn len(&self) -> usize {
        self.by_id.len()
    }

    /// All transactions grouped by id
    pub const fn by_id(&self) -> &OrdMap<TransactionId, PendingTransaction<T>> {
        &self.by_id
    }

    /// Independent transactions
    pub const fn independent_transactions(&self) -> &FxHashMap<SenderId, PendingTransaction<T>> {
        &self.independent_transactions
    }

    /// Subscribes to new transactions
    pub fn new_transaction_receiver(&self) -> broadcast::Receiver<PendingTransaction<T>> {
        self.new_transaction_notifier.subscribe()
    }

    /// Whether the pool is empty
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Returns `true` if the transaction with the given id is already included in this pool.
    pub(crate) fn contains(&self, id: &TransactionId) -> bool {
        self.by_id.contains_key(id)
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
        self.by_id
            .range((sender.start_bound(), Unbounded))
            .take_while(move |(other, _)| sender == other.sender)
            .map(|(tx_id, _)| tx_id)
    }

    /// Returns an iterator over all transactions for the given sender, using a `BTree` range
    /// query.
    pub(crate) fn txs_by_sender(
        &self,
        sender: SenderId,
    ) -> impl Iterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        self.by_id
            .range((sender.start_bound(), Unbounded))
            .take_while(move |(other, _)| sender == other.sender)
            .map(|(_, tx)| tx.transaction.clone())
    }

    /// Retrieves a transaction with the given ID from the pool, if it exists.
    fn get(&self, id: &TransactionId) -> Option<&PendingTransaction<T>> {
        self.by_id.get(id)
    }

    /// Returns a reference to the independent transactions in the pool
    #[cfg(test)]
    pub(crate) const fn independent(&self) -> &FxHashMap<SenderId, PendingTransaction<T>> {
        &self.independent_transactions
    }

    /// Asserts that the per-sender side maps are consistent with `by_id`.
    ///
    /// Every sender in `by_id` must be tracked with its lowest nonce transaction in
    /// `independent_transactions` and its highest nonce transaction in `highest_nonces`, no other
    /// sender may be tracked, `highest_nonces_by_priority` must hold exactly the values of
    /// `highest_nonces` if it is built, each in the set of its local policy, and the tracked size
    /// must match the size of all transactions.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        let mut senders = 0;
        let mut txs = self.by_id.iter().peekable();
        while let Some((lowest_id, lowest)) = txs.next() {
            let sender = lowest_id.sender;
            senders += 1;

            let mut highest = lowest;
            while let Some((_, tx)) = txs.next_if(|(id, _)| id.sender == sender) {
                highest = tx;
            }

            let independent = self
                .independent_transactions
                .get(&sender)
                .unwrap_or_else(|| panic!("no independent transaction tracked for {sender:?}"));
            assert_eq!(
                independent, lowest,
                "independent transaction of {sender:?} does not match its lowest nonce pool entry"
            );
            let tracked_highest = self
                .highest_nonces
                .get(&sender)
                .unwrap_or_else(|| panic!("no highest nonce tracked for {sender:?}"));
            assert_eq!(
                tracked_highest, highest,
                "highest nonce of {sender:?} does not match its highest nonce pool entry"
            );
            if let Some(index) = &self.highest_nonces_by_priority {
                let by_priority = if tracked_highest.is_local(&self.local_transactions_config) {
                    &index.local
                } else {
                    &index.non_local
                };
                assert!(
                    by_priority.contains(tracked_highest),
                    "highest nonce of {sender:?} is not tracked in highest_nonces_by_priority"
                );
            }
        }

        assert_eq!(
            self.independent_transactions.len(),
            senders,
            "independent_transactions tracks senders without transactions"
        );
        assert_eq!(
            self.highest_nonces.len(),
            senders,
            "highest_nonces tracks senders without transactions"
        );
        if let Some(index) = &self.highest_nonces_by_priority {
            assert_eq!(
                index.non_local.len() + index.local.len(),
                senders,
                "highest_nonces_by_priority tracks transactions that are not a highest nonce"
            );
        }
        assert_eq!(
            self.size(),
            self.by_id.values().map(|tx| tx.transaction.size()).sum::<usize>(),
            "size_of does not match the size of all transactions"
        );
        let expected_blobs = self
            .by_id
            .iter()
            .filter(|(_, tx)| tx.transaction.is_eip4844())
            .map(|(&id, tx)| (tx.transaction.max_fee_per_blob_gas(), id))
            .collect::<BTreeSet<_>>();
        assert_eq!(
            self.pending_blobs, expected_blobs,
            "pending_blobs index out of sync with by_id"
        );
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

    /// Whether `config` treats the transaction as local, including its local addresses and
    /// `no_exemptions`.
    fn is_local(&self, config: &LocalTransactionConfig) -> bool {
        config.is_local(self.transaction.origin, self.transaction.sender_ref())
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

/// The highest nonce transaction of each sender in a [`PendingPool`], ordered from worst to best.
///
/// Local transactions are kept in their own set, so that an iteration without them never visits
/// them. The local policy decides which set holds a transaction, and changing it drops the index,
/// so a transaction is always looked up in the set it was inserted into.
#[derive(Debug, Clone)]
struct HighestNoncesByPriority<T: TransactionOrdering> {
    /// The transactions that are not local.
    non_local: BTreeSet<PendingTransaction<T>>,
    /// The local transactions.
    local: BTreeSet<PendingTransaction<T>>,
}

impl<T: TransactionOrdering> HighestNoncesByPriority<T> {
    /// Sorts the transactions into the local and non-local sets of `config`.
    fn new(
        txs: impl Iterator<Item = PendingTransaction<T>>,
        config: &LocalTransactionConfig,
    ) -> Self {
        let (local, non_local) = txs.partition::<Vec<_>, _>(|tx| tx.is_local(config));
        // Partitioning into the sets directly would insert one transaction at a time. Collecting
        // a `Vec` sorts it once.
        Self { non_local: non_local.into_iter().collect(), local: local.into_iter().collect() }
    }

    /// Inserts the transaction into its set.
    fn insert(&mut self, tx: PendingTransaction<T>, config: &LocalTransactionConfig) {
        self.set_mut(&tx, config).insert(tx);
    }

    /// Removes the transaction from its set.
    fn remove(&mut self, tx: &PendingTransaction<T>, config: &LocalTransactionConfig) {
        self.set_mut(tx, config).remove(tx);
    }

    /// Returns the transactions from worst to best, with the local transactions only if
    /// `include_locals` is set.
    fn iter(&self, include_locals: bool) -> HighestNoncesByPriorityIter<'_, T> {
        let local = if include_locals { self.local.iter() } else { btree_set::Iter::default() };
        HighestNoncesByPriorityIter {
            non_local: self.non_local.iter().peekable(),
            local: local.peekable(),
        }
    }

    /// Returns the set that holds the given transaction.
    fn set_mut(
        &mut self,
        tx: &PendingTransaction<T>,
        config: &LocalTransactionConfig,
    ) -> &mut BTreeSet<PendingTransaction<T>> {
        if tx.is_local(config) {
            &mut self.local
        } else {
            &mut self.non_local
        }
    }
}

/// An iterator over the transactions of a [`HighestNoncesByPriority`], from worst to best.
///
/// This is a named type because [`PendingPool::remove_to_limit`] removes transactions while its
/// iterator is in scope, and the borrow checker assumes that an `impl Iterator` has a destructor.
struct HighestNoncesByPriorityIter<'a, T: TransactionOrdering> {
    non_local: Peekable<btree_set::Iter<'a, PendingTransaction<T>>>,
    local: Peekable<btree_set::Iter<'a, PendingTransaction<T>>>,
}

impl<'a, T: TransactionOrdering> Iterator for HighestNoncesByPriorityIter<'a, T> {
    type Item = &'a PendingTransaction<T>;

    fn next(&mut self) -> Option<Self::Item> {
        // No two transactions compare equal, so the merged order is unique.
        match (self.non_local.peek(), self.local.peek()) {
            (Some(non_local), Some(local)) if local < non_local => self.local.next(),
            (Some(_), _) => self.non_local.next(),
            (None, _) => self.local.next(),
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::{
        pool::blob::BlobTransactions,
        test_utils::{
            MockOrdering, MockTransaction, MockTransactionFactory, MockTransactionSet, MockValidTx,
        },
        PoolTransaction, TransactionOrigin,
    };
    use alloy_consensus::{Transaction, TxType};
    use alloy_primitives::Address;
    use proptest::prelude::*;
    use std::collections::{BTreeMap, HashSet};

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

        assert_eq!(pool.independent_transactions.len(), 1);
        assert_eq!(pool.highest_nonces.len(), 1);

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

    #[reth_concurrency::test]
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
        assert_eq!(pool.highest_nonces[&a0.sender_id()].transaction.nonce(), a0.nonce());
        assert_eq!(pool.independent_transactions[&a0.sender_id()].transaction.nonce(), a0.nonce());
        assert_eq!(pool.highest_nonces[&b1.sender_id()].transaction.nonce(), b1.nonce());
        assert_eq!(pool.independent_transactions[&b0.sender_id()].transaction.nonce(), b0.nonce());
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
    fn evict_worst() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        let t = MockTransaction::eip1559();
        pool.add_transaction(f.validated_arc(t.clone()), 0);

        let t2 = MockTransaction::eip1559().inc_price_by(10);
        pool.add_transaction(f.validated_arc(t2), 0);

        // First transaction should be evicted.
        assert_eq!(
            pool.highest_nonces.values().min().map(|tx| *tx.transaction.hash()),
            Some(*t.hash())
        );

        // truncate pool with max size = 1, ensure it's the same transaction
        let removed = pool.truncate_pool(SubPoolLimit { max_txs: 1, max_size: usize::MAX });
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].hash(), t.hash());
    }

    #[reth_concurrency::test]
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
            .highest_nonces
            .values()
            .map(|tx| (tx.transaction.sender(), tx.transaction.nonce()))
            .collect::<HashSet<_>>();
        assert_eq!(expected_highest_nonces, actual_highest_nonces);
        pool.assert_invariants();
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
    fn local_config_change_rebuilds_eviction_order() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let limit = |max_txs| SubPoolLimit { max_txs, max_size: usize::MAX };

        // The local tx pays the lowest price.
        let local = Arc::new(f.validated_with_origin(
            TransactionOrigin::Local,
            MockTransaction::eip1559().with_gas_price(10),
        ));
        let [b0, c0] =
            [20, 30].map(|price| f.validated_arc(MockTransaction::eip1559().with_gas_price(price)));
        for tx in [&local, &b0, &c0] {
            pool.add_transaction(tx.clone(), 0);
        }

        // The first truncation builds the order with the local tx exempt.
        let removed = pool.truncate_pool(limit(2));
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id(), b0.id());

        // Without exemptions, the local tx is the worst.
        let mut pool = pool.with_local_transactions_config(Arc::new(LocalTransactionConfig {
            no_exemptions: true,
            ..Default::default()
        }));
        pool.assert_invariants();
        let removed = pool.truncate_pool(limit(1));
        pool.assert_invariants();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id(), local.id());
    }

    #[reth_concurrency::test]
    fn built_eviction_order_follows_local_addresses() {
        let mut f = MockTransactionFactory::default();
        let limit = |max_txs| SubPoolLimit { max_txs, max_size: usize::MAX };

        // Both senders are local by address only and pay the lowest price.
        let l = MockTransaction::eip1559().with_gas_price(10);
        let m = MockTransaction::eip1559().with_gas_price(10);
        let mut pool = PendingPool::new(MockOrdering::default()).with_local_transactions_config(
            Arc::new(LocalTransactionConfig {
                local_addresses: [l.sender(), m.sender()].into_iter().collect(),
                ..Default::default()
            }),
        );
        let l0 = f.validated_arc(l.clone());
        let l1 = f.validated_arc(l.inc_nonce().rng_hash());
        let m0 = f.validated_arc(m);
        let [b0, c0] =
            [20, 30].map(|price| f.validated_arc(MockTransaction::eip1559().with_gas_price(price)));
        for tx in [&l0, &b0, &c0] {
            pool.add_transaction(tx.clone(), 0);
        }

        // The first truncation builds the order.
        let removed = pool.truncate_pool(limit(2));
        pool.assert_invariants();
        assert_eq!(removed[0].id(), b0.id());

        // Every later change of a sender's highest nonce keeps it in the local set.
        pool.add_transaction(l1.clone(), 0);
        pool.assert_invariants();
        pool.add_transaction(m0, 0);
        pool.assert_invariants();
        pool.remove_transaction(l1.id());
        pool.assert_invariants();
        let removed = pool.truncate_pool(limit(2));
        pool.assert_invariants();
        assert_eq!(removed[0].id(), c0.id());
    }

    // <https://github.com/paradigmxyz/reth/issues/12340>
    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
    fn update_blob_fee_keeps_transactions_that_satisfy_the_fee() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        let blob = f.validated_arc(MockTransaction::eip4844().with_blob_fee(150));
        // A transaction without blobs has no blob fee to compare.
        let plain = f.validated_arc(MockTransaction::eip1559());
        for tx in [&blob, &plain] {
            pool.add_transaction(tx.clone(), 0);
        }

        assert!(pool.update_blob_fee(100).is_empty());
        assert_eq!(pool.len(), 2);
        pool.assert_invariants();
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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
        let highest = pool.highest_nonces.get(&sender_id).unwrap();
        assert_eq!(highest.transaction.nonce(), 2);
        pool.assert_invariants();
    }

    #[reth_concurrency::test]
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
        let highest = pool.highest_nonces.get(&sender_id).unwrap();
        assert_eq!(highest.transaction.nonce(), 2);
        let id2 = TransactionId::new(sender_id, 2);
        let _ = pool.remove_transaction(&id2);
        let highest = pool.highest_nonces.get(&sender_id).unwrap();
        assert_eq!(highest.transaction.nonce(), 1);
        pool.assert_invariants();
    }

    #[reth_concurrency::test]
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
        assert!(!pool.highest_nonces.contains_key(&sender_id));
        pool.assert_invariants();
    }

    #[test]
    fn test_update_blob_fee_evicts_priced_out_blobs_and_descendants() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());

        let sender_a = Address::with_last_byte(0x01);
        let sender_b = Address::with_last_byte(0x02);
        let sender_c = Address::with_last_byte(0x03);

        // Sender A: non-blob nonce 0, priced-out blob nonce 1, non-blob descendant nonce 2.
        pool.add_transaction(
            f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(sender_a)
                    .set_nonce(0)
                    .set_max_fee(100)
                    .clone(),
            ),
            0,
        );
        pool.add_transaction(
            f.validated_arc(
                MockTransaction::eip4844()
                    .set_sender(sender_a)
                    .set_nonce(1)
                    .set_max_fee(100)
                    .clone()
                    .with_blob_fee(50),
            ),
            0,
        );
        pool.add_transaction(
            f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(sender_a)
                    .set_nonce(2)
                    .set_max_fee(100)
                    .clone(),
            ),
            0,
        );
        // Sender B: blob above new fee stays.
        pool.add_transaction(
            f.validated_arc(
                MockTransaction::eip4844()
                    .set_sender(sender_b)
                    .set_nonce(0)
                    .set_max_fee(100)
                    .clone()
                    .with_blob_fee(200),
            ),
            0,
        );
        // Sender C: non-blob tx stays.
        pool.add_transaction(
            f.validated_arc(
                MockTransaction::eip1559()
                    .set_sender(sender_c)
                    .set_nonce(0)
                    .set_max_fee(100)
                    .clone(),
            ),
            0,
        );
        pool.assert_invariants();

        // No-op when blob fee <= all blobs.
        assert!(pool.update_blob_fee(50).is_empty());
        assert_eq!(pool.len(), 5);
        pool.assert_invariants();

        // Raising blob fee to 100 removes sender A nonces 1 and 2, keeping nonce 0 and B/C.
        let removed = pool.update_blob_fee(100);
        assert_eq!(removed.len(), 2);
        assert_eq!(pool.len(), 3);
        let removed_nonces: Vec<_> = removed.iter().map(|tx| (tx.sender(), tx.nonce())).collect();
        assert!(removed_nonces.contains(&(sender_a, 1)));
        assert!(removed_nonces.contains(&(sender_a, 2)));
        pool.assert_invariants();
    }

    #[test]
    fn test_update_blob_fee_returns_same_sender_txs_in_nonce_order() {
        let mut f = MockTransactionFactory::default();
        let mut pool = PendingPool::new(MockOrdering::default());
        let sender = Address::with_last_byte(0x01);

        let tx0 = f.validated_arc(
            MockTransaction::eip4844()
                .set_sender(sender)
                .set_nonce(0)
                .set_max_fee(100)
                .clone()
                .with_blob_fee(100),
        );
        let tx1 = f.validated_arc(
            MockTransaction::eip4844()
                .set_sender(sender)
                .set_nonce(1)
                .set_max_fee(100)
                .clone()
                .with_blob_fee(99),
        );
        pool.add_transaction(tx0.clone(), 0);
        pool.add_transaction(tx1.clone(), 0);

        let removed = pool.update_blob_fee(101);
        let removed_ids: Vec<_> = removed.iter().map(|tx| *tx.id()).collect();
        assert_eq!(removed_ids, vec![*tx0.id(), *tx1.id()]);
        assert!(pool.is_empty());
        pool.assert_invariants();
    }

    #[derive(Debug, Clone)]
    enum PendingBlobOp {
        AddEip1559 { sender: u8, nonce: u64, max_fee: u128, tip: u128 },
        AddBlob { sender: u8, nonce: u64, max_fee: u128, tip: u128, blob_fee: u128 },
        Remove { sender: u8, nonce: u64 },
        UpdateBlobFee { blob_fee: u128, truncate_cap: usize },
    }

    fn pending_blob_op_strategy() -> impl Strategy<Value = PendingBlobOp> {
        prop_oneof![
            2 => (0u8..5, 0u64..4, 100u128..200, 1u128..50).prop_map(
                |(sender, nonce, max_fee, tip)| PendingBlobOp::AddEip1559 {
                    sender,
                    nonce,
                    max_fee,
                    tip: tip.min(max_fee),
                }
            ),
            4 => (0u8..5, 0u64..4, 100u128..200, 1u128..5, 10u128..120).prop_map(
                |(sender, nonce, max_fee, tip, blob_fee)| PendingBlobOp::AddBlob {
                    sender,
                    nonce,
                    max_fee,
                    tip: tip.min(max_fee),
                    blob_fee,
                }
            ),
            2 => (0u8..5, 0u64..4).prop_map(|(sender, nonce)| PendingBlobOp::Remove { sender, nonce }),
            3 => (0u128..130, 1usize..=3).prop_map(|(blob_fee, truncate_cap)| {
                PendingBlobOp::UpdateBlobFee { blob_fee, truncate_cap }
            }),
        ]
    }

    proptest! {
        #[test]
        fn proptest_update_blob_fee_matches_scan_reference(
            ops in prop::collection::vec(pending_blob_op_strategy(), 1..60)
        ) {
            let mut f = MockTransactionFactory::default();
            let mut pool = PendingPool::new(MockOrdering::default());
            let mut ref_by_id = BTreeMap::new();
            let addrs: Vec<_> = (1u8..=5).map(Address::with_last_byte).collect();
            let sender_ids: Vec<_> =
                addrs.iter().map(|&a| f.ids.sender_id_or_create(a)).collect();

            for op in ops {
                match op {
                    PendingBlobOp::AddEip1559 { sender, nonce, max_fee, tip } => {
                        let tx = f.validated_arc(
                            MockTransaction::eip1559()
                                .set_sender(addrs[sender as usize])
                                .set_nonce(nonce)
                                .set_max_fee(max_fee)
                                .set_priority_fee(tip)
                                .clone(),
                        );
                        if !pool.contains(tx.id()) {
                            pool.add_transaction(tx.clone(), 0);
                            ref_by_id.insert(*tx.id(), tx);
                        }
                    }
                    PendingBlobOp::AddBlob { sender, nonce, max_fee, tip, blob_fee } => {
                        let tx = f.validated_arc(
                            MockTransaction::eip4844()
                                .set_sender(addrs[sender as usize])
                                .set_nonce(nonce)
                                .set_max_fee(max_fee)
                                .set_priority_fee(tip)
                                .clone()
                                .with_blob_fee(blob_fee),
                        );
                        if !pool.contains(tx.id()) {
                            pool.add_transaction(tx.clone(), 0);
                            ref_by_id.insert(*tx.id(), tx);
                        }
                    }
                    PendingBlobOp::Remove { sender, nonce } => {
                        let id = TransactionId::new(sender_ids[sender as usize], nonce);
                        let got = pool.remove_transaction(&id).map(|tx| *tx.hash());
                        let expected = ref_by_id.remove(&id).map(|tx| *tx.hash());
                        prop_assert_eq!(got, expected);
                    }
                    PendingBlobOp::UpdateBlobFee { blob_fee, truncate_cap } => {
                        let removed = pool.update_blob_fee(blob_fee);
                        let got_ids: Vec<_> =
                            removed.iter().map(|tx| (*tx.id(), *tx.hash())).collect();

                        // Reference scan in `by_id` order matching `PendingPool::update_blob_fee`
                        // before the blob index.
                        let mut expected_txs = Vec::new();
                        let mut to_remove = Vec::new();
                        let mut skip_sender: Option<SenderId> = None;
                        for (&id, tx) in &ref_by_id {
                            if skip_sender == Some(id.sender) {
                                to_remove.push(id);
                                continue;
                            }
                            if tx.is_eip4844() && tx.max_fee_per_blob_gas() < Some(blob_fee) {
                                skip_sender = Some(id.sender);
                                to_remove.push(id);
                            }
                        }
                        for id in to_remove {
                            if let Some(tx) = ref_by_id.remove(&id) {
                                expected_txs.push(tx);
                            }
                        }
                        let expected_ids: Vec<_> =
                            expected_txs.iter().map(|tx| (*tx.id(), *tx.hash())).collect();
                        prop_assert_eq!(got_ids, expected_ids);

                        // Also verify downstream `BlobTransactions` routing and tight truncation
                        // produce identical evicted and surviving blob hashes.
                        let mut actual_blobs = BlobTransactions::<MockTransaction>::default();
                        let mut expected_blobs = BlobTransactions::<MockTransaction>::default();
                        for tx in &removed {
                            if tx.is_eip4844() {
                                actual_blobs.add_transaction(tx.clone());
                            }
                        }
                        for tx in &expected_txs {
                            if tx.is_eip4844() {
                                expected_blobs.add_transaction(tx.clone());
                            }
                        }
                        let limit = SubPoolLimit { max_txs: truncate_cap, max_size: usize::MAX };
                        let got_evicted: Vec<_> = actual_blobs
                            .truncate_pool(limit)
                            .into_iter()
                            .map(|tx| (*tx.id(), *tx.hash()))
                            .collect();
                        let exp_evicted: Vec<_> = expected_blobs
                            .truncate_pool(limit)
                            .into_iter()
                            .map(|tx| (*tx.id(), *tx.hash()))
                            .collect();
                        prop_assert_eq!(got_evicted, exp_evicted);
                        let got_surviving: Vec<_> = actual_blobs
                            .all()
                            .map(|tx| (*tx.id(), *tx.hash()))
                            .collect();
                        let exp_surviving: Vec<_> = expected_blobs
                            .all()
                            .map(|tx| (*tx.id(), *tx.hash()))
                            .collect();
                        prop_assert_eq!(got_surviving, exp_surviving);
                    }
                }
                prop_assert_eq!(pool.len(), ref_by_id.len());
                pool.assert_invariants();
            }
        }
    }
}
