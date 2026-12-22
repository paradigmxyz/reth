//! Pending transactions

use crate::{
    identifier::{SenderId, TransactionId},
    pool::{
        best::{BestTransactions, BestTransactionsWithFees},
        priority_index::{cmp_effective_asc, SegmentedIter, TwoRegimePrioritySet},
        size::SizeTracker,
    },
    LocalTransactionConfig, Priority, SubPoolLimit, TransactionOrdering, ValidPoolTransaction,
};
use imbl::OrdMap;
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    cmp::Ordering,
    collections::hash_map::Entry,
    ops::Bound::{Excluded, Included},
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
    /// Per-sender head state: the lowest-nonce (independent) transaction and, when a sender has
    /// more than one pending transaction, its highest-nonce transaction.
    senders: FxHashMap<SenderId, SenderPending<T>>,
    /// Dependent transactions (`nonce > sender.independent.nonce`), keyed by `(sender, nonce)`.
    /// Empty for single-tx-per-sender pools; cloned in O(1) by [`BestTransactions`].
    dependents: OrdMap<TransactionId, DependentTx<T>>,
    /// Non-local independent transactions ordered ascending (worst to best).
    non_local_independent: TwoRegimePrioritySet<T>,
    /// Local independent transactions ordered ascending (worst to best).
    local_independent: TwoRegimePrioritySet<T>,
    /// Highest-nonce transactions of multi-tx non-local senders, ordered ascending.
    multi_tx_highest_non_local: TwoRegimePrioritySet<T>,
    /// Highest-nonce transactions of multi-tx local senders, ordered ascending.
    multi_tx_highest_local: TwoRegimePrioritySet<T>,
    /// Active EIP-4844 transactions in this subpool, enabling O(blobs) blob-fee updates.
    pending_blobs: FxHashSet<TransactionId>,
    /// Highest base fee seen since the last [`Self::update_base_fee`], used with
    /// [`TransactionOrdering::priority_invariant_up_to_base_fee`] to skip uncapped transactions.
    max_seen_base_fee: u64,
    /// Active base fee for the capped regime in [`TwoRegimePrioritySet`].
    current_base_fee: u64,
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

/// Per-sender endpoints in a [`PendingPool`].
#[derive(Debug, Clone)]
struct SenderPending<T: TransactionOrdering> {
    /// Lowest-nonce (independent) transaction for this sender.
    independent: PendingTransaction<T>,
    /// Highest-nonce transaction for this sender when it has more than one pending transaction.
    /// When `None`, `independent` is also the sender's highest-nonce transaction.
    highest: Option<PendingTransaction<T>>,
    /// Whether `independent` currently lives in the `capped` regime of [`TwoRegimePrioritySet`].
    independent_capped: bool,
    /// Whether `highest` currently lives in the `capped` regime of `multi_tx_highest_*`.
    highest_capped: bool,
}

#[cfg(test)]
impl<T: TransactionOrdering> SenderPending<T> {
    /// Returns the sender's highest-nonce pending transaction.
    const fn highest(&self) -> &PendingTransaction<T> {
        match &self.highest {
            Some(tx) => tx,
            None => &self.independent,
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
            senders: Default::default(),
            dependents: Default::default(),
            non_local_independent: Default::default(),
            local_independent: Default::default(),
            multi_tx_highest_non_local: Default::default(),
            multi_tx_highest_local: Default::default(),
            pending_blobs: FxHashSet::default(),
            max_seen_base_fee: 0,
            current_base_fee: 0,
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
        if !self.senders.is_empty() {
            let mut non_local_indep = TwoRegimePrioritySet::default();
            let mut local_indep = TwoRegimePrioritySet::default();
            let mut multi_non_local = TwoRegimePrioritySet::default();
            let mut multi_local = TwoRegimePrioritySet::default();

            for entry in self.senders.values_mut() {
                let mut tx = entry.independent.clone();
                if entry.independent_capped {
                    tx.priority =
                        self.ordering.priority(&tx.transaction.transaction, self.current_base_fee);
                    entry.independent.priority = tx.priority.clone();
                }
                let is_local = tx.is_local(&self.local_transactions_config);
                let target = if is_local { &mut local_indep } else { &mut non_local_indep };
                entry.independent_capped =
                    target.insert(tx, &self.ordering, self.current_base_fee, self.current_base_fee);
                if let Some(highest) = &mut entry.highest {
                    if entry.highest_capped {
                        highest.priority = self
                            .ordering
                            .priority(&highest.transaction.transaction, self.current_base_fee);
                    }
                    let target = if highest.is_local(&self.local_transactions_config) {
                        &mut multi_local
                    } else {
                        &mut multi_non_local
                    };
                    entry.highest_capped = target.insert(
                        highest.clone(),
                        &self.ordering,
                        self.current_base_fee,
                        self.current_base_fee,
                    );
                }
            }

            self.non_local_independent = non_local_indep;
            self.local_independent = local_indep;
            self.multi_tx_highest_non_local = multi_non_local;
            self.multi_tx_highest_local = multi_local;
        }
        self
    }

    /// Inserts `tx` into the local or non-local independent priority set.
    fn insert_independent_priority(&mut self, tx: PendingTransaction<T>, base_fee: u64) -> bool {
        if tx.is_local(&self.local_transactions_config) {
            self.local_independent.insert(tx, &self.ordering, base_fee, self.current_base_fee)
        } else {
            self.non_local_independent.insert(tx, &self.ordering, base_fee, self.current_base_fee)
        }
    }

    /// Inserts an already-classified transaction directly into the local or non-local independent
    /// priority set without recomputing its priority against `current_base_fee`.
    fn insert_independent_classified(
        &mut self,
        tx: PendingTransaction<T>,
        kink: u64,
        is_capped: bool,
    ) {
        if tx.is_local(&self.local_transactions_config) {
            self.local_independent.insert_classified(tx, kink, is_capped);
        } else {
            self.non_local_independent.insert_classified(tx, kink, is_capped);
        }
    }

    /// Removes `tx` from the local or non-local independent priority set.
    fn remove_independent_priority(&mut self, tx: &PendingTransaction<T>, is_capped: bool) {
        if tx.is_local(&self.local_transactions_config) {
            self.local_independent.remove(tx, is_capped);
        } else {
            self.non_local_independent.remove(tx, is_capped);
        }
    }

    /// Inserts `tx` into the local or non-local multi-tx highest-nonce set, returning `is_capped`.
    fn insert_multi_highest(&mut self, tx: PendingTransaction<T>, base_fee: u64) -> bool {
        if tx.is_local(&self.local_transactions_config) {
            self.multi_tx_highest_local.insert(tx, &self.ordering, base_fee, self.current_base_fee)
        } else {
            self.multi_tx_highest_non_local.insert(
                tx,
                &self.ordering,
                base_fee,
                self.current_base_fee,
            )
        }
    }

    /// Inserts an already-classified transaction directly into the local or non-local multi-tx
    /// highest-nonce set without recomputing its priority against `current_base_fee`.
    fn insert_multi_highest_classified(
        &mut self,
        tx: PendingTransaction<T>,
        kink: u64,
        is_capped: bool,
    ) {
        if tx.is_local(&self.local_transactions_config) {
            self.multi_tx_highest_local.insert_classified(tx, kink, is_capped);
        } else {
            self.multi_tx_highest_non_local.insert_classified(tx, kink, is_capped);
        }
    }

    /// Removes `tx` from the local or non-local multi-tx highest-nonce set.
    fn remove_multi_highest(&mut self, tx: &PendingTransaction<T>, is_capped: bool) {
        if tx.is_local(&self.local_transactions_config) {
            self.multi_tx_highest_local.remove(tx, is_capped);
        } else {
            self.multi_tx_highest_non_local.remove(tx, is_capped);
        }
    }

    /// Builds a [`DependentTx`] with two-regime classification at `self.current_base_fee`.
    fn make_dependent(&self, mut tx: PendingTransaction<T>, tx_base_fee: u64) -> DependentTx<T> {
        let kink = self.ordering.priority_invariant_up_to_base_fee(&tx.transaction.transaction);
        if tx_base_fee == self.current_base_fee &&
            tx.transaction.max_fee_per_gas() >= self.current_base_fee as u128 &&
            let Some(cap_prio) = self.ordering.capped_priority(&tx.transaction.transaction)
        {
            if kink > 0 && kink >= self.current_base_fee {
                return DependentTx { tx, kink, is_capped: false }
            }
            tx.priority = cap_prio;
            return DependentTx { tx, kink, is_capped: true }
        }
        let eff_kink = if tx_base_fee == self.current_base_fee &&
            tx.transaction.max_fee_per_gas() >= self.current_base_fee as u128
        {
            kink
        } else {
            0
        };
        DependentTx { tx, kink: eff_kink, is_capped: false }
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
        BestTransactions::new(
            self.dependents.clone(),
            self.current_base_fee,
            self.non_local_independent.rev_cursor(self.current_base_fee),
            self.local_independent.rev_cursor(self.current_base_fee),
            self.len(),
            self.new_transaction_notifier.subscribe(),
        )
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
        for (submission_id, tx) in (self.submission_id + 1..).zip(unlocked) {
            debug_assert!(!self.contains(tx.id()), "transaction already included");
            let priority = self.ordering.priority(&tx.transaction, base_fee);
            let transaction = PendingTransaction { submission_id, transaction: tx, priority };
            best.insert_unlocked(transaction);
        }

        BestTransactionsWithFees { best, base_fee, base_fee_per_blob_gas }
    }

    /// Returns an iterator over all transactions in the pool
    pub(crate) fn all(
        &self,
    ) -> impl ExactSizeIterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        let len = self.len();
        let iter = self
            .senders
            .values()
            .map(|entry| entry.independent.transaction.clone())
            .chain(self.dependents.values().map(|dep| dep.tx.transaction.clone()));
        ExactLenIter { iter, len }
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
        if self.pending_blobs.is_empty() {
            return Vec::new()
        }

        let mut priced_out_ids = Vec::new();
        for id in &self.pending_blobs {
            if let Some(tx) = self.get(id) &&
                tx.transaction.max_fee_per_blob_gas() < Some(blob_fee)
            {
                priced_out_ids.push(*id);
            }
        }
        if priced_out_ids.is_empty() {
            return Vec::new()
        }

        // Process lowest nonce per sender first so removing an earlier tx cascades to descendants.
        priced_out_ids.sort_unstable();
        let mut removed = Vec::new();
        for id in priced_out_ids {
            let Some((indep, is_capped)) =
                self.senders.get(&id.sender).map(|e| (e.independent.clone(), e.independent_capped))
            else {
                continue
            };
            if indep.transaction.nonce() == id.nonce {
                self.remove_independent_priority(&indep, is_capped);
                self.remove_sender_all(id.sender, &mut removed);
            } else if self.dependents.contains_key(&id) {
                let to_remove: Vec<TransactionId> = self
                    .dependents
                    .range(id..=TransactionId::new(id.sender, u64::MAX))
                    .map(|(k, _)| *k)
                    .collect();
                for rem_id in to_remove {
                    if let Some(tx) = self.remove_transaction(&rem_id) {
                        removed.push(tx);
                    }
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
        let mut removed = Vec::new();
        let mut removed_senders = Vec::new();
        let old_base_fee = self.current_base_fee;
        let max_seen_base_fee = self.max_seen_base_fee;
        let ordering = &self.ordering;
        let senders = &mut self.senders;

        for set in [&mut self.non_local_independent, &mut self.local_independent] {
            set.update_base_fee(
                old_base_fee,
                base_fee,
                max_seen_base_fee,
                ordering,
                &mut removed_senders,
                |sender, new_prio, is_capped| {
                    if let Some(entry) = senders.get_mut(&sender) {
                        if let Some(prio) = new_prio {
                            entry.independent.priority = prio;
                        }
                        entry.independent_capped = is_capped;
                    }
                },
            );
        }

        for sender in removed_senders {
            self.remove_sender_all(sender, &mut removed);
        }

        self.current_base_fee = base_fee;
        self.max_seen_base_fee = base_fee;
        if !self.dependents.is_empty() {
            self.update_dependents_base_fee(base_fee, &mut removed);
        }
        // Return demoted transactions in `TransactionId` order across local, non-local, and
        // dependent partitions so downstream parked-pool eviction tie-breaking matches `main`.
        if removed.len() > 1 {
            removed.sort_unstable_by_key(|tx| *tx.id());
        }
        removed
    }

    /// Removes a sender's independent transaction (already removed from its priority set) and all
    /// of its dependent transactions, appending all removed transactions to `removed`.
    fn remove_sender_all(
        &mut self,
        sender: SenderId,
        removed: &mut Vec<Arc<ValidPoolTransaction<T::Transaction>>>,
    ) {
        let Some(entry) = self.senders.remove(&sender) else { return };
        self.decrement_tracking(&entry.independent.transaction);
        removed.push(entry.independent.transaction);

        if let Some(highest) = entry.highest {
            self.remove_multi_highest(&highest, entry.highest_capped);
            let dep_ids: Vec<TransactionId> = self
                .dependents
                .range((sender.start_bound(), Included(TransactionId::new(sender, u64::MAX))))
                .map(|(id, _)| *id)
                .collect();
            for id in dep_ids {
                if let Some(dep) = self.dependents.remove(&id) {
                    self.decrement_tracking(&dep.tx.transaction);
                    removed.push(dep.tx.transaction);
                }
            }
        }
    }

    /// Updates `self.dependents` and `multi_tx_highest_*` for a new `base_fee`, pruning priced-out
    /// dependents and their higher-nonce siblings while touching only changed entries in two-regime
    /// mode.
    fn update_dependents_base_fee(
        &mut self,
        base_fee: u64,
        removed: &mut Vec<Arc<ValidPoolTransaction<T::Transaction>>>,
    ) {
        if self.ordering.capped_base_fee_cutoff(base_fee).is_some() {
            // Two-regime fast path: read-only scan skips all unchanged uncapped and already-capped
            // dependents without path-copying `imbl::OrdMap`.
            let mut to_remove: Vec<TransactionId> = Vec::new();
            let mut to_flip: Vec<(TransactionId, bool)> = Vec::new();
            let mut skip_sender: Option<SenderId> = None;

            for (&id, dep) in &self.dependents {
                if skip_sender == Some(id.sender) {
                    to_remove.push(id);
                    continue
                }
                if dep.tx.transaction.max_fee_per_gas() < base_fee as u128 {
                    skip_sender = Some(id.sender);
                    to_remove.push(id);
                } else if !dep.is_capped && (dep.kink == 0 || dep.kink < base_fee) {
                    to_flip.push((id, true));
                } else if dep.is_capped && dep.kink > 0 && dep.kink >= base_fee {
                    to_flip.push((id, false));
                }
            }

            // Remove priced-out dependents in reverse order so each sender's highest is updated
            // cleanly when its tail is pruned.
            let mut affected_senders: Vec<SenderId> = Vec::new();
            for id in to_remove {
                if let Some(dep) = self.dependents.remove(&id) {
                    self.decrement_tracking(&dep.tx.transaction);
                    removed.push(dep.tx.transaction);
                    if affected_senders.last() != Some(&id.sender) {
                        affected_senders.push(id.sender);
                    }
                }
            }

            // Reconcile regime and priority only for the small set of kink-crossing dependents.
            for (id, _) in to_flip {
                if let Some(mut dep) = self.dependents.get(&id).cloned() {
                    let real_kink = if dep.kink == 0 {
                        self.ordering
                            .priority_invariant_up_to_base_fee(&dep.tx.transaction.transaction)
                    } else {
                        dep.kink
                    };
                    let now_capped = real_kink == 0 || real_kink < base_fee;
                    if now_capped &&
                        let Some(cap_prio) =
                            self.ordering.capped_priority(&dep.tx.transaction.transaction)
                    {
                        dep.kink = real_kink;
                        dep.is_capped = true;
                        dep.tx.priority = cap_prio;
                    } else {
                        dep.kink = if now_capped { 0 } else { real_kink };
                        dep.is_capped = false;
                        dep.tx.priority =
                            self.ordering.priority(&dep.tx.transaction.transaction, base_fee);
                    }
                    let is_highest = self
                        .senders
                        .get(&id.sender)
                        .and_then(|e| e.highest.as_ref())
                        .is_some_and(|h| h.transaction.nonce() == id.nonce);
                    self.dependents.insert(id, dep);
                    if is_highest {
                        affected_senders.push(id.sender);
                    }
                }
            }

            if !affected_senders.is_empty() {
                affected_senders.sort_unstable();
                affected_senders.dedup();
                for sender in affected_senders {
                    let new_high = self
                        .dependents
                        .range((
                            sender.start_bound(),
                            Included(TransactionId::new(sender, u64::MAX)),
                        ))
                        .next_back()
                        .map(|(_, dep)| dep.effective_tx(base_fee));
                    self.sync_sender_highest(sender, new_high, base_fee);
                }
            }
            return
        }

        // Custom-ordering fallback: recompute priorities for all dependents.
        let old_dependents = std::mem::take(&mut self.dependents);
        let mut iter = old_dependents.into_iter().peekable();
        let mut current_sender: Option<SenderId> = None;
        let mut kept_highest: Option<PendingTransaction<T>> = None;

        while let Some((id, mut dep)) = iter.next() {
            if current_sender != Some(id.sender) {
                if let Some(prev_sender) = current_sender {
                    self.sync_sender_highest(prev_sender, kept_highest.take(), base_fee);
                }
                current_sender = Some(id.sender);
            }

            if dep.tx.transaction.max_fee_per_gas() < base_fee as u128 {
                self.decrement_tracking(&dep.tx.transaction);
                removed.push(dep.tx.transaction);
                while let Some((next_id, _)) = iter.peek() {
                    if next_id.sender != id.sender {
                        break
                    }
                    let (_, next_dep) = iter.next().expect("peeked");
                    self.decrement_tracking(&next_dep.tx.transaction);
                    removed.push(next_dep.tx.transaction);
                }
            } else {
                dep.tx.priority = self.ordering.priority(&dep.tx.transaction.transaction, base_fee);
                dep.is_capped = false;
                kept_highest = Some(dep.tx.clone());
                self.dependents.insert(id, dep);
            }
        }

        if let Some(prev_sender) = current_sender {
            self.sync_sender_highest(prev_sender, kept_highest.take(), base_fee);
        }
    }

    /// Synchronizes `sender.highest` and `multi_tx_highest_*` after pruning/updating dependents.
    fn sync_sender_highest(
        &mut self,
        sender: SenderId,
        new_highest: Option<PendingTransaction<T>>,
        base_fee: u64,
    ) {
        let Some(entry) = self.senders.get_mut(&sender) else { return };
        let old_was_capped = entry.highest_capped;
        let old_highest = std::mem::replace(&mut entry.highest, new_highest.clone());
        if let Some(old) = old_highest {
            self.remove_multi_highest(&old, old_was_capped);
        }
        let new_capped = new_highest.is_some_and(|new| self.insert_multi_highest(new, base_fee));
        if let Some(entry) = self.senders.get_mut(&sender) {
            entry.highest_capped = new_capped;
        }
    }

    #[inline]
    fn decrement_tracking(&mut self, tx: &ValidPoolTransaction<T::Transaction>) {
        self.size_of -= tx.size();
        if tx.is_eip4844() {
            self.pending_blobs.remove(tx.id());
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

        // keep track of size and blob count
        self.size_of += tx.size();
        if tx.is_eip4844() {
            self.pending_blobs.insert(*tx.id());
        }
        if self.senders.is_empty() {
            self.current_base_fee = base_fee;
            self.max_seen_base_fee = base_fee;
        } else {
            self.max_seen_base_fee = self.max_seen_base_fee.max(base_fee);
        }

        let tx_id = *tx.id();
        let submission_id = self.next_id();
        let priority = self.ordering.priority(&tx.transaction, base_fee);
        let tx = PendingTransaction { submission_id, transaction: tx, priority };

        // send the new transaction to any existing pendingpool static file iterators
        if self.new_transaction_notifier.receiver_count() > 0 {
            let _ = self.new_transaction_notifier.send(tx.clone());
        }

        match self.senders.entry(tx_id.sender) {
            Entry::Vacant(entry) => {
                let is_capped = if tx.is_local(&self.local_transactions_config) {
                    self.local_independent.insert(
                        tx.clone(),
                        &self.ordering,
                        base_fee,
                        self.current_base_fee,
                    )
                } else {
                    self.non_local_independent.insert(
                        tx.clone(),
                        &self.ordering,
                        base_fee,
                        self.current_base_fee,
                    )
                };
                entry.insert(SenderPending {
                    independent: tx,
                    highest: None,
                    independent_capped: is_capped,
                    highest_capped: false,
                });
            }
            Entry::Occupied(mut entry) => {
                let sender_entry = entry.get_mut();
                if tx_id.nonce < sender_entry.independent.transaction.nonce() {
                    let old_was_capped = sender_entry.independent_capped;
                    let mut old_indep =
                        std::mem::replace(&mut sender_entry.independent, tx.clone());
                    if old_was_capped {
                        old_indep.priority = self
                            .ordering
                            .priority(&old_indep.transaction.transaction, self.current_base_fee);
                    }
                    let old_id = *old_indep.transaction.id();
                    let new_highest = sender_entry.highest.is_none();
                    if new_highest {
                        sender_entry.highest = Some(old_indep.clone());
                    }
                    self.remove_independent_priority(&old_indep, old_was_capped);
                    let is_capped = self.insert_independent_priority(tx, base_fee);
                    if let Some(entry) = self.senders.get_mut(&tx_id.sender) {
                        entry.independent_capped = is_capped;
                    }
                    let dep_old = if old_was_capped {
                        self.make_dependent(old_indep.clone(), self.current_base_fee)
                    } else {
                        // Preserve `old_indep`'s stored priority without reclassifying against a
                        // potentially stale `current_base_fee` after a base-fee decrease.
                        DependentTx { tx: old_indep.clone(), kink: 0, is_capped: false }
                    };
                    if new_highest {
                        let hc = dep_old.is_capped;
                        self.insert_multi_highest_classified(
                            dep_old.tx.clone(),
                            dep_old.kink,
                            dep_old.is_capped,
                        );
                        if let Some(entry) = self.senders.get_mut(&tx_id.sender) {
                            entry.highest_capped = hc;
                        }
                    }
                    self.dependents.insert(old_id, dep_old);
                } else {
                    let old_highest_capped = sender_entry.highest_capped;
                    let prev_highest = match &sender_entry.highest {
                        Some(h) if h.transaction.nonce() < tx_id.nonce => {
                            sender_entry.highest.replace(tx.clone())
                        }
                        None => {
                            sender_entry.highest = Some(tx.clone());
                            None
                        }
                        Some(_) => None,
                    };
                    let replaced_highest = sender_entry
                        .highest
                        .as_ref()
                        .is_some_and(|h| h.transaction.nonce() == tx_id.nonce);
                    let dep_tx = self.make_dependent(tx.clone(), base_fee);
                    if let Some(prev) = prev_highest {
                        self.remove_multi_highest(&prev, old_highest_capped);
                    }
                    if replaced_highest {
                        let hc = self.insert_multi_highest(tx, base_fee);
                        if let Some(entry) = self.senders.get_mut(&tx_id.sender) {
                            entry.highest_capped = hc;
                        }
                    }
                    self.dependents.insert(tx_id, dep_tx);
                }
            }
        }
    }

    /// Removes the transaction from the pool.
    ///
    /// Note: If the sender has a transaction with a higher nonce, the lowest of them advances to
    /// the best queue.
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        match self.senders.entry(id.sender) {
            Entry::Vacant(_) => None,
            Entry::Occupied(mut entry) => {
                if entry.get().highest.is_none() {
                    if entry.get().independent.transaction.nonce() != id.nonce {
                        return None
                    }
                    let removed_entry = entry.remove();
                    let removed = removed_entry.independent;
                    self.remove_independent_priority(&removed, removed_entry.independent_capped);
                    self.decrement_tracking(&removed.transaction);
                    return Some(removed.transaction)
                }

                if entry.get().independent.transaction.nonce() == id.nonce {
                    let next_id = self
                        .dependents
                        .range((Excluded(*id), Included(TransactionId::new(id.sender, u64::MAX))))
                        .next()
                        .map(|(k, _)| *k);
                    let next_dep = next_id.and_then(|k| self.dependents.remove(&k));

                    if let Some(next_dep) = next_dep {
                        let next_eff = next_dep.effective_tx(self.current_base_fee);
                        let sender_entry = entry.get_mut();
                        let old_was_capped = sender_entry.independent_capped;
                        let old_highest_capped = sender_entry.highest_capped;
                        let removed =
                            std::mem::replace(&mut sender_entry.independent, next_eff.clone());
                        sender_entry.independent_capped = next_dep.is_capped;
                        let old_highest =
                            if sender_entry.highest.as_ref().is_some_and(|h| {
                                h.transaction.nonce() == next_eff.transaction.nonce()
                            }) {
                                sender_entry.highest_capped = false;
                                sender_entry.highest.take()
                            } else {
                                None
                            };
                        self.remove_independent_priority(&removed, old_was_capped);
                        self.insert_independent_classified(
                            next_dep.tx,
                            next_dep.kink,
                            next_dep.is_capped,
                        );
                        if let Some(old_highest) = old_highest {
                            self.remove_multi_highest(&old_highest, old_highest_capped);
                        }
                        self.decrement_tracking(&removed.transaction);
                        return Some(removed.transaction)
                    }

                    let removed_entry = entry.remove();
                    let removed = removed_entry.independent;
                    self.remove_independent_priority(&removed, removed_entry.independent_capped);
                    self.decrement_tracking(&removed.transaction);
                    return Some(removed.transaction)
                }

                let removed = self.dependents.remove(id)?;
                let mut old_highest_to_remove = None;
                let mut new_highest_to_insert = None;
                {
                    let sender_entry = entry.get_mut();
                    if sender_entry
                        .highest
                        .as_ref()
                        .is_some_and(|h| h.transaction.nonce() == id.nonce)
                    {
                        let old_hc = sender_entry.highest_capped;
                        sender_entry.highest_capped = false;
                        old_highest_to_remove = sender_entry.highest.take().map(|h| (h, old_hc));
                        if let Some((_, new_dep)) = self
                            .dependents
                            .range((
                                id.sender.start_bound(),
                                Included(TransactionId::new(id.sender, u64::MAX)),
                            ))
                            .next_back()
                        {
                            let new_high = new_dep.effective_tx(self.current_base_fee);
                            sender_entry.highest = Some(new_high);
                            sender_entry.highest_capped = new_dep.is_capped;
                            new_highest_to_insert =
                                Some((new_dep.tx.clone(), new_dep.kink, new_dep.is_capped));
                        }
                    }
                }
                if let Some((old_high, old_hc)) = old_highest_to_remove {
                    self.remove_multi_highest(&old_high, old_hc);
                }
                if let Some((new_tx, new_kink, new_capped)) = new_highest_to_insert {
                    self.insert_multi_highest_classified(new_tx, new_kink, new_capped);
                }
                self.decrement_tracking(&removed.tx.transaction);
                Some(removed.tx.transaction)
            }
        }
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

            // Collect the worst highest-nonce transactions in a single merged pass without
            // building a separate eviction tree.
            let current_len = original_length - total_removed;
            let current_size = original_size - total_size;
            let excess_txs = current_len.saturating_sub(limit.max_txs);
            let avg_tx_size = (current_size / current_len.max(1)).max(1);
            let excess_size_txs = current_size.saturating_sub(limit.max_size).div_ceil(avg_tx_size);
            let removal_candidates = excess_txs.max(excess_size_txs).max(1);

            self.non_local_independent.prepare_for_eviction();
            self.multi_tx_highest_non_local.prepare_for_eviction();
            if remove_locals {
                self.local_independent.prepare_for_eviction();
                self.multi_tx_highest_local.prepare_for_eviction();
            }

            let mut worst_transactions = self.worst_highest_nonces(remove_locals).peekable();
            if worst_transactions.peek().is_none() {
                return
            }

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
    pub(crate) const fn clear_highest_nonces_by_priority(&self) {}

    /// Returns an iterator over all senders' highest-nonce transactions ordered worst to best.
    fn worst_highest_nonces(&self, include_locals: bool) -> WorstHighestNoncesIter<'_, T> {
        let single_only = self.dependents.is_empty();
        WorstHighestNoncesIter {
            senders: if single_only { None } else { Some(&self.senders) },
            non_local_indep: self.non_local_independent.iter(self.current_base_fee).peekable(),
            multi_non_local: self.multi_tx_highest_non_local.iter(self.current_base_fee).peekable(),
            local_indep: include_locals
                .then(|| self.local_independent.iter(self.current_base_fee).peekable()),
            multi_local: include_locals
                .then(|| self.multi_tx_highest_local.iter(self.current_base_fee).peekable()),
        }
    }

    /// Returns all independent transactions keyed by sender (test helper).
    #[cfg(test)]
    pub(crate) fn independent(&self) -> FxHashMap<SenderId, PendingTransaction<T>> {
        self.senders.iter().map(|(&sender, entry)| (sender, entry.independent.clone())).collect()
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
        self.senders.len() + self.dependents.len()
    }

    /// Subscribes to new transactions
    pub fn new_transaction_receiver(&self) -> broadcast::Receiver<PendingTransaction<T>> {
        self.new_transaction_notifier.subscribe()
    }

    /// Whether the pool is empty
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.senders.is_empty()
    }

    /// Returns `true` if the transaction with the given id is already included in this pool.
    pub(crate) fn contains(&self, id: &TransactionId) -> bool {
        if let Some(entry) = self.senders.get(&id.sender) {
            if entry.independent.transaction.nonce() == id.nonce {
                return true
            }
            if entry.highest.is_some() {
                return self.dependents.contains_key(id)
            }
        }
        false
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
        let (indep, has_deps) = match self.senders.get(&sender) {
            Some(entry) => (Some(entry.independent.transaction.id()), entry.highest.is_some()),
            None => (None, false),
        };
        let deps = has_deps.then(|| {
            self.dependents
                .range((sender.start_bound(), Included(TransactionId::new(sender, u64::MAX))))
                .map(|(tx_id, _)| tx_id)
        });
        indep.into_iter().chain(deps.into_iter().flatten())
    }

    /// Returns an iterator over all transactions for the given sender.
    pub(crate) fn txs_by_sender(
        &self,
        sender: SenderId,
    ) -> impl Iterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        let (indep, has_deps) = match self.senders.get(&sender) {
            Some(entry) => (Some(entry.independent.transaction.clone()), entry.highest.is_some()),
            None => (None, false),
        };
        let deps = has_deps.then(|| {
            self.dependents
                .range((sender.start_bound(), Included(TransactionId::new(sender, u64::MAX))))
                .map(|(_, dep)| dep.tx.transaction.clone())
        });
        indep.into_iter().chain(deps.into_iter().flatten())
    }

    /// Retrieves a transaction with the given ID from the pool, if it exists.
    pub(crate) fn get(&self, id: &TransactionId) -> Option<&PendingTransaction<T>> {
        let entry = self.senders.get(&id.sender)?;
        if entry.independent.transaction.nonce() == id.nonce {
            return Some(&entry.independent)
        }
        entry.highest.as_ref()?;
        self.dependents.get(id).map(|dep| &dep.tx)
    }

    /// Asserts that all internal indices are consistent.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        self.non_local_independent.assert_invariants();
        self.local_independent.assert_invariants();

        assert_eq!(
            self.non_local_independent.len() + self.local_independent.len(),
            self.senders.len(),
            "independent priority sets len != senders.len()"
        );

        let mut expected_size = 0usize;
        let mut expected_blobs = 0usize;
        let mut multi_senders = 0usize;

        for (&sender, entry) in &self.senders {
            expected_size += entry.independent.transaction.size();
            if entry.independent.transaction.is_eip4844() {
                expected_blobs += 1;
            }

            let indep_set = if entry.independent.is_local(&self.local_transactions_config) {
                &self.local_independent
            } else {
                &self.non_local_independent
            };
            assert!(
                indep_set.contains(&entry.independent, entry.independent_capped),
                "independent tx of {sender:?} missing from priority set"
            );

            let mut deps = self
                .dependents
                .range((sender.start_bound(), Included(TransactionId::new(sender, u64::MAX))));
            let mut last_dep: Option<&DependentTx<T>> = None;
            for (dep_id, dep) in &mut deps {
                assert!(
                    dep_id.nonce > entry.independent.transaction.nonce(),
                    "dependent nonce must be > independent nonce for {sender:?}"
                );
                expected_size += dep.tx.transaction.size();
                if dep.tx.transaction.is_eip4844() {
                    expected_blobs += 1;
                }
                last_dep = Some(dep);
            }

            match (&entry.highest, last_dep) {
                (Some(tracked), Some(actual)) => {
                    multi_senders += 1;
                    assert_eq!(
                        tracked.submission_id, actual.tx.submission_id,
                        "highest nonce mismatch for {sender:?}"
                    );
                    let high_set = if tracked.is_local(&self.local_transactions_config) {
                        &self.multi_tx_highest_local
                    } else {
                        &self.multi_tx_highest_non_local
                    };
                    assert!(
                        high_set.contains(tracked, entry.highest_capped),
                        "highest nonce of {sender:?} missing from multi_tx_highest"
                    );
                }
                (None, None) => {}
                (tracked, actual) => {
                    panic!(
                        "highest/dependents mismatch for {sender:?}: tracked={tracked:?}, actual={actual:?}"
                    );
                }
            }
        }

        assert_eq!(
            self.multi_tx_highest_non_local.len() + self.multi_tx_highest_local.len(),
            multi_senders,
            "multi_tx_highest tracks stale senders"
        );
        assert_eq!(self.size(), expected_size, "size_of does not match sum of tx sizes");
        assert_eq!(self.pending_blobs.len(), expected_blobs, "pending_blobs mismatch");
    }
}

/// Dependent transaction entry stored in [`PendingPool::dependents`] with two-regime metadata so
/// `update_base_fee` skips unchanged uncapped and already-capped dependents without path-copying.
#[derive(Debug)]
pub(crate) struct DependentTx<T: TransactionOrdering> {
    pub(crate) tx: PendingTransaction<T>,
    kink: u64,
    is_capped: bool,
}

impl<T: TransactionOrdering> Clone for DependentTx<T> {
    fn clone(&self) -> Self {
        Self { tx: self.tx.clone(), kink: self.kink, is_capped: self.is_capped }
    }
}

impl<T: TransactionOrdering> DependentTx<T> {
    #[inline]
    pub(crate) fn effective_tx(&self, base_fee: u64) -> PendingTransaction<T> {
        let mut tx = self.tx.clone();
        if self.is_capped &&
            let Some(shifted) = T::shift_capped_priority(&tx.priority, base_fee)
        {
            tx.priority = shifted;
        }
        tx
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

/// Merged worst-to-best iterator over every sender's highest-nonce pending transaction.
struct WorstHighestNoncesIter<'a, T: TransactionOrdering> {
    /// Present only when multi-tx senders exist, used to skip non-highest independent txs.
    senders: Option<&'a FxHashMap<SenderId, SenderPending<T>>>,
    non_local_indep: std::iter::Peekable<SegmentedIter<'a, T>>,
    multi_non_local: std::iter::Peekable<SegmentedIter<'a, T>>,
    local_indep: Option<std::iter::Peekable<SegmentedIter<'a, T>>>,
    multi_local: Option<std::iter::Peekable<SegmentedIter<'a, T>>>,
}

impl<'a, T: TransactionOrdering> WorstHighestNoncesIter<'a, T> {
    fn advance_single_only(
        iter: &mut std::iter::Peekable<SegmentedIter<'a, T>>,
        senders: Option<&'a FxHashMap<SenderId, SenderPending<T>>>,
    ) {
        let Some(senders) = senders else { return };
        while let Some((tx, _)) = iter.peek() {
            if senders.get(&tx.transaction.sender_id()).is_some_and(|e| e.highest.is_none()) {
                break
            }
            iter.next();
        }
    }
}

impl<'a, T: TransactionOrdering> Iterator for WorstHighestNoncesIter<'a, T> {
    type Item = &'a PendingTransaction<T>;

    fn next(&mut self) -> Option<Self::Item> {
        Self::advance_single_only(&mut self.non_local_indep, self.senders);
        if let Some(local) = &mut self.local_indep {
            Self::advance_single_only(local, self.senders);
        }

        let (mut best_src, mut best_tx) = match self.non_local_indep.peek() {
            Some(&item) => (Some(0u8), Some(item)),
            None => (None, None),
        };
        if let Some(&item) = self.multi_non_local.peek() &&
            best_tx
                .is_none_or(|(b, bs)| cmp_effective_asc(item.0, item.1, b, bs) == Ordering::Less)
        {
            best_src = Some(1);
            best_tx = Some(item);
        }
        if let Some(local) = &mut self.local_indep &&
            let Some(&item) = local.peek() &&
            best_tx
                .is_none_or(|(b, bs)| cmp_effective_asc(item.0, item.1, b, bs) == Ordering::Less)
        {
            best_src = Some(2);
            best_tx = Some(item);
        }
        if let Some(multi_local) = &mut self.multi_local &&
            let Some(&item) = multi_local.peek() &&
            best_tx
                .is_none_or(|(b, bs)| cmp_effective_asc(item.0, item.1, b, bs) == Ordering::Less)
        {
            best_src = Some(3);
        }

        match best_src? {
            0 => self.non_local_indep.next().map(|(tx, _)| tx),
            1 => self.multi_non_local.next().map(|(tx, _)| tx),
            2 => self.local_indep.as_mut().expect("selected").next().map(|(tx, _)| tx),
            3 => self.multi_local.as_mut().expect("selected").next().map(|(tx, _)| tx),
            _ => unreachable!(),
        }
    }
}

/// Wrapper providing [`ExactSizeIterator`] when the exact total length is known up front.
struct ExactLenIter<I> {
    iter: I,
    len: usize,
}

impl<I: Iterator> Iterator for ExactLenIter<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.iter.next()?;
        self.len -= 1;
        Some(item)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.len, Some(self.len))
    }
}

impl<I: Iterator> ExactSizeIterator for ExactLenIter<I> {}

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

        assert_eq!(pool.senders.len(), 1);
        assert_eq!(pool.non_local_independent.len() + pool.local_independent.len(), 1);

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
        assert_eq!(pool.senders[&a0.sender_id()].highest().transaction.nonce(), a0.nonce());
        assert_eq!(pool.senders[&a0.sender_id()].independent.transaction.nonce(), a0.nonce());
        assert_eq!(pool.senders[&b1.sender_id()].highest().transaction.nonce(), b1.nonce());
        assert_eq!(pool.senders[&b0.sender_id()].independent.transaction.nonce(), b0.nonce());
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
            pool.senders.values().map(|e| e.highest()).min().map(|tx| *tx.transaction.hash()),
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
            .senders
            .values()
            .map(|e| {
                let tx = e.highest();
                (tx.transaction.sender(), tx.transaction.nonce())
            })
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
        let highest = pool.senders.get(&sender_id).unwrap().highest();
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
        let highest = pool.senders.get(&sender_id).unwrap().highest();
        assert_eq!(highest.transaction.nonce(), 2);
        let id2 = TransactionId::new(sender_id, 2);
        let _ = pool.remove_transaction(&id2);
        let highest = pool.senders.get(&sender_id).unwrap().highest();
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
        assert!(!pool.senders.contains_key(&sender_id));
        pool.assert_invariants();
    }
}
