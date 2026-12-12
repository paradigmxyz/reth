use crate::{
    identifier::{SenderId, TransactionId},
    pool::size::SizeTracker,
    PoolTransaction, SubPoolLimit, ValidPoolTransaction, TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER,
};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::{
    cmp::Ordering,
    collections::{hash_map::Entry, BTreeMap, BTreeSet},
    ops::{Bound::Unbounded, Deref},
    sync::Arc,
};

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
    /// _All_ Transactions that are currently inside the pool grouped by their identifier.
    by_id: BTreeMap<TransactionId, ParkedPoolTransaction<T>>,
    /// Keeps track of last submission id for each sender.
    ///
    /// This are sorted in reverse order, so the last (highest) submission id is first, and the
    /// lowest (oldest) is the last.
    last_sender_submission: BTreeSet<SubmissionSenderId>,
    /// Keeps track of the number of transactions in the pool by the sender and the last submission
    /// id.
    sender_transaction_count: FxHashMap<SenderId, SenderTransactionCount>,
    /// Lowest `(nonce, max_fee_per_gas)` per sender when `T::INDEX_BASEFEE` is enabled.
    sender_lowest: FxHashMap<SenderId, (u64, u128)>,
    /// Lowest-nonce transaction `(max_fee_per_gas, sender)` index for fast basefee enforcement.
    /// Empty when `T::INDEX_BASEFEE` is false.
    lowest_by_max_fee: BTreeSet<(u128, SenderId)>,
    /// Keeps track of the size of this pool.
    ///
    /// See also [`reth_primitives_traits::InMemorySize::size`].
    size_of: SizeTracker,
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
        let submission_id = self.next_id();

        // keep track of size
        self.size_of += tx.size();

        // update or create sender entry
        self.add_sender_count(tx.sender_id(), submission_id);
        if T::INDEX_BASEFEE {
            let max_fee = tx.max_fee_per_gas();
            match self.sender_lowest.entry(id.sender) {
                Entry::Occupied(mut entry) => {
                    let (lowest_nonce, lowest_fee) = entry.get_mut();
                    if id.nonce < *lowest_nonce {
                        self.lowest_by_max_fee.remove(&(*lowest_fee, id.sender));
                        *lowest_nonce = id.nonce;
                        *lowest_fee = max_fee;
                        self.lowest_by_max_fee.insert((max_fee, id.sender));
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert((id.nonce, max_fee));
                    self.lowest_by_max_fee.insert((max_fee, id.sender));
                }
            }
        }
        let transaction = ParkedPoolTransaction { submission_id, transaction: tx.into() };

        self.by_id.insert(id, transaction);
    }

    /// Increments the count of transactions for the given sender and updates the tracked submission
    /// id.
    fn add_sender_count(&mut self, sender: SenderId, submission_id: u64) {
        match self.sender_transaction_count.entry(sender) {
            Entry::Occupied(mut entry) => {
                let value = entry.get_mut();
                // remove the __currently__ tracked submission id
                self.last_sender_submission
                    .remove(&SubmissionSenderId::new(sender, value.last_submission_id));

                value.count += 1;
                value.last_submission_id = submission_id;
            }
            Entry::Vacant(entry) => {
                entry
                    .insert(SenderTransactionCount { count: 1, last_submission_id: submission_id });
            }
        }
        // insert a new entry
        self.last_sender_submission.insert(SubmissionSenderId::new(sender, submission_id));
    }

    /// Decrements the count of transactions for the given sender.
    ///
    /// If the count reaches zero, the sender is removed from the map.
    ///
    /// Note: this does not update the tracked submission id for the sender, because we're only
    /// interested in the __last__ submission id when truncating the pool.
    fn remove_sender_count(&mut self, sender_id: SenderId) -> bool {
        let removed_sender = match self.sender_transaction_count.entry(sender_id) {
            Entry::Occupied(mut entry) => {
                let value = entry.get_mut();
                value.count -= 1;
                if value.count == 0 {
                    entry.remove()
                } else {
                    return false
                }
            }
            Entry::Vacant(_) => {
                // This should never happen because the bisection between the two maps
                unreachable!("sender count not found {:?}", sender_id);
            }
        };

        // all transactions for this sender have been removed
        assert!(
            self.last_sender_submission
                .remove(&SubmissionSenderId::new(sender_id, removed_sender.last_submission_id)),
            "last sender transaction not found {sender_id:?}"
        );
        true
    }

    /// Returns an iterator over all transactions in the pool
    pub(crate) fn all(
        &self,
    ) -> impl ExactSizeIterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        self.by_id.values().map(|tx| tx.transaction.clone().into())
    }

    /// Removes the transaction from the pool
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        // remove from queues
        let tx = self.by_id.remove(id)?;
        let sender_empty = self.remove_sender_count(tx.transaction.sender_id());
        if T::INDEX_BASEFEE {
            if sender_empty {
                if let Some((_, old_fee)) = self.sender_lowest.remove(&id.sender) {
                    self.lowest_by_max_fee.remove(&(old_fee, id.sender));
                }
            } else if let Entry::Occupied(mut entry) = self.sender_lowest.entry(id.sender) &&
                entry.get().0 == id.nonce
            {
                let (_, old_fee) = *entry.get();
                self.lowest_by_max_fee.remove(&(old_fee, id.sender));
                if let Some((next_id, next_tx)) = self.by_id.range(id.sender.range()).next() {
                    let next_fee = next_tx.transaction.max_fee_per_gas();
                    *entry.get_mut() = (next_id.nonce, next_fee);
                    self.lowest_by_max_fee.insert((next_fee, id.sender));
                }
            }
        }

        // keep track of size
        self.size_of -= tx.transaction.size();

        Some(tx.transaction.into())
    }

    /// Retrieves transactions by sender, using `SmallVec` to efficiently handle up to
    /// `TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER` transactions.
    pub(crate) fn get_txs_by_sender(
        &self,
        sender: SenderId,
    ) -> SmallVec<[TransactionId; TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER]> {
        self.by_id
            .range((sender.start_bound(), Unbounded))
            .take_while(move |(other, _)| sender == other.sender)
            .map(|(tx_id, _)| *tx_id)
            .collect()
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
            .map(|(_, tx)| Arc::clone(&tx.transaction))
    }

    #[cfg(test)]
    pub(crate) fn get_senders_by_submission_id(
        &self,
    ) -> impl Iterator<Item = SubmissionSenderId> + '_ {
        self.last_sender_submission.iter().copied()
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

        while !self.last_sender_submission.is_empty() && limit.is_exceeded(self.len(), self.size())
        {
            // NOTE: This will not panic due to `!last_sender_transaction.is_empty()`
            let sender_id = self.last_sender_submission.last().unwrap().sender_id;

            // Drop transactions from this sender until the pool is under limits
            while let Some((tx_id, _)) = self.by_id.range(sender_id.range()).next_back() {
                let tx_id = *tx_id;
                if let Some(tx) = self.remove_transaction(&tx_id) {
                    removed.push(tx);
                }

                if !self.exceeds(&limit) {
                    break
                }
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
    pub(crate) fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Returns true if the pool exceeds the given limit
    #[inline]
    pub(crate) fn exceeds(&self, limit: &SubPoolLimit) -> bool {
        limit.is_exceeded(self.len(), self.size())
    }

    /// Returns whether the pool is empty
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Returns `true` if the transaction with the given id is already included in this pool.
    pub(crate) fn contains(&self, id: &TransactionId) -> bool {
        self.by_id.contains_key(id)
    }

    /// Retrieves a transaction with the given ID from the pool, if it exists.
    fn get(&self, id: &TransactionId) -> Option<&ParkedPoolTransaction<T>> {
        self.by_id.get(id)
    }

    /// Asserts that all subpool invariants
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        assert_eq!(
            self.last_sender_submission.len(),
            self.sender_transaction_count.len(),
            "last_sender_submission.len() != sender_transaction_count.len()"
        );
        if T::INDEX_BASEFEE {
            assert_eq!(self.sender_lowest.len(), self.sender_transaction_count.len());
            assert_eq!(self.lowest_by_max_fee.len(), self.sender_transaction_count.len());
            for (&sender, &(nonce, fee)) in &self.sender_lowest {
                let (first_id, first_tx) =
                    self.by_id.range(sender.range()).next().expect("sender has tx in by_id");
                assert_eq!(nonce, first_id.nonce);
                assert_eq!(fee, first_tx.transaction.max_fee_per_gas());
                assert!(self.lowest_by_max_fee.contains(&(fee, sender)));
            }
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
        self.satisfy_base_fee_ids(basefee as u128, |tx| {
            txs.push(tx.clone());
        });
        txs
    }

    /// Returns all transactions that satisfy the given basefee.
    fn satisfy_base_fee_ids<F>(&self, basefee: u128, mut tx_handler: F)
    where
        F: FnMut(&Arc<ValidPoolTransaction<T>>),
    {
        // Sort qualifying senders by `SenderId` so results match `by_id` traversal order, which
        // `best_transactions_with_attributes` relies on for equal-tip synthetic submission IDs.
        let mut senders = self
            .lowest_by_max_fee
            .range((basefee, SenderId::from(0))..)
            .map(|&(_, sender)| sender)
            .collect::<Vec<_>>();
        if senders.len() > 1 {
            senders.sort_unstable();
        }
        for sender in senders {
            for (_, tx) in self.by_id.range(sender.range()) {
                if tx.transaction.max_fee_per_gas() < basefee {
                    // still parked -> skip descendant transactions
                    break
                }
                tx_handler(&tx.transaction);
            }
        }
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
        let basefee = basefee as u128;
        if !self.lowest_by_max_fee.last().is_some_and(|&(fee, _)| fee >= basefee) {
            return
        }

        // Detach all qualifying sender heads in O(log N) instead of one B-tree removal per tx.
        let promoted_heads = self.lowest_by_max_fee.split_off(&(basefee, SenderId::from(0)));

        // When every sender's lowest-nonce tx qualifies, drain `by_id` sequentially instead of
        // doing O(N) individual B-tree removals across all four indexes.
        if self.lowest_by_max_fee.is_empty() {
            let old_by_id = std::mem::take(&mut self.by_id);
            let old_counts = std::mem::take(&mut self.sender_transaction_count);
            self.sender_lowest.clear();
            self.last_sender_submission.clear();
            self.size_of = Default::default();

            let mut parked_sender: Option<SenderId> = None;
            for (id, tx) in old_by_id {
                if parked_sender == Some(id.sender) || tx.transaction.max_fee_per_gas() < basefee {
                    if parked_sender == Some(id.sender) {
                        self.sender_transaction_count
                            .get_mut(&id.sender)
                            .expect("parked sender count exists")
                            .count += 1;
                    } else {
                        parked_sender = Some(id.sender);
                        let max_fee = tx.transaction.max_fee_per_gas();
                        self.sender_lowest.insert(id.sender, (id.nonce, max_fee));
                        self.lowest_by_max_fee.insert((max_fee, id.sender));
                        let last_sub = old_counts[&id.sender].last_submission_id;
                        self.sender_transaction_count.insert(
                            id.sender,
                            SenderTransactionCount { count: 1, last_submission_id: last_sub },
                        );
                        self.last_sender_submission
                            .insert(SubmissionSenderId::new(id.sender, last_sub));
                    }
                    self.size_of += tx.transaction.size();
                    self.by_id.insert(id, tx);
                } else {
                    tx_handler(tx.transaction.into());
                }
            }
            return
        }

        // Sort qualifying senders by `SenderId` so `by_id` removals and downstream pending-pool
        // insertions retain sequential B-tree locality.
        let mut senders = promoted_heads.into_iter().map(|(_, sender)| sender).collect::<Vec<_>>();
        if senders.len() > 1 {
            senders.sort_unstable();
        }

        let mut multi_ids = SmallVec::<[TransactionId; TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER]>::new();
        for sender in senders {
            let (lowest_nonce, _) =
                self.sender_lowest.remove(&sender).expect("indexed sender exists in sender_lowest");

            let Entry::Occupied(mut count_entry) = self.sender_transaction_count.entry(sender)
            else {
                unreachable!("sender count not found {:?}", sender);
            };

            if count_entry.get().count == 1 {
                let removed_sender = count_entry.remove();
                assert!(
                    self.last_sender_submission.remove(&SubmissionSenderId::new(
                        sender,
                        removed_sender.last_submission_id,
                    )),
                    "last sender transaction not found {sender:?}"
                );
                let tx = self
                    .by_id
                    .remove(&TransactionId::new(sender, lowest_nonce))
                    .expect("indexed lowest tx exists in by_id");
                self.size_of -= tx.transaction.size();
                tx_handler(tx.transaction.into());
                continue
            }

            // Multi-tx sender: scan only this sender's nonces until the first still-parked tx.
            multi_ids.clear();
            let mut next_parked = None;
            for (&id, tx) in self.by_id.range(sender.range()) {
                let max_fee = tx.transaction.max_fee_per_gas();
                if max_fee < basefee {
                    next_parked = Some((id.nonce, max_fee));
                    break
                }
                multi_ids.push(id);
            }

            let removed_count = multi_ids.len() as u64;
            let count_mut = count_entry.get_mut();
            count_mut.count -= removed_count;
            if count_mut.count == 0 {
                let removed_sender = count_entry.remove();
                assert!(
                    self.last_sender_submission.remove(&SubmissionSenderId::new(
                        sender,
                        removed_sender.last_submission_id,
                    )),
                    "last sender transaction not found {sender:?}"
                );
            } else if let Some((next_nonce, next_fee)) = next_parked {
                self.sender_lowest.insert(sender, (next_nonce, next_fee));
                self.lowest_by_max_fee.insert((next_fee, sender));
            }

            for id in multi_ids.drain(..) {
                if let Some(tx) = self.by_id.remove(&id) {
                    self.size_of -= tx.transaction.size();
                    tx_handler(tx.transaction.into());
                }
            }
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
            by_id: Default::default(),
            last_sender_submission: Default::default(),
            sender_transaction_count: Default::default(),
            sender_lowest: Default::default(),
            lowest_by_max_fee: Default::default(),
            size_of: Default::default(),
        }
    }
}

/// Keeps track of the number of transactions and the latest submission id for each sender.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SenderTransactionCount {
    count: u64,
    last_submission_id: u64,
}

/// Represents a transaction in this pool.
#[derive(Debug)]
struct ParkedPoolTransaction<T: ParkedOrd> {
    /// Identifier that tags when transaction was submitted in the pool.
    submission_id: u64,
    /// Actual transaction.
    transaction: T,
}

impl<T: ParkedOrd> Clone for ParkedPoolTransaction<T> {
    fn clone(&self) -> Self {
        Self { submission_id: self.submission_id, transaction: self.transaction.clone() }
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

    /// Whether [`ParkedPool`] should maintain the per-sender lowest-nonce max-fee index used by
    /// basefee enforcement.
    const INDEX_BASEFEE: bool = false;
}

/// Helper macro to implement necessary conversions for `ParkedOrd` trait
macro_rules! impl_ord_wrapper {
    ($name:ident, index_basefee = $index_basefee:expr) => {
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
            const INDEX_BASEFEE: bool = $index_basefee;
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

impl_ord_wrapper!(BasefeeOrd, index_basefee = true);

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

impl_ord_wrapper!(QueuedOrd, index_basefee = false);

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
    use alloy_primitives::{Address, TxHash};
    use proptest::prelude::*;
    use std::collections::HashSet;

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
    fn test_add_sender_count_new_sender() {
        // Initialize a mock transaction factory
        let mut f = MockTransactionFactory::default();
        // Create an empty transaction pool
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        // Generate a validated transaction and add it to the pool
        let tx = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx);

        // Define a new sender ID and submission ID
        let sender: SenderId = 11.into();
        let submission_id = 1;

        // Add the sender count to the pool
        pool.add_sender_count(sender, submission_id);

        // Assert that the sender transaction count is updated correctly
        assert_eq!(pool.sender_transaction_count.len(), 2);
        let sender_info = pool.sender_transaction_count.get(&sender).unwrap();
        assert_eq!(sender_info.count, 1);
        assert_eq!(sender_info.last_submission_id, submission_id);

        // Assert that the last sender submission is updated correctly
        assert_eq!(pool.last_sender_submission.len(), 2);
        let submission_info = pool.last_sender_submission.iter().next().unwrap();
        assert_eq!(submission_info.sender_id, sender);
        assert_eq!(submission_info.submission_id, submission_id);
    }

    #[reth_concurrency::test]
    fn test_add_sender_count_existing_sender() {
        // Initialize a mock transaction factory
        let mut f = MockTransactionFactory::default();
        // Create an empty transaction pool
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        // Generate a validated transaction and add it to the pool
        let tx = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx);

        // Define a sender ID and initial submission ID
        let sender: SenderId = 11.into();
        let initial_submission_id = 1;

        // Add the sender count to the pool with the initial submission ID
        pool.add_sender_count(sender, initial_submission_id);

        // Define a new submission ID
        let new_submission_id = 2;
        // Add the sender count to the pool with the new submission ID
        pool.add_sender_count(sender, new_submission_id);

        // Assert that the sender transaction count is updated correctly
        assert_eq!(pool.sender_transaction_count.len(), 2);
        let sender_info = pool.sender_transaction_count.get(&sender).unwrap();
        assert_eq!(sender_info.count, 2);
        assert_eq!(sender_info.last_submission_id, new_submission_id);

        // Assert that the last sender submission is updated correctly
        assert_eq!(pool.last_sender_submission.len(), 2);
        let submission_info = pool.last_sender_submission.iter().next().unwrap();
        assert_eq!(submission_info.sender_id, sender);
        assert_eq!(submission_info.submission_id, new_submission_id);
    }

    #[reth_concurrency::test]
    fn test_add_sender_count_multiple_senders() {
        // Initialize a mock transaction factory
        let mut f = MockTransactionFactory::default();
        // Create an empty transaction pool
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        // Generate two validated transactions and add them to the pool
        let tx1 = f.validated_arc(MockTransaction::eip1559().inc_price());
        let tx2 = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx1);
        pool.add_transaction(tx2);

        // Define two different sender IDs and their corresponding submission IDs
        let sender1: SenderId = 11.into();
        let sender2: SenderId = 22.into();

        // Add the sender counts to the pool
        pool.add_sender_count(sender1, 1);
        pool.add_sender_count(sender2, 2);

        // Assert that the sender transaction counts are updated correctly
        assert_eq!(pool.sender_transaction_count.len(), 4);

        let sender1_info = pool.sender_transaction_count.get(&sender1).unwrap();
        assert_eq!(sender1_info.count, 1);
        assert_eq!(sender1_info.last_submission_id, 1);

        let sender2_info = pool.sender_transaction_count.get(&sender2).unwrap();
        assert_eq!(sender2_info.count, 1);
        assert_eq!(sender2_info.last_submission_id, 2);

        // Assert that the last sender submission is updated correctly
        assert_eq!(pool.last_sender_submission.len(), 3);

        // Verify that sender 1 is not in the last sender submission
        let submission_info1 =
            pool.last_sender_submission.iter().find(|info| info.sender_id == sender1);
        assert!(submission_info1.is_none());

        // Verify that sender 2 is in the last sender submission
        let submission_info2 =
            pool.last_sender_submission.iter().find(|info| info.sender_id == sender2).unwrap();
        assert_eq!(submission_info2.sender_id, sender2);
        assert_eq!(submission_info2.submission_id, 2);
    }

    #[reth_concurrency::test]
    fn test_remove_sender_count() {
        // Initialize a mock transaction factory
        let mut f = MockTransactionFactory::default();
        // Create an empty transaction pool
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        // Generate two validated transactions and add them to the pool
        let tx1 = f.validated_arc(MockTransaction::eip1559().inc_price());
        let tx2 = f.validated_arc(MockTransaction::eip1559().inc_price());
        pool.add_transaction(tx1);
        pool.add_transaction(tx2);

        // Define two different sender IDs and their corresponding submission IDs
        let sender1: SenderId = 11.into();
        let sender2: SenderId = 22.into();

        // Add the sender counts to the pool
        pool.add_sender_count(sender1, 1);

        // We add sender 2 multiple times to test the removal of sender counts
        pool.add_sender_count(sender2, 2);
        pool.add_sender_count(sender2, 3);

        // Before removing the sender count we should have 4 sender transaction counts
        assert_eq!(pool.sender_transaction_count.len(), 4);
        assert!(pool.sender_transaction_count.contains_key(&sender1));

        // We should have 1 sender transaction count for sender 1 before removing the sender count
        assert_eq!(pool.sender_transaction_count.get(&sender1).unwrap().count, 1);

        // Remove the sender count for sender 1
        pool.remove_sender_count(sender1);

        // After removing the sender count we should have 3 sender transaction counts remaining
        assert_eq!(pool.sender_transaction_count.len(), 3);
        assert!(!pool.sender_transaction_count.contains_key(&sender1));

        // Check the sender transaction count for sender 2 before removing the sender count
        assert_eq!(
            *pool.sender_transaction_count.get(&sender2).unwrap(),
            SenderTransactionCount { count: 2, last_submission_id: 3 }
        );

        // Remove the sender count for sender 2
        pool.remove_sender_count(sender2);

        // After removing the sender count for sender 2, we still have 3 sender transaction counts
        // remaining.
        //
        // This is because we added sender 2 multiple times and we only removed the last submission.
        assert_eq!(pool.sender_transaction_count.len(), 3);
        assert!(pool.sender_transaction_count.contains_key(&sender2));

        // Sender transaction count for sender 2 should be updated correctly
        assert_eq!(
            *pool.sender_transaction_count.get(&sender2).unwrap(),
            SenderTransactionCount { count: 1, last_submission_id: 3 }
        );
    }

    #[reth_concurrency::test]
    fn test_pool_size() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        // Create a transaction with a specific size and add it to the pool
        let tx = f.validated_arc(MockTransaction::eip1559().set_size(1024).clone());
        pool.add_transaction(tx);

        // Assert that the reported size of the pool is correct
        assert_eq!(pool.size(), 1024);
    }

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[reth_concurrency::test]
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

    #[test]
    fn test_basefee_lowest_nonce_index_updates_and_promotions() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let sender_a = Address::with_last_byte(0x0a);
        let sender_b = Address::with_last_byte(0x0b);

        // Insert higher nonce first, then lower nonce; lowest_by_max_fee must track nonce 0.
        let a1 = f.validated_arc(
            MockTransaction::eip1559().set_sender(sender_a).set_nonce(1).set_max_fee(200).clone(),
        );
        let a0 = f.validated_arc(
            MockTransaction::eip1559().set_sender(sender_a).set_nonce(0).set_max_fee(500).clone(),
        );
        let b0 = f.validated_arc(
            MockTransaction::eip1559().set_sender(sender_b).set_nonce(0).set_max_fee(100).clone(),
        );
        let b1 = f.validated_arc(
            MockTransaction::eip1559().set_sender(sender_b).set_nonce(1).set_max_fee(900).clone(),
        );
        pool.add_transaction(a1.clone());
        pool.add_transaction(a0.clone());
        pool.add_transaction(b0);
        pool.add_transaction(b1);
        pool.assert_invariants();

        // At basefee 600 nothing qualifies (fast path).
        assert!(pool.enforce_basefee(600).is_empty());
        assert_eq!(pool.len(), 4);

        // At basefee 400: a0 qualifies, a1 (200 < 400) stays and becomes sender_a lowest;
        // sender_b is skipped because b0 (100 < 400) blocks b1 (900).
        let promoted = pool.enforce_basefee(400);
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].id(), a0.id());
        assert_eq!(pool.len(), 3);
        pool.assert_invariants();

        // At basefee 200: a1 now qualifies; sender_b still blocked by b0 (100 < 200).
        let promoted = pool.enforce_basefee(200);
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].id(), a1.id());
        assert_eq!(pool.len(), 2);
        pool.assert_invariants();

        // At basefee 100: both b0 and b1 qualify.
        let promoted = pool.enforce_basefee(100);
        assert_eq!(promoted.len(), 2);
        assert!(pool.is_empty());
        pool.assert_invariants();
    }

    #[test]
    fn test_enforce_basefee_mixed_single_and_multi_senders() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let single_ok = Address::with_last_byte(0x01);
        let single_low = Address::with_last_byte(0x02);
        let multi_full = Address::with_last_byte(0x03);
        let multi_partial = Address::with_last_byte(0x04);

        let s_ok = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(single_ok)
                .set_nonce(0)
                .set_max_fee(500)
                .set_size(100)
                .clone(),
        );
        let s_low = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(single_low)
                .set_nonce(0)
                .set_max_fee(200)
                .set_size(110)
                .clone(),
        );
        let mf0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(multi_full)
                .set_nonce(0)
                .set_max_fee(450)
                .set_size(120)
                .clone(),
        );
        let mf1 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(multi_full)
                .set_nonce(1)
                .set_max_fee(400)
                .set_size(130)
                .clone(),
        );
        let mp0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(multi_partial)
                .set_nonce(0)
                .set_max_fee(500)
                .set_size(140)
                .clone(),
        );
        let mp1 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(multi_partial)
                .set_nonce(1)
                .set_max_fee(420)
                .set_size(150)
                .clone(),
        );
        let mp2 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(multi_partial)
                .set_nonce(2)
                .set_max_fee(250)
                .set_size(160)
                .clone(),
        );

        for tx in [&s_ok, &s_low, &mf0, &mf1, &mp0, &mp1, &mp2] {
            pool.add_transaction(tx.clone());
        }
        pool.assert_invariants();

        // At basefee 400: s_ok, mf0, mf1, mp0, mp1 promote; s_low (200) and mp2 (250) stay.
        let promoted = pool.enforce_basefee(400);
        let promoted_ids: HashSet<_> = promoted.into_iter().map(|tx| *tx.id()).collect();
        let expected_ids: HashSet<_> =
            [s_ok.id(), mf0.id(), mf1.id(), mp0.id(), mp1.id()].into_iter().copied().collect();
        assert_eq!(promoted_ids, expected_ids);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.size(), 110 + 160);
        pool.assert_invariants();

        // At basefee 250: mp2 promotes; s_low stays.
        let promoted = pool.enforce_basefee(250);
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].id(), mp2.id());
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.size(), 110);
        pool.assert_invariants();

        // At basefee 200: s_low promotes and pool empties cleanly.
        let promoted = pool.enforce_basefee(200);
        assert_eq!(promoted.len(), 1);
        assert_eq!(promoted[0].id(), s_low.id());
        assert!(pool.is_empty());
        assert_eq!(pool.size(), 0);
        pool.assert_invariants();
    }

    #[test]
    fn test_enforce_basefee_full_drain_preserves_partial_sender_submission_id() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
        let s1 = Address::with_last_byte(0x11);
        let s2 = Address::with_last_byte(0x12);

        // Both senders have heads >= 400 so `lowest_by_max_fee` is empty after `split_off`,
        // hitting the sequential drain path, while s1 keeps nonces 1..=2 parked.
        let s1_n0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(s1)
                .set_nonce(0)
                .set_max_fee(500)
                .set_size(100)
                .clone(),
        );
        let s1_n1 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(s1)
                .set_nonce(1)
                .set_max_fee(200)
                .set_size(110)
                .clone(),
        );
        let s1_n2 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(s1)
                .set_nonce(2)
                .set_max_fee(600)
                .set_size(120)
                .clone(),
        );
        let s2_n0 = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(s2)
                .set_nonce(0)
                .set_max_fee(450)
                .set_size(130)
                .clone(),
        );

        for tx in [&s1_n0, &s1_n1, &s1_n2, &s2_n0] {
            pool.add_transaction(tx.clone());
        }
        let s1_last_sub = pool.sender_transaction_count[&s1_n0.sender_id()].last_submission_id;

        let promoted = pool.enforce_basefee(400);
        let promoted_ids: HashSet<_> = promoted.into_iter().map(|tx| *tx.id()).collect();
        let expected_ids: HashSet<_> = [s1_n0.id(), s2_n0.id()].into_iter().copied().collect();
        assert_eq!(promoted_ids, expected_ids);
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.size(), 110 + 120);
        assert_eq!(
            pool.sender_transaction_count[&s1_n0.sender_id()].last_submission_id,
            s1_last_sub
        );
        assert!(pool.contains(s1_n1.id()));
        assert!(pool.contains(s1_n2.id()));
        pool.assert_invariants();
    }

    #[test]
    fn test_queued_pool_skips_basefee_index() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<QueuedOrd<_>>::default();
        let tx = f.validated_arc(MockTransaction::eip1559().set_nonce(1).set_max_fee(500).clone());
        pool.add_transaction(tx.clone());
        assert!(pool.sender_lowest.is_empty());
        assert!(pool.lowest_by_max_fee.is_empty());
        pool.assert_invariants();
        let _ = pool.remove_transaction(tx.id());
        pool.assert_invariants();
    }

    #[test]
    fn test_satisfy_base_fee_transactions_preserves_sender_id_order() {
        let mut f = MockTransactionFactory::default();
        let mut pool = ParkedPool::<BasefeeOrd<_>>::default();

        let s1 = Address::with_last_byte(0x01);
        let s2 = Address::with_last_byte(0x02);
        let tx_a = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(s1)
                .set_nonce(0)
                .set_max_fee(90)
                .set_priority_fee(2)
                .clone(),
        );
        let tx_b = f.validated_arc(
            MockTransaction::eip1559()
                .set_sender(s2)
                .set_nonce(0)
                .set_max_fee(80)
                .set_priority_fee(2)
                .clone(),
        );
        assert!(tx_a.sender_id() < tx_b.sender_id());

        pool.add_transaction(tx_a.clone());
        pool.add_transaction(tx_b.clone());

        let satisfied = pool.satisfy_base_fee_transactions(70);
        let satisfied_ids: Vec<_> = satisfied.iter().map(|tx| *tx.id()).collect();
        assert_eq!(satisfied_ids, vec![*tx_a.id(), *tx_b.id()]);
        pool.assert_invariants();
    }

    #[derive(Debug, Clone)]
    enum ParkedOp {
        Add { sender: u8, nonce: u64, max_fee: u128, size: usize },
        Remove { sender: u8, nonce: u64 },
        SatisfyBaseFee(u64),
        EnforceBaseFee(u64),
        Truncate { max_txs: usize, max_size: usize },
    }

    fn parked_op_strategy() -> impl Strategy<Value = ParkedOp> {
        prop_oneof![
            5 => (0u8..6, 0u64..4, 10u128..120, 64usize..256).prop_map(
                |(sender, nonce, max_fee, size)| ParkedOp::Add { sender, nonce, max_fee, size }
            ),
            2 => (0u8..6, 0u64..4).prop_map(|(sender, nonce)| ParkedOp::Remove { sender, nonce }),
            2 => (0u64..130).prop_map(ParkedOp::SatisfyBaseFee),
            2 => (0u64..130).prop_map(ParkedOp::EnforceBaseFee),
            1 => (0usize..8, 0usize..1024)
                .prop_map(|(max_txs, max_size)| ParkedOp::Truncate { max_txs, max_size }),
        ]
    }

    /// Reference model of `ParkedPool<BasefeeOrd<_>>` using direct `BTreeMap` scans.
    #[derive(Default)]
    struct ReferenceBasefeeParkedPool {
        submission_id: u64,
        by_id: BTreeMap<TransactionId, Arc<ValidPoolTransaction<MockTransaction>>>,
        last_sender_sub: BTreeMap<SenderId, u64>,
        size: usize,
    }

    impl ReferenceBasefeeParkedPool {
        fn add(&mut self, tx: Arc<ValidPoolTransaction<MockTransaction>>) {
            let id = *tx.id();
            if self.by_id.contains_key(&id) {
                return;
            }
            self.submission_id += 1;
            self.last_sender_sub.insert(id.sender, self.submission_id);
            self.size += tx.size();
            self.by_id.insert(id, tx);
        }

        fn remove(
            &mut self,
            id: &TransactionId,
        ) -> Option<Arc<ValidPoolTransaction<MockTransaction>>> {
            let tx = self.by_id.remove(id)?;
            self.size -= tx.size();
            if self.by_id.range(id.sender.range()).next().is_none() {
                self.last_sender_sub.remove(&id.sender);
            }
            Some(tx)
        }

        fn satisfy(&self, basefee: u64) -> Vec<(TransactionId, TxHash)> {
            let basefee = basefee as u128;
            let mut out = Vec::new();
            let mut parked_sender: Option<SenderId> = None;
            for (id, tx) in &self.by_id {
                if parked_sender == Some(id.sender) {
                    continue;
                }
                if tx.max_fee_per_gas() < basefee {
                    parked_sender = Some(id.sender);
                    continue;
                }
                out.push((*id, *tx.hash()));
            }
            out
        }

        fn enforce(&mut self, basefee: u64) -> Vec<(TransactionId, TxHash)> {
            let ids = self.satisfy(basefee);
            for &(id, _) in &ids {
                self.remove(&id);
            }
            ids
        }

        fn truncate(&mut self, limit: SubPoolLimit) -> Vec<(TransactionId, TxHash)> {
            let mut removed = Vec::new();
            while self.by_id.len() > limit.max_txs || self.size > limit.max_size {
                let Some((&sender, _)) =
                    self.last_sender_sub.iter().min_by_key(|&(&s, &sub)| (sub, s))
                else {
                    break;
                };
                let Some(last_id) = self.by_id.range(sender.range()).next_back().map(|(k, _)| *k)
                else {
                    break;
                };
                if let Some(tx) = self.remove(&last_id) {
                    removed.push((*tx.id(), *tx.hash()));
                }
            }
            removed
        }
    }

    proptest! {
        #[test]
        fn proptest_basefee_parked_pool_matches_scan_reference(
            ops in prop::collection::vec(parked_op_strategy(), 1..80)
        ) {
            let mut f = MockTransactionFactory::default();
            let mut pool = ParkedPool::<BasefeeOrd<_>>::default();
            let mut reference = ReferenceBasefeeParkedPool::default();
            let addrs: Vec<_> = (1u8..=6).map(Address::with_last_byte).collect();
            let sender_ids: Vec<_> =
                addrs.iter().map(|&a| f.ids.sender_id_or_create(a)).collect();

            for op in ops {
                match op {
                    ParkedOp::Add { sender, nonce, max_fee, size } => {
                        let tx = f.validated_arc(
                            MockTransaction::eip1559()
                                .set_sender(addrs[sender as usize])
                                .set_nonce(nonce)
                                .set_max_fee(max_fee)
                                .set_size(size)
                                .clone(),
                        );
                        if !pool.contains(tx.id()) {
                            pool.add_transaction(tx.clone());
                            reference.add(tx);
                        }
                    }
                    ParkedOp::Remove { sender, nonce } => {
                        let id = TransactionId::new(sender_ids[sender as usize], nonce);
                        let got = pool.remove_transaction(&id).map(|tx| *tx.hash());
                        let expected = reference.remove(&id).map(|tx| *tx.hash());
                        prop_assert_eq!(got, expected);
                    }
                    ParkedOp::SatisfyBaseFee(bf) => {
                        let got: Vec<_> = pool
                            .satisfy_base_fee_transactions(bf)
                            .into_iter()
                            .map(|tx| (*tx.id(), *tx.hash()))
                            .collect();
                        let expected = reference.satisfy(bf);
                        prop_assert_eq!(got, expected);
                    }
                    ParkedOp::EnforceBaseFee(bf) => {
                        let got: Vec<_> = pool
                            .enforce_basefee(bf)
                            .into_iter()
                            .map(|tx| (*tx.id(), *tx.hash()))
                            .collect();
                        let expected = reference.enforce(bf);
                        prop_assert_eq!(got, expected);
                    }
                    ParkedOp::Truncate { max_txs, max_size } => {
                        let limit = SubPoolLimit { max_txs, max_size };
                        let got: Vec<_> = pool
                            .truncate_pool(limit)
                            .into_iter()
                            .map(|tx| (*tx.id(), *tx.hash()))
                            .collect();
                        let expected = reference.truncate(limit);
                        prop_assert_eq!(got, expected);
                    }
                }
                prop_assert_eq!(pool.len(), reference.by_id.len());
                prop_assert_eq!(pool.size(), reference.size);
                pool.assert_invariants();
            }
        }
    }
}
