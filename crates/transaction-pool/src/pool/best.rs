use crate::{
    error::{Eip4844PoolTransactionError, InvalidPoolTransactionError},
    identifier::{SenderId, TransactionId},
    pool::{
        pending::{DependentTx, PendingTransaction},
        priority_index::ChunkedRevCursor,
    },
    PoolTransaction, Priority, TransactionOrdering, ValidPoolTransaction,
};
use alloy_consensus::Transaction;
use alloy_primitives::map::AddressSet;
use core::fmt;
use imbl::OrdMap;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::Arc,
};
use tokio::sync::broadcast::{error::TryRecvError, Receiver};
use tracing::debug;

const MAX_NEW_TRANSACTIONS_PER_BATCH: usize = 16;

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

/// An iterator that returns transactions that can be executed on the current state (*best*
/// transactions).
///
/// The [`PendingPool`](crate::pool::pending::PendingPool) contains transactions that *could* all
/// be executed on the current state, but only yields transactions that are ready to be executed
/// now. While it contains all gapless transactions of a sender, it _always_ only returns the
/// transaction with the current on chain nonce.
#[derive(Debug)]
pub struct BestTransactions<T: TransactionOrdering> {
    /// Snapshot of all dependent transactions (`nonce > sender.independent.nonce`).
    ///
    /// Empty for single-tx-per-sender pools and read-only during iteration (no path-copying on
    /// pop).
    pub(crate) dependents: OrdMap<TransactionId, DependentTx<T>>,
    /// Base fee at snapshot creation, used to shift capped dependent priorities on unlock.
    snapshot_base_fee: u64,
    /// Transactions added after snapshot creation (live broadcast arrivals or unlocked
    /// transactions), keyed by [`TransactionId`].
    pub(crate) overlay_by_id: FxHashMap<TransactionId, PendingTransaction<T>>,
    /// Descending cursor over snapshot non-local independent transactions.
    pub(crate) non_local_cursor: ChunkedRevCursor<T>,
    /// Descending cursor over snapshot local independent transactions.
    pub(crate) local_cursor: ChunkedRevCursor<T>,
    /// Unlocked descendants and live-arrived independent transactions ready to yield.
    pub(crate) live_independent: BTreeSet<PendingTransaction<T>>,
    /// Lazily populated map of still-unyielded snapshot independent transactions `(sender ->
    /// nonce)`, built only if a live arrival or unlocked transaction needs an ancestor check.
    remaining_snapshot_indep: Option<FxHashMap<SenderId, u64>>,
    /// Dependent transaction IDs already popped from `dependents`, tracked only when live updates
    /// or overlay transactions may query `has_unyielded_ancestor`.
    yielded_dependents: FxHashSet<TransactionId>,
    /// Snapshot head transaction IDs superseded by a live replacement before their cursor entry
    /// was popped.
    superseded_snapshot: FxHashSet<TransactionId>,
    /// Remaining unyielded transaction count for `size_hint`.
    remaining: usize,
    /// There might be the case where a yielded transactions is invalid, this will track it.
    pub(crate) invalid: FxHashSet<SenderId>,
    /// Used to receive any new pending transactions that have been added to the pool after this
    /// iterator was static filtered
    ///
    /// These new pending transactions are inserted into this iterator's pool before yielding the
    /// next value
    pub(crate) new_transaction_receiver: Option<Receiver<PendingTransaction<T>>>,
    /// The priority value of most recently yielded transaction.
    ///
    /// This is required if new pending transactions are fed in while it yields new values.
    pub(crate) last_priority: Option<Priority<T::PriorityValue>>,
    /// Flag to control whether to skip blob transactions (EIP4844).
    pub(crate) skip_blobs: bool,
    /// Whether live updates can be yielded after a lower-priority transaction.
    pub(crate) allow_updates_out_of_order: bool,
    /// Whether any live transaction has been received via `new_transaction_receiver`.
    had_live_updates: bool,
}

impl<T: TransactionOrdering> BestTransactions<T> {
    /// Creates a new [`BestTransactions`] snapshot iterator.
    pub(crate) fn new(
        dependents: OrdMap<TransactionId, DependentTx<T>>,
        snapshot_base_fee: u64,
        non_local_cursor: ChunkedRevCursor<T>,
        local_cursor: ChunkedRevCursor<T>,
        remaining: usize,
        new_transaction_receiver: Receiver<PendingTransaction<T>>,
    ) -> Self {
        Self {
            dependents,
            snapshot_base_fee,
            overlay_by_id: Default::default(),
            non_local_cursor,
            local_cursor,
            live_independent: Default::default(),
            remaining_snapshot_indep: None,
            yielded_dependents: Default::default(),
            superseded_snapshot: Default::default(),
            remaining,
            invalid: Default::default(),
            new_transaction_receiver: Some(new_transaction_receiver),
            last_priority: None,
            skip_blobs: false,
            allow_updates_out_of_order: false,
            had_live_updates: false,
        }
    }

    /// Inserts an unlocked transaction into this iterator (used by
    /// `PendingPool::best_with_unlocked_and_attributes`).
    pub(crate) fn insert_unlocked(&mut self, tx: PendingTransaction<T>) {
        let tx_id = *tx.transaction.id();
        let existed = self.evict_existing(&tx_id, tx.clone());
        if !existed {
            self.remaining += 1;
        }
        if !self.has_unyielded_ancestor(&tx_id) {
            self.live_independent.insert(tx);
        }
    }

    /// Inserts `tx` into `overlay_by_id` and evicts any prior unyielded entry for `tx_id` from
    /// `live_independent` or the snapshot cursors/dependents. Returns whether `tx_id` was already
    /// unyielded in this iterator.
    fn evict_existing(&mut self, tx_id: &TransactionId, tx: PendingTransaction<T>) -> bool {
        if let Some(prev) = self.overlay_by_id.insert(*tx_id, tx) {
            self.live_independent.remove(&prev);
            return true
        }
        if self.evict_snapshot_head(tx_id) {
            return true
        }
        if !self.yielded_dependents.contains(tx_id) &&
            let Some(dep) = self.dependents.get(tx_id)
        {
            self.live_independent.remove(&dep.effective_tx(self.snapshot_base_fee));
            self.yielded_dependents.insert(*tx_id);
            return true
        }
        false
    }

    /// Marks an unpopped snapshot head for `tx_id` as superseded so `pop_best` skips it.
    fn evict_snapshot_head(&mut self, tx_id: &TransactionId) -> bool {
        if self.non_local_cursor.is_empty() && self.local_cursor.is_empty() {
            return false
        }
        let map = self.remaining_snapshot_indep();
        if map.get(&tx_id.sender) == Some(&tx_id.nonce) {
            map.remove(&tx_id.sender);
            self.superseded_snapshot.insert(*tx_id);
            return true
        }
        false
    }

    /// Lazily populates and returns the map of unpopped, non-superseded snapshot heads.
    fn remaining_snapshot_indep(&mut self) -> &mut FxHashMap<SenderId, u64> {
        self.remaining_snapshot_indep.get_or_insert_with(|| {
            let mut map = FxHashMap::default();
            self.non_local_cursor.for_each_remaining(|tx| {
                map.insert(tx.transaction.sender_id(), tx.transaction.nonce());
            });
            self.local_cursor.for_each_remaining(|tx| {
                map.insert(tx.transaction.sender_id(), tx.transaction.nonce());
            });
            map
        })
    }

    /// Mark the transaction and its descendants as invalid.
    pub(crate) fn mark_invalid(
        &mut self,
        tx: &Arc<ValidPoolTransaction<T::Transaction>>,
        _kind: InvalidPoolTransactionError,
    ) {
        self.invalid.insert(tx.sender_id());
    }

    /// Returns whether the immediate ancestor (`nonce - 1`) of `id` is still unyielded in this
    /// iterator.
    fn has_unyielded_ancestor(&mut self, id: &TransactionId) -> bool {
        let Some(anc) = id.unchecked_ancestor() else { return false };

        if !self.overlay_by_id.is_empty() && self.overlay_by_id.contains_key(&anc) {
            return true
        }
        if !self.yielded_dependents.is_empty() && self.yielded_dependents.contains(&anc) {
            return false
        }
        if !self.dependents.is_empty() && self.dependents.contains_key(&anc) {
            return true
        }
        (!self.non_local_cursor.is_empty() || !self.local_cursor.is_empty()) &&
            self.remaining_snapshot_indep().get(&anc.sender) == Some(&anc.nonce)
    }

    #[cfg(test)]
    fn independent_len(&self) -> usize {
        self.non_local_cursor.remaining_len() +
            self.local_cursor.remaining_len() +
            self.live_independent.len() -
            self.superseded_snapshot.len()
    }

    #[cfg(test)]
    fn contains_id(&self, id: &TransactionId) -> bool {
        self.overlay_by_id.contains_key(id) ||
            (self.dependents.contains_key(id) && !self.yielded_dependents.contains(id)) ||
            ((self.non_local_cursor.contains_id(id) || self.local_cursor.contains_id(id)) &&
                !self.superseded_snapshot.contains(id))
    }

    #[cfg(test)]
    fn contains_independent(&self, tx: &PendingTransaction<T>) -> bool {
        self.live_independent.contains(tx) ||
            ((self.non_local_cursor.contains_tx(tx) || self.local_cursor.contains_tx(tx)) &&
                !self.superseded_snapshot.contains(tx.transaction.id()))
    }

    /// Non-blocking read on the new pending transactions subscription channel
    fn try_recv(&mut self) -> Option<IncomingTransaction<T>> {
        loop {
            match self.new_transaction_receiver.as_mut()?.try_recv() {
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
                Err(_) => return None,
            }
        }
    }

    /// Removes the currently best independent transaction from the iterator.
    fn pop_best(&mut self) -> Option<PendingTransaction<T>> {
        // Fast path: only non-local snapshot transactions remain.
        if self.local_cursor.is_empty() &&
            self.live_independent.is_empty() &&
            self.superseded_snapshot.is_empty()
        {
            let best = self.non_local_cursor.pop()?;
            if let Some(map) = &mut self.remaining_snapshot_indep {
                map.remove(&best.transaction.sender_id());
            }
            self.remaining = self.remaining.saturating_sub(1);
            return Some(best)
        }

        let is_better = |cand: (&Priority<T::PriorityValue>, u64),
                         cur: (&Priority<T::PriorityValue>, u64)| {
            cand.0.cmp(cur.0).then_with(|| cur.1.cmp(&cand.1)) == std::cmp::Ordering::Greater
        };

        loop {
            let (mut best_src, mut best_key) =
                self.non_local_cursor.peek_key().map_or((None, None), |key| (Some(0u8), Some(key)));
            if let Some(key) = self.local_cursor.peek_key() &&
                best_key.is_none_or(|b| is_better(key, b))
            {
                best_src = Some(1);
                best_key = Some(key);
            }
            if let Some(tx) = self.live_independent.last() &&
                best_key.is_none_or(|b| is_better((&tx.priority, tx.submission_id), b))
            {
                best_src = Some(2);
            }

            let best = match best_src? {
                0 => {
                    let tx = self.non_local_cursor.pop().expect("peeked");
                    if !self.superseded_snapshot.is_empty() &&
                        self.superseded_snapshot.remove(tx.transaction.id())
                    {
                        continue
                    }
                    if let Some(map) = &mut self.remaining_snapshot_indep {
                        map.remove(&tx.transaction.sender_id());
                    }
                    tx
                }
                1 => {
                    let tx = self.local_cursor.pop().expect("peeked");
                    if !self.superseded_snapshot.is_empty() &&
                        self.superseded_snapshot.remove(tx.transaction.id())
                    {
                        continue
                    }
                    if let Some(map) = &mut self.remaining_snapshot_indep {
                        map.remove(&tx.transaction.sender_id());
                    }
                    tx
                }
                2 => {
                    let tx = self.live_independent.pop_last().expect("peeked");
                    let tx_id = *tx.transaction.id();
                    if !self.overlay_by_id.is_empty() {
                        self.overlay_by_id.remove(&tx_id);
                    }
                    if self.new_transaction_receiver.is_some() || self.had_live_updates {
                        self.yielded_dependents.insert(tx_id);
                    }
                    tx
                }
                _ => unreachable!(),
            };

            self.remaining = self.remaining.saturating_sub(1);
            return Some(best)
        }
    }

    /// Checks for new transactions that have come into the `PendingPool` after this iterator was
    /// created and inserts them
    fn add_new_transactions(&mut self) {
        if self.new_transaction_receiver.is_none() {
            return
        }
        for _ in 0..MAX_NEW_TRANSACTIONS_PER_BATCH {
            if let Some(pending_tx) = self.try_recv() {
                // same logic as PendingPool::add_transaction/PendingPool::best_with_unlocked
                match pending_tx {
                    IncomingTransaction::Process(tx) => {
                        self.had_live_updates = true;
                        let tx_id = *tx.transaction.id();
                        let existed = self.evict_existing(&tx_id, tx.clone());
                        if !existed {
                            self.remaining += 1;
                        }
                        if !self.has_unyielded_ancestor(&tx_id) {
                            self.live_independent.insert(tx);
                        }
                    }
                    IncomingTransaction::Stash(tx) => {
                        self.had_live_updates = true;
                        let tx_id = *tx.transaction.id();
                        let existed = self.evict_existing(&tx_id, tx);
                        if !existed {
                            self.remaining += 1;
                        }
                    }
                }
            } else {
                break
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
            let best = self.pop_best()?;
            let sender_id = best.transaction.sender_id();

            // skip transactions for which sender was marked as invalid
            if self.invalid.contains(&sender_id) {
                debug!(
                    target: "txpool",
                    "[{:?}] skipping invalid transaction",
                    best.transaction.hash()
                );
                continue
            }

            // Insert transactions that just got unlocked.
            if !self.overlay_by_id.is_empty() || !self.dependents.is_empty() {
                let unlocks = best.unlocks();
                let unlocked = self.overlay_by_id.get(&unlocks).cloned().or_else(|| {
                    (!self.yielded_dependents.contains(&unlocks))
                        .then(|| {
                            self.dependents
                                .get(&unlocks)
                                .map(|dep| dep.effective_tx(self.snapshot_base_fee))
                        })
                        .flatten()
                });
                if let Some(unlocked) = unlocked {
                    self.live_independent.insert(unlocked);
                }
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
        self.next_tx_and_priority().map(|(tx, _)| tx)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, self.new_transaction_receiver.is_none().then_some(self.remaining))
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
    use alloy_primitives::Address;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    #[reth_concurrency::test]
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
        assert_eq!(best.remaining, num_tx as usize);
        assert_eq!(best.independent_len(), 1);

        // check tx are returned in order
        for nonce in 0..num_tx {
            assert_eq!(best.independent_len(), 1);
            let tx = best.next().unwrap();
            assert_eq!(tx.nonce(), nonce);
        }
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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
        let invalid = best.non_local_cursor.peek().unwrap().transaction.clone();
        best.mark_invalid(
            &invalid,
            InvalidPoolTransactionError::Consensus(InvalidTransactionError::TxTypeNotSupported),
        );

        // iterator is empty
        assert!(best.next().is_none());
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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
        best.new_transaction_receiver = Some(tx_receiver);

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

        // Verify that the new transaction has been added
        assert_eq!(best.remaining, 6);
        assert!(best.contains_id(valid_new_tx.id()));

        // Verify that the new transaction has been added to the independent set
        assert_eq!(best.independent_len(), 2);
        assert!(best.contains_independent(&pending_tx));
    }

    #[reth_concurrency::test]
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
        best.new_transaction_receiver = Some(tx_receiver);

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

        // Verify that the new transaction has been added
        assert_eq!(best.remaining, 6);
        assert!(best.contains_id(valid_new_tx1.id()));

        // Verify that the new transaction has been added to the independent set
        assert_eq!(best.independent_len(), 2);
        assert!(best.contains_independent(&pending_tx1));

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

        // Verify that the new transaction has been added
        assert_eq!(best.remaining, 7);
        assert!(best.contains_id(valid_new_tx2.id()));

        // Verify that the new transaction has not been added to the independent set
        assert_eq!(best.independent_len(), 2);
        assert!(!best.contains_independent(&pending_tx2));
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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
        best.new_transaction_receiver = Some(tx_receiver);

        // Ensure receiver is set
        assert!(best.new_transaction_receiver.is_some());

        // Call no_updates to clear the receiver
        best.no_updates();

        // Ensure receiver is cleared
        assert!(best.new_transaction_receiver.is_none());
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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
        best.new_transaction_receiver = Some(tx_receiver);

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
    #[reth_concurrency::test]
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

    #[test]
    fn test_live_replacement_does_not_double_yield_dependent() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();
        let sender = Address::with_last_byte(0x01);

        let a0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender)
                .set_nonce(0)
                .set_max_fee(100)
                .set_priority_fee(2)
                .clone(),
        );
        let a1 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender)
                .set_nonce(1)
                .set_max_fee(100)
                .set_priority_fee(5)
                .clone(),
        );
        pool.add_transaction(a0.clone(), 0);
        pool.add_transaction(a1.clone(), 0);

        let mut best = pool.best();
        assert_eq!(best.next().unwrap().hash(), a0.hash());
        assert_eq!(best.next().unwrap().hash(), a1.hash());

        // Replace `a0` in the pool with a fee-bumped tx whose tip (3) <= last yielded tip (5).
        pool.remove_transaction(a0.id());
        let a0_rep = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender)
                .set_nonce(0)
                .set_max_fee(100)
                .set_priority_fee(3)
                .clone(),
        );
        pool.add_transaction(a0_rep.clone(), 0);

        assert_eq!(best.next().unwrap().hash(), a0_rep.hash());
        best.no_updates();
        let (_, upper) = best.size_hint();
        let rest: Vec<_> = best.collect();
        assert!(rest.is_empty(), "already-yielded a1 must not be yielded twice: {rest:?}");
        assert!(upper.unwrap() >= rest.len());
    }

    #[test]
    fn test_live_stashed_replacement_blocks_superseded_head_and_child() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();
        let sender_a = Address::with_last_byte(0x01);
        let sender_b = Address::with_last_byte(0x02);

        let b0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender_b)
                .set_nonce(0)
                .set_max_fee(100)
                .set_priority_fee(3)
                .clone(),
        );
        let a0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender_a)
                .set_nonce(0)
                .set_max_fee(100)
                .set_priority_fee(2)
                .clone(),
        );
        pool.add_transaction(b0.clone(), 0);
        pool.add_transaction(a0.clone(), 0);

        let mut best = pool.best();
        assert_eq!(best.next().unwrap().hash(), b0.hash());

        // Replace `a0` with higher tip (5 > last_priority 3) so the live iterator stashes it.
        pool.remove_transaction(a0.id());
        let a0_rep = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender_a)
                .set_nonce(0)
                .set_max_fee(100)
                .set_priority_fee(5)
                .clone(),
        );
        pool.add_transaction(a0_rep, 0);

        // Superseded snapshot `a0` is evicted and stashed `a0_rep` is not yielded.
        assert!(best.next().is_none());

        // A child `a1` at tip 1 stays blocked behind stashed `a0_rep` (no nonce gap).
        let a1 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(sender_a)
                .set_nonce(1)
                .set_max_fee(100)
                .set_priority_fee(1)
                .clone(),
        );
        pool.add_transaction(a1, 0);

        assert!(best.next().is_none(), "a1 must remain blocked behind stashed replacement a0_rep");
    }

    /// Reference model of `BestTransactions` using explicit `BTreeMap` + `BTreeSet` matching
    /// pre-refactor `all`/`independent` semantics.
    struct RefBest<T: TransactionOrdering> {
        all: BTreeMap<TransactionId, PendingTransaction<T>>,
        independent: BTreeSet<PendingTransaction<T>>,
        invalid: FxHashSet<SenderId>,
        rx: Option<Receiver<PendingTransaction<T>>>,
        last_priority: Option<Priority<T::PriorityValue>>,
        skip_blobs: bool,
        allow_out_of_order: bool,
    }

    impl<T: TransactionOrdering> RefBest<T> {
        fn new(pool: &PendingPool<T>) -> Self {
            let mut all = BTreeMap::new();
            let mut independent = BTreeSet::new();
            for tx in pool.all() {
                let pending = pool.get(tx.id()).unwrap().clone();
                all.insert(*tx.id(), pending);
            }
            for (id, tx) in &all {
                let has_anc = id.unchecked_ancestor().is_some_and(|anc| all.contains_key(&anc));
                if !has_anc {
                    independent.insert(tx.clone());
                }
            }
            Self {
                all,
                independent,
                invalid: FxHashSet::default(),
                rx: Some(pool.new_transaction_receiver()),
                last_priority: None,
                skip_blobs: false,
                allow_out_of_order: false,
            }
        }

        fn add_new(&mut self) {
            if self.rx.is_none() {
                return
            }
            for _ in 0..MAX_NEW_TRANSACTIONS_PER_BATCH {
                let Some(rx) = self.rx.as_mut() else { break };
                match rx.try_recv() {
                    Ok(tx) => {
                        let tx_id = *tx.transaction.id();
                        let stash = !self.allow_out_of_order &&
                            self.last_priority.as_ref().is_some_and(|lp| &tx.priority > lp);
                        if let Some(prev) = self.all.insert(tx_id, tx.clone()) {
                            self.independent.remove(&prev);
                        }
                        if !stash &&
                            !tx_id
                                .unchecked_ancestor()
                                .is_some_and(|anc| self.all.contains_key(&anc))
                        {
                            self.independent.insert(tx);
                        }
                    }
                    Err(TryRecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }

        fn next(&mut self) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
            loop {
                self.add_new();
                let best = self.independent.pop_last()?;
                self.all.remove(best.transaction.id());
                if self.invalid.contains(&best.transaction.sender_id()) {
                    continue
                }
                if let Some(unlocked) = self.all.get(&best.unlocks()).cloned() {
                    self.independent.insert(unlocked);
                }
                if self.skip_blobs && best.transaction.is_eip4844() {
                    self.invalid.insert(best.transaction.sender_id());
                } else {
                    if self.rx.is_some() {
                        self.last_priority = Some(best.priority.clone());
                    }
                    return Some(best.transaction)
                }
            }
        }
    }

    #[derive(Debug, Clone)]
    enum LiveBestOp {
        Next,
        AddOrReplace { sender: u8, nonce: u64, tip: u128, is_blob: bool },
        MarkInvalid(u8),
        NoUpdates,
        SkipBlobs,
        AllowOutOfOrder,
    }

    fn live_best_op_strategy() -> impl Strategy<Value = LiveBestOp> {
        prop_oneof![
            5 => Just(LiveBestOp::Next),
            4 => (0u8..4, 0u64..3, 1u128..15, any::<bool>()).prop_map(
                |(sender, nonce, tip, is_blob)| LiveBestOp::AddOrReplace {
                    sender,
                    nonce,
                    tip,
                    is_blob,
                }
            ),
            1 => (0u8..4).prop_map(LiveBestOp::MarkInvalid),
            1 => Just(LiveBestOp::NoUpdates),
            1 => Just(LiveBestOp::SkipBlobs),
            1 => Just(LiveBestOp::AllowOutOfOrder),
        ]
    }

    proptest! {
        #[test]
        fn proptest_live_best_transactions_matches_reference(
            init in prop::collection::vec((0u8..4, 0u64..3, 1u128..15, any::<bool>()), 1..10),
            ops in prop::collection::vec(live_best_op_strategy(), 1..40),
        ) {
            let mut f = MockTransactionFactory::default();
            let mut pool = PendingPool::new(MockOrdering::default());
            let addrs: Vec<_> = (1u8..=4).map(Address::with_last_byte).collect();
            let sender_ids: Vec<_> =
                addrs.iter().map(|&a| f.ids.sender_id_or_create(a)).collect();

            let mut sender_next_nonce = [0u64; 4];
            for (sender, _nonce, tip, is_blob) in init {
                let s = sender as usize;
                let nonce = sender_next_nonce[s];
                sender_next_nonce[s] += 1;
                let tx = if is_blob {
                    f.validated_arc(
                        MockTransaction::eip4844()
                            .set_sender(addrs[s])
                            .set_nonce(nonce)
                            .set_max_fee(100)
                            .set_priority_fee(tip)
                            .clone(),
                    )
                } else {
                    f.validated_arc(
                        MockTransaction::eip1559()
                            .set_sender(addrs[s])
                            .set_nonce(nonce)
                            .set_max_fee(100)
                            .set_priority_fee(tip)
                            .clone(),
                    )
                };
                pool.add_transaction(tx, 0);
            }

            let mut best = pool.best();
            let mut reference = RefBest::new(&pool);

            for op in ops {
                match op {
                    LiveBestOp::Next => {
                        let got = best.next().map(|tx| *tx.hash());
                        let expected = reference.next().map(|tx| *tx.hash());
                        prop_assert_eq!(got, expected);
                    }
                    LiveBestOp::AddOrReplace { sender, nonce, tip, is_blob } => {
                        let s = sender as usize;
                        // Either replace an existing pooled nonce or append the next consecutive
                        // nonce for this sender (maintaining PendingPool's gapless invariant).
                        let target_nonce = if sender_next_nonce[s] == 0 {
                            0
                        } else {
                            nonce % (sender_next_nonce[s] + 1)
                        };
                        let id = TransactionId::new(sender_ids[s], target_nonce);
                        if target_nonce < sender_next_nonce[s] {
                            pool.remove_transaction(&id);
                        } else {
                            sender_next_nonce[s] += 1;
                        }
                        let tx = if is_blob {
                            f.validated_arc(
                                MockTransaction::eip4844()
                                    .set_sender(addrs[s])
                                    .set_nonce(target_nonce)
                                    .set_max_fee(100)
                                    .set_priority_fee(tip)
                                    .clone(),
                            )
                        } else {
                            f.validated_arc(
                                MockTransaction::eip1559()
                                    .set_sender(addrs[s])
                                    .set_nonce(target_nonce)
                                    .set_max_fee(100)
                                    .set_priority_fee(tip)
                                    .clone(),
                            )
                        };
                        pool.add_transaction(tx, 0);
                    }
                    LiveBestOp::MarkInvalid(sender) => {
                        let dummy = f.validated_arc(
                            MockTransaction::eip1559()
                                .set_sender(addrs[sender as usize])
                                .set_nonce(0)
                                .clone(),
                        );
                        best.mark_invalid(&dummy, InvalidPoolTransactionError::Underpriced);
                        reference.invalid.insert(sender_ids[sender as usize]);
                    }
                    LiveBestOp::NoUpdates => {
                        best.no_updates();
                        reference.rx = None;
                        reference.last_priority = None;
                    }
                    LiveBestOp::SkipBlobs => {
                        best.skip_blobs();
                        reference.skip_blobs = true;
                    }
                    LiveBestOp::AllowOutOfOrder => {
                        best.allow_updates_out_of_order();
                        reference.allow_out_of_order = true;
                    }
                }
            }

            // Drain remaining items and verify `size_hint` upper bound after `no_updates`.
            best.no_updates();
            reference.rx = None;
            reference.last_priority = None;
            let (_, upper) = best.size_hint();
            let exp_upper = reference.all.len();
            let got_rest: Vec<_> = best.map(|tx| *tx.hash()).collect();
            let mut exp_rest = Vec::new();
            while let Some(tx) = reference.next() {
                exp_rest.push(*tx.hash());
            }
            prop_assert_eq!(&got_rest, &exp_rest);
            prop_assert_eq!(upper, Some(exp_upper));
            prop_assert!(upper.unwrap() >= got_rest.len());
        }
    }

    #[test]
    fn test_live_replacement_replaces_independent_and_preserves_size_hint() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let tx0 = MockTransaction::eip1559().with_nonce(0).with_priority_fee(10).with_max_fee(10);
        let valid_tx0 = Arc::new(f.validated(tx0));
        let sender = valid_tx0.sender();
        pool.add_transaction(valid_tx0.clone(), 0);

        let mut best = pool.best();
        best.allow_updates_out_of_order();
        let (tx_sender, tx_receiver) =
            tokio::sync::broadcast::channel::<PendingTransaction<MockOrdering>>(16);
        best.new_transaction_receiver = Some(tx_receiver);

        let tx0_rep = MockTransaction::eip1559()
            .with_sender(sender)
            .with_nonce(0)
            .with_priority_fee(20)
            .with_max_fee(20);
        let valid_tx0_rep = Arc::new(f.validated(tx0_rep));
        tx_sender
            .send(PendingTransaction {
                submission_id: 1,
                transaction: valid_tx0_rep.clone(),
                priority: Priority::Value(20),
            })
            .unwrap();

        let yielded = best.next().expect("replacement tx0 should be yielded");
        assert_eq!(yielded.hash(), valid_tx0_rep.hash());
        best.no_updates();
        assert_eq!(best.size_hint(), (0, Some(0)));
        assert!(best.next().is_none());

        let mut best = pool.best();
        best.allow_updates_out_of_order();
        let (tx_sender, tx_receiver) =
            tokio::sync::broadcast::channel::<PendingTransaction<MockOrdering>>(16);
        best.new_transaction_receiver = Some(tx_receiver);
        assert_eq!(best.next().unwrap().hash(), valid_tx0.hash());

        let tx2_old = Arc::new(
            f.validated(
                MockTransaction::eip1559()
                    .with_sender(sender)
                    .with_nonce(2)
                    .with_priority_fee(5)
                    .with_max_fee(5),
            ),
        );
        let tx1 = Arc::new(
            f.validated(
                MockTransaction::eip1559()
                    .with_sender(sender)
                    .with_nonce(1)
                    .with_priority_fee(15)
                    .with_max_fee(15),
            ),
        );
        let tx2_new = Arc::new(
            f.validated(
                MockTransaction::eip1559()
                    .with_sender(sender)
                    .with_nonce(2)
                    .with_priority_fee(6)
                    .with_max_fee(6),
            ),
        );

        tx_sender
            .send(PendingTransaction {
                submission_id: 2,
                transaction: tx2_old,
                priority: Priority::Value(5),
            })
            .unwrap();
        tx_sender
            .send(PendingTransaction {
                submission_id: 3,
                transaction: tx1.clone(),
                priority: Priority::Value(15),
            })
            .unwrap();
        tx_sender
            .send(PendingTransaction {
                submission_id: 4,
                transaction: tx2_new.clone(),
                priority: Priority::Value(6),
            })
            .unwrap();

        assert_eq!(best.next().unwrap().hash(), tx1.hash());
        best.no_updates();
        let (_, upper) = best.size_hint();
        let rest: Vec<_> = best.collect();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].hash(), tx2_new.hash());
        assert_eq!(upper, Some(1));
    }

    #[test]
    fn test_live_stashed_replacement_removes_superseded_independent() {
        let mut pool = PendingPool::new(MockOrdering::default());
        let mut f = MockTransactionFactory::default();

        let tx_high =
            MockTransaction::eip1559().with_nonce(0).with_priority_fee(100).with_max_fee(100);
        let tx_low =
            MockTransaction::eip1559().with_nonce(0).with_priority_fee(10).with_max_fee(10);
        let valid_high = Arc::new(f.validated(tx_high));
        let valid_low = Arc::new(f.validated(tx_low));
        let low_sender = valid_low.sender();
        pool.add_transaction(valid_high.clone(), 0);
        pool.add_transaction(valid_low, 0);

        let mut best = pool.best();
        let (tx_sender, tx_receiver) =
            tokio::sync::broadcast::channel::<PendingTransaction<MockOrdering>>(16);
        best.new_transaction_receiver = Some(tx_receiver);

        assert_eq!(best.next().unwrap().hash(), valid_high.hash());

        let tx_low_rep = Arc::new(
            f.validated(
                MockTransaction::eip1559()
                    .with_sender(low_sender)
                    .with_nonce(0)
                    .with_priority_fee(200)
                    .with_max_fee(200),
            ),
        );
        tx_sender
            .send(PendingTransaction {
                submission_id: 1,
                transaction: tx_low_rep,
                priority: Priority::Value(200),
            })
            .unwrap();

        assert!(best.next().is_none());
        best.no_updates();
        assert_eq!(best.size_hint(), (0, Some(1)));
    }
}
