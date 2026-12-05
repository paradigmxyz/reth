use super::txpool::PendingFees;
use crate::{
    identifier::{SenderId, TransactionId},
    pool::size::SizeTracker,
    traits::BestTransactionsAttributes,
    PoolTransaction, SubPoolLimit, ValidPoolTransaction,
};
use std::{cmp::Ordering, collections::BTreeMap, ops::Bound::Unbounded, sync::Arc};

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
    /// _All_ Transactions that are currently inside the pool grouped by their identifier.
    by_id: BTreeMap<TransactionId, BlobTransaction<T>>,
    /// _All_ transactions sorted by blob priority, see [`BlobOrd`].
    ///
    /// This is only needed for eviction, so it is built on the first truncation and dropped when
    /// the pending fees change, instead of being kept sorted on every insert and fee update.
    eviction_order: Option<BTreeMap<BlobOrd, TransactionId>>,
    /// Keeps track of the current fees, which determine the priority of each transaction.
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

        let transaction = BlobTransaction { transaction: tx, submission_id };
        if let Some(order) = &mut self.eviction_order {
            order.insert(transaction.ord(&self.pending_fees), id);
        }
        self.by_id.insert(id, transaction);
    }

    const fn next_id(&mut self) -> u64 {
        let id = self.submission_id;
        self.submission_id = self.submission_id.wrapping_add(1);
        id
    }

    /// Returns an iterator over all transactions in the pool
    pub(crate) fn all(&self) -> impl ExactSizeIterator<Item = Arc<ValidPoolTransaction<T>>> + '_ {
        self.by_id.values().map(|tx| tx.transaction.clone())
    }

    /// Returns an iterator over all transactions for the given sender, using a `BTree` range
    /// query.
    pub(crate) fn txs_by_sender(
        &self,
        sender: SenderId,
    ) -> impl Iterator<Item = Arc<ValidPoolTransaction<T>>> + '_ {
        self.by_id
            .range((sender.start_bound(), Unbounded))
            .take_while(move |(other, _)| sender == other.sender)
            .map(|(_, tx)| Arc::clone(&tx.transaction))
    }

    /// Removes the transaction from the pool
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T>>> {
        // remove from queues
        let tx = self.by_id.remove(id)?;

        if let Some(order) = &mut self.eviction_order {
            order.remove(&tx.ord(&self.pending_fees));
        }

        // keep track of size
        self.size_of -= tx.transaction.size();

        Some(tx.transaction)
    }

    /// Returns all transactions that satisfy the given basefee and blobfee.
    ///
    /// Note: This does not remove any of the transactions from the pool.
    pub(crate) fn satisfy_attributes(
        &self,
        best_transactions_attributes: BestTransactionsAttributes,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let mut transactions = Vec::new();
        {
            // short path if blob_fee is None in provided best transactions attributes
            if let Some(blob_fee_to_satisfy) =
                best_transactions_attributes.blob_fee.map(|fee| fee as u128)
            {
                let mut iter = self.by_id.iter().peekable();

                while let Some((id, tx)) = iter.next() {
                    if tx.transaction.max_fee_per_blob_gas().unwrap_or_default() <
                        blob_fee_to_satisfy ||
                        tx.transaction.max_fee_per_gas() <
                            best_transactions_attributes.basefee as u128
                    {
                        // does not satisfy the blob fee or base fee
                        // still parked in blob pool -> skip descendant transactions
                        'this: while let Some((peek, _)) = iter.peek() {
                            if peek.sender != id.sender {
                                break 'this
                            }
                            iter.next();
                        }
                    } else {
                        transactions.push(tx.transaction.clone());
                    }
                }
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
    pub(crate) fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Returns whether the pool is empty
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Returns all transactions which:
    ///  * have a `max_fee_per_blob_gas` greater than or equal to the given `blob_fee`, _and_
    ///  * have a `max_fee_per_gas` greater than or equal to the given `base_fee`
    fn satisfy_pending_fee_ids(&self, pending_fees: &PendingFees) -> Vec<TransactionId> {
        let mut transactions = Vec::new();
        {
            let mut iter = self.by_id.iter().peekable();

            while let Some((id, tx)) = iter.next() {
                if tx.transaction.max_fee_per_blob_gas() < Some(pending_fees.blob_fee) ||
                    tx.transaction.max_fee_per_gas() < pending_fees.base_fee as u128
                {
                    // still parked in blob pool -> skip descendant transactions
                    'this: while let Some((peek, _)) = iter.peek() {
                        if peek.sender != id.sender {
                            break 'this
                        }
                        iter.next();
                    }
                } else {
                    transactions.push(*id);
                }
            }
        }
        transactions
    }

    /// Sets the [`PendingFees`] of the pool, which determine the priority of its transactions.
    fn set_pending_fees(&mut self, pending_fees: PendingFees) {
        if self.pending_fees != pending_fees {
            self.pending_fees = pending_fees;
            self.eviction_order = None;
        }
    }

    /// Returns all transactions sorted by eviction order, building the order if needed.
    fn eviction_order(&mut self) -> &mut BTreeMap<BlobOrd, TransactionId> {
        self.eviction_order.get_or_insert_with(|| {
            self.by_id.iter().map(|(id, tx)| (tx.ord(&self.pending_fees), *id)).collect()
        })
    }

    /// Removes all transactions (and their descendants) which:
    ///  * have a `max_fee_per_blob_gas` greater than or equal to the given `blob_fee`, _and_
    ///  * have a `max_fee_per_gas` greater than or equal to the given `base_fee`
    ///
    /// This also sets the [`PendingFees`] for the pool, resorting transactions based on their
    /// updated priority.
    ///
    /// Note: the transactions are not returned in a particular order.
    pub(crate) fn enforce_pending_fees(
        &mut self,
        pending_fees: &PendingFees,
    ) -> Vec<Arc<ValidPoolTransaction<T>>> {
        let removed = self
            .satisfy_pending_fee_ids(pending_fees)
            .into_iter()
            .map(|id| self.remove_transaction(&id).expect("transaction exists"))
            .collect();

        self.set_pending_fees(*pending_fees);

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

        while self.exceeds(&limit) {
            let (_, &id) = self.eviction_order().last_key_value().expect("pool is not empty");
            removed.push(self.remove_transaction(&id).expect("transaction exists"));
        }

        removed
    }

    /// Returns `true` if the transaction with the given id is already included in this pool.
    pub(crate) fn contains(&self, id: &TransactionId) -> bool {
        self.by_id.contains_key(id)
    }

    /// Retrieves a transaction with the given ID from the pool, if it exists.
    fn get(&self, id: &TransactionId) -> Option<&BlobTransaction<T>> {
        self.by_id.get(id)
    }

    /// Asserts that `by_id` is keyed by transaction id and, if the eviction order is built, that
    /// it is a bijection with `by_id` under the current pending fees.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        for (id, tx) in &self.by_id {
            assert_eq!(id, tx.transaction.id(), "by_id key does not match transaction id");
            assert!(tx.transaction.is_eip4844(), "transaction is not a blob tx");
            if let Some(order) = &self.eviction_order {
                assert_eq!(
                    order.get(&tx.ord(&self.pending_fees)),
                    Some(id),
                    "eviction order is out of sync with by_id"
                );
            }
        }
        if let Some(order) = &self.eviction_order {
            assert_eq!(self.by_id.len(), order.len(), "by_id.len() != eviction_order.len()");
        }
    }
}

impl<T: PoolTransaction> Default for BlobTransactions<T> {
    fn default() -> Self {
        Self {
            submission_id: 0,
            by_id: Default::default(),
            eviction_order: None,
            size_of: Default::default(),
            pending_fees: Default::default(),
        }
    }
}

/// A blob transaction in the pool.
#[derive(Debug)]
struct BlobTransaction<T: PoolTransaction> {
    /// Actual blob transaction.
    transaction: Arc<ValidPoolTransaction<T>>,
    /// Identifier that tags when transaction was submitted in the pool.
    submission_id: u64,
}

impl<T: PoolTransaction> BlobTransaction<T> {
    /// Returns the eviction order of the transaction, based on the given pending fees.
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
        Self { transaction: self.transaction.clone(), submission_id: self.submission_id }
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
            pool.set_pending_fees(ordering.network_fees);
            let order = pool.eviction_order().values().copied().collect::<Vec<_>>();

            // now iterate through the pool and make sure they're in the same order as the original
            // fees - map to TransactionFees so it's easier to compare the ordering without having
            // to see irrelevant fields
            let actual_txs = order
                .iter()
                .map(|id| &pool.by_id[id])
                .map(|tx| TransactionFees {
                    max_blob_fee: tx.transaction.max_fee_per_blob_gas().unwrap_or_default(),
                    max_priority_fee_per_gas: tx.transaction.priority_fee_or_price(),
                    max_fee_per_gas: tx.transaction.max_fee_per_gas(),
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
    fn test_eviction_order_kept_in_sync() {
        let mut factory = MockTransactionFactory::default();
        let mut pool = BlobTransactions::default();
        let fees = [(500, 700), (1_000, 1_500), (2_000, 300), (100, 2_500)];
        for (blob_fee, max_fee) in fees {
            let tx = MockTransaction::eip4844().with_blob_fee(blob_fee).with_max_fee(max_fee);
            pool.add_transaction(factory.validated_arc(tx));
        }
        pool.set_pending_fees(PendingFees { base_fee: 1_000, blob_fee: 1_000 });

        // Truncating builds the eviction order, which is then updated on inserts and removals.
        assert_eq!(pool.truncate_pool(SubPoolLimit { max_txs: 3, max_size: usize::MAX }).len(), 1);
        assert!(pool.eviction_order.is_some());
        let tx = MockTransaction::eip4844().with_blob_fee(50).with_max_fee(4_000);
        pool.add_transaction(factory.validated_arc(tx));
        let id = *pool.by_id.keys().next().unwrap();
        pool.remove_transaction(&id).unwrap();
        pool.assert_invariants();

        let mut rebuilt = pool.clone();
        rebuilt.eviction_order = None;
        assert_eq!(pool.eviction_order().clone(), *rebuilt.eviction_order());

        // A fee change drops the order, an unchanged fee keeps it.
        pool.set_pending_fees(pool.pending_fees);
        assert!(pool.eviction_order.is_some());
        pool.set_pending_fees(PendingFees { base_fee: 2_000, blob_fee: 100 });
        assert!(pool.eviction_order.is_none());
        pool.assert_invariants();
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
