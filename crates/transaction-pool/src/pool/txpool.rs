//! The internal transaction pool implementation.

use crate::{
    blobstore::PooledBlobSidecar,
    config::{LocalTransactionConfig, TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER},
    error::{
        Eip4844PoolTransactionError, Eip7702PoolTransactionError, InvalidPoolTransactionError,
        PoolError, PoolErrorKind,
    },
    identifier::{SenderId, SenderMap, SenderMapEntry, TransactionId},
    metrics::{AllTransactionsMetrics, TxPoolMetrics},
    pool::{
        best::BestTransactions,
        blob::BlobTransactions,
        parked::{BasefeeOrd, ParkedPool, QueuedOrd},
        pending::PendingPool,
        state::{SubPool, TxState},
        update::{Destination, PoolUpdate, UpdateOutcome},
        AddedPendingTransaction, AddedTransaction, AddedTransactionOutcome, AddedTransactionState,
        OnNewCanonicalStateOutcome, QueuedReason,
    },
    traits::{BestTransactionsAttributes, BlockInfo, PoolSize, TransactionOrigin},
    validate::{TransactionValidationOutcome, ValidTransaction},
    PoolConfig, PoolResult, PoolTransaction, PoolUpdateKind, PriceBumpConfig, TransactionOrdering,
    ValidPoolTransaction, U256,
};
use alloy_consensus::{
    constants::{
        EIP1559_TX_TYPE_ID, EIP2930_TX_TYPE_ID, EIP4844_TX_TYPE_ID, EIP7702_TX_TYPE_ID,
        KECCAK_EMPTY, LEGACY_TX_TYPE_ID,
    },
    Transaction,
};
use alloy_eips::{
    eip1559::{ETHEREUM_BLOCK_GAS_LIMIT_30M, MIN_PROTOCOL_BASE_FEE},
    eip4844::BLOB_TX_MIN_BLOB_GASPRICE,
};
#[cfg(test)]
use alloy_primitives::Address;
use alloy_primitives::{
    map::{hash_map::Entry as AlloyEntry, AddressSet, B256Map, B256Set},
    TxHash, B256,
};
use parking_lot::RwLock;
use reth_primitives_traits::transaction::error::InvalidTransactionError;
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
#[cfg(test)]
use std::collections::{HashMap, HashSet};
use std::{
    cmp::Ordering,
    collections::{btree_map, BTreeMap},
    fmt,
    mem::ManuallyDrop,
    ops::{
        Bound::{Excluded, Unbounded},
        Deref, DerefMut,
    },
    sync::Arc,
    time::Instant,
};

/// Pool limits and fees that the first transaction of a sender without pooled transactions is
/// validated against.
#[derive(Clone, Copy)]
struct NewSenderLimits<'a> {
    max_account_slots: usize,
    block_gas_limit: u64,
    minimal_protocol_basefee: u64,
    pending_fees: PendingFees,
    local_transactions_config: &'a LocalTransactionConfig,
    metrics: &'a AllTransactionsMetrics,
}

/// Switches for [`AllTxInner::insert_tx_slot`].
#[derive(Debug, Clone, Copy)]
struct InsertSlotOptions {
    /// Record the validated on-chain nonce and balance as the sender's info.
    update_sender_info: bool,
    /// Check the insert against tracked sender info that may be newer than the validated state.
    check_tracked_nonce: bool,
    /// Track the validated info of a new sender whose first transaction is rejected.
    track_rejected_sender: bool,
}

/// A transaction together with the sub-pool it is in.
type TxInSubPool<T> = (Arc<ValidPoolTransaction<T>>, SubPool);

/// Compact representation of changed accounts for a block or account update, avoiding
/// `FxHashMap` allocation on empty or small (<= 8 senders) updates; up to 4 senders are stored
/// inline.
pub(crate) enum ChangedSenders {
    Empty,
    Small(SmallVec<[(SenderId, SenderInfo); 4]>),
    Map(FxHashMap<SenderId, SenderInfo>),
}

impl ChangedSenders {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Small(s) => s.len(),
            Self::Map(m) => m.len(),
        }
    }
}

impl From<FxHashMap<SenderId, SenderInfo>> for ChangedSenders {
    fn from(map: FxHashMap<SenderId, SenderInfo>) -> Self {
        if map.is_empty() {
            Self::Empty
        } else {
            Self::Map(map)
        }
    }
}

/// Compact per-transaction metadata recorded during a fast batch insert when no per-tx event
/// listeners are installed, indexing promoted transactions in a single shared batch buffer.
pub(crate) struct BatchAddedTx<T: PoolTransaction> {
    pub(crate) transaction: Arc<ValidPoolTransaction<T>>,
    pub(crate) subpool: SubPool,
    pub(crate) promoted_start: u32,
    pub(crate) promoted_len: u32,
}

use tracing::{trace, warn};

#[cfg_attr(doc, aquamarine::aquamarine)]
// TODO: Inlined diagram due to a bug in aquamarine library, should become an include when it's
// fixed. See https://github.com/mersinvald/aquamarine/issues/50
// include_mmd!("docs/mermaid/txpool.mmd")
/// A pool that manages transactions.
///
/// This pool maintains the state of all transactions and stores them accordingly.
///
/// ```mermaid
/// graph TB
///   subgraph TxPool
///     direction TB
///     pool[(All Transactions)]
///     subgraph Subpools
///         direction TB
///         B3[(Queued)]
///         B1[(Pending)]
///         B2[(Basefee)]
///         B4[(Blob)]
///     end
///   end
///   discard([discard])
///   production([Block Production])
///   new([New Block])
///   A[Incoming Tx] --> B[Validation] -->|ins
///   pool --> |if ready + blobfee too low| B4
///   pool --> |if ready| B1
///   pool --> |if ready + basfee too low| B2
///   pool --> |nonce gap or lack of funds| B3
///   pool --> |update| pool
///   B1 --> |best| production
///   B2 --> |worst| discard
///   B3 --> |worst| discard
///   B4 --> |worst| discard
///   B1 --> |increased blob fee| B4
///   B4 --> |decreased blob fee| B1
///   B1 --> |increased base fee| B2
///   B2 --> |decreased base fee| B1
///   B3 --> |promote| B1
///   B3 --> |promote| B2
///   new --> |apply state changes| pool
/// ```
pub struct TxPool<T: TransactionOrdering> {
    /// pending subpool
    ///
    /// Holds transactions that are ready to be executed on the current state.
    pending_pool: PendingPool<T>,
    /// Pool settings to enforce limits etc.
    config: PoolConfig,
    /// queued subpool
    ///
    /// Holds all parked transactions that depend on external changes from the sender:
    ///
    ///    - blocked by missing ancestor transaction (has nonce gaps)
    ///    - sender lacks funds to pay for this transaction.
    queued_pool: ParkedPool<QueuedOrd<T::Transaction>>,
    /// base fee subpool
    ///
    /// Holds all parked transactions that currently violate the dynamic fee requirement but could
    /// be moved to pending if the base fee changes in their favor (decreases) in future blocks.
    basefee_pool: ParkedPool<BasefeeOrd<T::Transaction>>,
    /// Blob transactions in the pool that are __not pending__.
    ///
    /// This means they either do not satisfy the dynamic fee requirement or the blob fee
    /// requirement. These transactions can be moved to pending if the base fee or blob fee changes
    /// in their favor (decreases) in future blocks. The transaction may need both the base fee and
    /// blob fee to decrease to become executable.
    blob_pool: BlobTransactions<T::Transaction>,
    /// All transactions in the pool.
    all_transactions: AllTransactions<T::Transaction>,
    /// Transaction pool metrics
    metrics: TxPoolMetrics,
}

// === impl TxPool ===

impl<T: TransactionOrdering> TxPool<T> {
    /// Create a new graph pool instance.
    pub fn new(ordering: T, config: PoolConfig) -> Self {
        Self {
            pending_pool: PendingPool::with_buffer(
                ordering,
                config.max_new_pending_txs_notifications,
            ),
            queued_pool: Default::default(),
            basefee_pool: Default::default(),
            blob_pool: Default::default(),
            all_transactions: AllTransactions::new(&config),
            config,
            metrics: Default::default(),
        }
    }

    /// Retrieves the highest nonce for a specific sender from the transaction pool.
    pub fn get_highest_nonce_by_sender(&self, sender: SenderId) -> Option<u64> {
        self.all().last_tx(sender).map(|tx| tx.transaction.nonce())
    }

    /// Retrieves the highest transaction (wrapped in an `Arc`) for a specific sender from the
    /// transaction pool.
    pub fn get_highest_transaction_by_sender(
        &self,
        sender: SenderId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.all().last_tx(sender).map(|tx| Arc::clone(&tx.transaction))
    }

    /// Returns the transaction with the highest nonce that is executable given the on chain nonce.
    ///
    /// If the pool already tracks a higher nonce for the given sender, then this nonce is used
    /// instead.
    ///
    /// Note: The next pending pooled transaction must have the on chain nonce.
    pub(crate) fn get_highest_consecutive_transaction_by_sender(
        &self,
        mut on_chain: TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let mut last_consecutive_tx = None;

        // ensure this operates on the most recent
        if let Some(current) = self.all_transactions.sender_info(&on_chain.sender) {
            on_chain.nonce = on_chain.nonce.max(current.state_nonce);
        }

        let mut next_expected_nonce = on_chain.nonce;
        for (id, tx) in self.all().descendant_txs_inclusive(&on_chain) {
            if next_expected_nonce != id.nonce {
                break
            }
            next_expected_nonce = id.next_nonce();
            last_consecutive_tx = Some(tx);
        }

        last_consecutive_tx.map(|tx| Arc::clone(&tx.transaction))
    }

    /// Returns access to the [`AllTransactions`] container.
    pub(crate) const fn all(&self) -> &AllTransactions<T::Transaction> {
        &self.all_transactions
    }

    /// Returns all senders in the pool
    pub(crate) fn unique_senders(&self) -> AddressSet {
        self.all_transactions
            .by_sender
            .values()
            .filter_map(|entry| entry.txs.first().map(|tx| tx.transaction.sender()))
            .collect()
    }

    /// Returns stats about the size of pool.
    pub fn size(&self) -> PoolSize {
        PoolSize {
            pending: self.pending_pool.len(),
            pending_size: self.pending_pool.size(),
            basefee: self.basefee_pool.len(),
            basefee_size: self.basefee_pool.size(),
            queued: self.queued_pool.len(),
            queued_size: self.queued_pool.size(),
            blob: self.blob_pool.len(),
            blob_size: self.blob_pool.size(),
            total: self.all_transactions.len(),
        }
    }

    /// Returns the currently tracked block values
    pub const fn block_info(&self) -> BlockInfo {
        BlockInfo {
            block_gas_limit: self.all_transactions.inner.block_gas_limit,
            last_seen_block_hash: self.all_transactions.inner.last_seen_block_hash,
            last_seen_block_number: self.all_transactions.inner.last_seen_block_number,
            pending_basefee: self.all_transactions.inner.pending_fees.base_fee,
            pending_blob_fee: Some(self.all_transactions.inner.pending_fees.blob_fee),
        }
    }

    /// Updates the tracked blob fee
    fn update_blob_fee<F>(
        &mut self,
        mut pending_blob_fee: u128,
        base_fee_update: Ordering,
        mut on_promoted: F,
    ) where
        F: FnMut(&Arc<ValidPoolTransaction<T::Transaction>>),
    {
        std::mem::swap(&mut self.all_transactions.pending_fees.blob_fee, &mut pending_blob_fee);
        match (self.all_transactions.pending_fees.blob_fee.cmp(&pending_blob_fee), base_fee_update)
        {
            (Ordering::Equal, Ordering::Equal | Ordering::Greater) => {
                // fee unchanged, nothing to update
            }
            (Ordering::Greater, Ordering::Equal | Ordering::Greater) => {
                // increased blob fee: recheck pending pool and remove all that are no longer valid
                self.all_transactions.pending_fees_synced = false;
                self.all_transactions.all_non_queued_synced = false;
                let removed =
                    self.pending_pool.update_blob_fee(self.all_transactions.pending_fees.blob_fee);
                for tx in removed {
                    let to = {
                        let tx = self.all_transactions.get_mut(tx.id()).expect("tx exists in set");

                        // the blob fee is too high now, unset the blob fee cap block flag
                        tx.state.remove(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
                        tx.subpool = tx.state.into();
                        tx.subpool
                    };
                    self.add_transaction_to_subpool(to, tx);
                }
            }
            (Ordering::Greater, Ordering::Less) => {
                // The blob fee increased while the base fee decreased, so this update must both
                // park transactions that no longer cover the blob fee and promote transactions
                // that now cover both fees. Demote first so the promotion check sees the final
                // fee state.
                self.all_transactions.pending_fees_synced = false;
                self.all_transactions.all_non_queued_synced = false;
                let removed =
                    self.pending_pool.update_blob_fee(self.all_transactions.pending_fees.blob_fee);
                for tx in removed {
                    let to = {
                        let tx = self.all_transactions.get_mut(tx.id()).expect("tx exists in set");

                        tx.state.remove(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
                        tx.subpool = tx.state.into();
                        tx.subpool
                    };
                    self.add_transaction_to_subpool(to, tx);
                }

                let removed =
                    self.blob_pool.enforce_pending_fees(&self.all_transactions.pending_fees);
                for tx in removed {
                    let subpool = {
                        let tx_meta =
                            self.all_transactions.get_mut(tx.id()).expect("tx exists in set");
                        tx_meta.state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
                        tx_meta.state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
                        tx_meta.subpool = tx_meta.state.into();
                        tx_meta.subpool
                    };

                    if subpool.is_pending() {
                        on_promoted(&tx);
                    }

                    self.add_transaction_to_subpool(subpool, tx);
                }
            }
            (Ordering::Less, _) | (Ordering::Equal, Ordering::Less) => {
                // decreased blob/base fee: recheck blob pool and promote all that are now valid
                self.all_transactions.pending_fees_synced = false;
                self.all_transactions.all_non_queued_synced = false;
                let removed =
                    self.blob_pool.enforce_pending_fees(&self.all_transactions.pending_fees);
                for tx in removed {
                    let subpool = {
                        let tx_meta =
                            self.all_transactions.get_mut(tx.id()).expect("tx exists in set");
                        tx_meta.state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
                        tx_meta.state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
                        tx_meta.subpool = tx_meta.state.into();
                        tx_meta.subpool
                    };

                    if subpool.is_pending() {
                        on_promoted(&tx);
                    }

                    self.add_transaction_to_subpool(subpool, tx);
                }
            }
        }
    }

    /// Updates the tracked basefee
    ///
    /// Depending on the change in direction of the basefee, this will promote or demote
    /// transactions from the basefee pool.
    fn update_basefee<F>(&mut self, mut pending_basefee: u64, mut on_promoted: F) -> Ordering
    where
        F: FnMut(&Arc<ValidPoolTransaction<T::Transaction>>),
    {
        std::mem::swap(&mut self.all_transactions.pending_fees.base_fee, &mut pending_basefee);
        match self.all_transactions.pending_fees.base_fee.cmp(&pending_basefee) {
            Ordering::Equal => {
                // fee unchanged, nothing to update
                Ordering::Equal
            }
            Ordering::Greater => {
                // increased base fee: recheck pending pool and remove all that are no longer valid
                self.all_transactions.pending_fees_synced = false;
                self.all_transactions.all_non_queued_synced = false;
                let removed =
                    self.pending_pool.update_base_fee(self.all_transactions.pending_fees.base_fee);
                for tx in removed {
                    let to = {
                        let tx = self.all_transactions.get_mut(tx.id()).expect("tx exists in set");
                        tx.state.remove(TxState::ENOUGH_FEE_CAP_BLOCK);
                        tx.subpool = tx.state.into();
                        tx.subpool
                    };
                    self.add_transaction_to_subpool(to, tx);
                }

                Ordering::Greater
            }
            Ordering::Less => {
                // Base fee decreased: recheck BaseFee and promote.
                // Invariants:
                // - BaseFee contains only non-blob txs (blob txs live in Blob) and they already
                //   have ENOUGH_BLOB_FEE_CAP_BLOCK.
                // - PENDING_POOL_BITS = BASE_FEE_POOL_BITS | ENOUGH_FEE_CAP_BLOCK |
                //   ENOUGH_BLOB_FEE_CAP_BLOCK.
                // With the lower base fee they gain ENOUGH_FEE_CAP_BLOCK, so we can set the bit and
                // insert directly into Pending (skip generic routing).
                self.all_transactions.pending_fees_synced = false;
                self.all_transactions.all_non_queued_synced = false;
                let current_base_fee = self.all_transactions.pending_fees.base_fee;
                self.basefee_pool.enforce_basefee_with(current_base_fee, |tx| {
                    // Update transaction state — guaranteed Pending by the invariants above
                    let subpool = {
                        let meta =
                            self.all_transactions.get_mut(tx.id()).expect("tx exists in set");
                        meta.state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
                        meta.subpool = meta.state.into();
                        meta.subpool
                    };

                    if subpool.is_pending() {
                        on_promoted(&tx);
                    }

                    trace!(target: "txpool", hash=%tx.transaction.hash(), pool=?subpool, "Adding transaction to a subpool");
                    match subpool {
                        SubPool::Queued => self.queued_pool.add_transaction(tx),
                        SubPool::Pending => {
                            self.pending_pool.add_transaction(tx, current_base_fee);
                        }
                        SubPool::Blob => {
                            self.blob_pool.add_transaction(tx);
                        }
                        SubPool::BaseFee => {
                            // This should be unreachable as transactions from BaseFee pool with decreased
                            // basefee are guaranteed to become Pending
                            warn!(target: "txpool", "BaseFee transactions should become Pending after basefee decrease");
                        }
                    }
                });

                Ordering::Less
            }
        }
    }

    /// Sets the current block info for the pool.
    ///
    /// This will also apply updates to the pool based on the new base fee and blob fee.
    ///
    /// Returns the outcome containing any transactions that were promoted due to fee changes.
    pub fn set_block_info(&mut self, info: BlockInfo) -> UpdateOutcome<T::Transaction> {
        let mut outcome = UpdateOutcome::default();

        // first update the subpools based on the new values, collecting promoted transactions
        let basefee_ordering = self.update_basefee(info.pending_basefee, |tx| {
            outcome.promoted.push(tx.clone());
        });
        if let Some(blob_fee) = info.pending_blob_fee {
            self.update_blob_fee(blob_fee, basefee_ordering, |tx| {
                outcome.promoted.push(tx.clone());
            })
        }
        // then update tracked values
        self.all_transactions.set_block_info(info);

        outcome
    }

    /// Returns an iterator that yields transactions that are ready to be included in the block with
    /// the tracked fees.
    pub(crate) fn best_transactions(&self) -> BestTransactions<T> {
        self.pending_pool.best()
    }

    /// Returns an iterator that yields transactions that are ready to be included in the block with
    /// the given base fee and optional blob fee.
    ///
    /// If the provided attributes differ from the currently tracked fees, this will also include
    /// transactions that are unlocked by the new fees, or exclude transactions that are no longer
    /// valid with the new fees.
    pub(crate) fn best_transactions_with_attributes(
        &self,
        best_transactions_attributes: BestTransactionsAttributes,
    ) -> Box<dyn crate::traits::BestTransactions<Item = Arc<ValidPoolTransaction<T::Transaction>>>>
    {
        // First we need to check if the given base fee is different than what's currently being
        // tracked
        match best_transactions_attributes.basefee.cmp(&self.all_transactions.pending_fees.base_fee)
        {
            Ordering::Equal => {
                // for EIP-4844 transactions we also need to check if the blob fee is now lower than
                // what's currently being tracked, if so we need to include transactions from the
                // blob pool that are valid with the lower blob fee
                let new_blob_fee = best_transactions_attributes.blob_fee.unwrap_or_default();
                match new_blob_fee.cmp(&(self.all_transactions.pending_fees.blob_fee as u64)) {
                    Ordering::Less => {
                        // it's possible that this swing unlocked more blob transactions
                        let unlocked =
                            self.blob_pool.satisfy_attributes(best_transactions_attributes);
                        Box::new(self.pending_pool.best_with_unlocked_and_attributes(
                            unlocked,
                            best_transactions_attributes.basefee,
                            new_blob_fee,
                        ))
                    }
                    Ordering::Equal => Box::new(self.pending_pool.best()),
                    Ordering::Greater => {
                        // no additional transactions unlocked
                        Box::new(self.pending_pool.best_with_basefee_and_blobfee(
                            best_transactions_attributes.basefee,
                            best_transactions_attributes.blob_fee.unwrap_or_default(),
                        ))
                    }
                }
            }
            Ordering::Greater => {
                // base fee increased, we need to check how the blob fee moved
                let new_blob_fee = best_transactions_attributes.blob_fee.unwrap_or_default();
                match new_blob_fee.cmp(&(self.all_transactions.pending_fees.blob_fee as u64)) {
                    Ordering::Less => {
                        // it's possible that this swing unlocked more blob transactions
                        let unlocked =
                            self.blob_pool.satisfy_attributes(best_transactions_attributes);
                        Box::new(self.pending_pool.best_with_unlocked_and_attributes(
                            unlocked,
                            best_transactions_attributes.basefee,
                            new_blob_fee,
                        ))
                    }
                    Ordering::Equal | Ordering::Greater => {
                        // no additional transactions unlocked
                        Box::new(self.pending_pool.best_with_basefee_and_blobfee(
                            best_transactions_attributes.basefee,
                            new_blob_fee,
                        ))
                    }
                }
            }
            Ordering::Less => {
                // base fee decreased, we need to move transactions from the basefee + blob pool to
                // the pending pool that might be unlocked by the lower base fee
                let mut unlocked = self
                    .basefee_pool
                    .satisfy_base_fee_transactions(best_transactions_attributes.basefee);

                // also include blob pool transactions that are now unlocked
                unlocked.extend(self.blob_pool.satisfy_attributes(best_transactions_attributes));

                Box::new(self.pending_pool.best_with_unlocked_and_attributes(
                    unlocked,
                    best_transactions_attributes.basefee,
                    best_transactions_attributes.blob_fee.unwrap_or_default(),
                ))
            }
        }
    }

    /// Returns all transactions from the pending sub-pool
    pub(crate) fn pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.pending_pool.all_vec()
    }
    /// Returns up to the first `max` transactions from the pending sub-pool in `TransactionId`
    /// order.
    pub(crate) fn pending_transactions_max(
        &self,
        max: usize,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.pending_pool.all_max(max)
    }
    /// Returns an iterator over all transactions from the pending sub-pool
    pub(crate) fn pending_transactions_iter(
        &self,
    ) -> impl Iterator<Item = Arc<ValidPoolTransaction<T::Transaction>>> + '_ {
        self.pending_pool.all()
    }

    /// Returns the number of transactions from the pending sub-pool
    pub(crate) const fn pending_transactions_count(&self) -> usize {
        self.pending_pool.len()
    }

    /// Returns all pending transactions filtered by predicate
    pub(crate) fn pending_transactions_with_predicate(
        &self,
        mut predicate: impl FnMut(&ValidPoolTransaction<T::Transaction>) -> bool,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.pending_transactions_iter().filter(|tx| predicate(tx)).collect()
    }

    /// Returns all pending transactions for the specified sender
    pub(crate) fn pending_txs_by_sender(
        &self,
        sender: SenderId,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.pending_pool.txs_by_sender_vec(sender)
    }

    /// Returns all transactions from parked pools
    pub(crate) fn queued_transactions(&self) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.basefee_pool.all().chain(self.queued_pool.all()).chain(self.blob_pool.all()).collect()
    }

    /// Returns the number of transactions in parked pools
    pub(crate) const fn queued_transactions_count(&self) -> usize {
        self.basefee_pool.len() + self.queued_pool.len() + self.blob_pool.len()
    }

    /// Returns queued and pending transactions for the specified sender
    pub fn queued_and_pending_txs_by_sender(
        &self,
        sender: SenderId,
    ) -> (SmallVec<[TransactionId; TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER]>, Vec<TransactionId>) {
        (self.queued_pool.get_txs_by_sender(sender), self.pending_pool.get_txs_by_sender(sender))
    }

    /// Returns all queued transactions for the specified sender
    pub(crate) fn queued_txs_by_sender(
        &self,
        sender: SenderId,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.basefee_pool
            .txs_by_sender(sender)
            .chain(self.queued_pool.txs_by_sender(sender))
            .chain(self.blob_pool.txs_by_sender(sender))
            .collect()
    }

    /// Returns `true` if the transaction with the given hash is already included in this pool.
    pub(crate) fn contains(&self, tx_hash: &TxHash) -> bool {
        self.all_transactions.contains(tx_hash)
    }

    /// Returns `true` if the transaction with the given id is already included in the given subpool
    #[cfg(test)]
    pub(crate) fn subpool_contains(&self, subpool: SubPool, id: &TransactionId) -> bool {
        match subpool {
            SubPool::Queued => self.queued_pool.contains(id),
            SubPool::Pending => self.pending_pool.contains(id),
            SubPool::BaseFee => self.basefee_pool.contains(id),
            SubPool::Blob => self.blob_pool.contains(id),
        }
    }

    /// Returns `true` if the pool is over its configured limits.
    #[inline]
    pub(crate) fn is_exceeded(&self) -> bool {
        self.config.is_exceeded(self.size())
    }

    /// Returns the transaction for the given hash.
    #[inline]
    pub(crate) fn get(
        &self,
        tx_hash: &TxHash,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.all_transactions.by_hash.get(tx_hash).cloned()
    }

    /// Returns all transactions sent from the given sender.
    pub(crate) fn get_transactions_by_sender(
        &self,
        sender: SenderId,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.all_transactions.txs_iter(sender).map(|(_, tx)| Arc::clone(&tx.transaction)).collect()
    }

    /// Returns a pending transaction sent by the given sender with the given nonce.
    pub(crate) fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: SenderId,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        self.all_transactions
            .get(&TransactionId::new(sender, nonce))
            .filter(|tx| tx.subpool.is_pending())
            .map(|tx| Arc::clone(&tx.transaction))
    }

    /// Updates only the pending fees without triggering subpool updates.
    /// Returns the previous base fee and blob fee values.
    const fn update_pending_fees_only(
        &mut self,
        mut new_base_fee: u64,
        new_blob_fee: Option<u128>,
    ) -> (u64, u128) {
        let base_changed = self.all_transactions.inner.pending_fees.base_fee != new_base_fee;
        std::mem::swap(&mut self.all_transactions.inner.pending_fees.base_fee, &mut new_base_fee);

        let prev_blob_fee = if let Some(mut blob_fee) = new_blob_fee {
            if self.all_transactions.inner.pending_fees.blob_fee != blob_fee {
                self.all_transactions.inner.pending_fees_synced = false;
                self.all_transactions.inner.all_non_queued_synced = false;
            }
            std::mem::swap(&mut self.all_transactions.inner.pending_fees.blob_fee, &mut blob_fee);
            blob_fee
        } else {
            self.all_transactions.inner.pending_fees.blob_fee
        };
        if base_changed {
            self.all_transactions.inner.pending_fees_synced = false;
            self.all_transactions.inner.all_non_queued_synced = false;
        }

        (new_base_fee, prev_blob_fee)
    }

    /// Applies fee-based promotion updates based on the previous fees.
    ///
    /// Records promoted transactions based on fee swings.
    ///
    /// Caution: This expects that the fees were previously already updated via
    /// [`Self::update_pending_fees_only`].
    fn apply_fee_updates(
        &mut self,
        prev_base_fee: u64,
        prev_blob_fee: u128,
        outcome: &mut UpdateOutcome<T::Transaction>,
    ) {
        let new_base_fee = self.all_transactions.pending_fees.base_fee;
        let new_blob_fee = self.all_transactions.pending_fees.blob_fee;

        if new_base_fee == prev_base_fee && new_blob_fee == prev_blob_fee {
            // nothing to update
            return;
        }

        let was_synced = self.all_transactions.all_non_queued_synced &&
            self.all_transactions.pending_fees_synced &&
            self.all_transactions.last_full_update_fees == self.all_transactions.pending_fees;

        if was_synced {
            // `update_accounts` ran a full pass over `AllTransactions` with the new fees and
            // verified in release mode that every transaction in `pending_pool`, `basefee_pool`,
            // and `blob_pool` was visited (no unvisited non-queued transactions after nonce gaps
            // and no fee-eligible transactions remaining in `blob_pool`). Only pending priorities
            // (on base fee increase) and `blob_pool` tracked fees need updating.
            let base_fee_ordering = new_base_fee.cmp(&prev_base_fee);
            if base_fee_ordering == Ordering::Greater {
                self.pending_pool.mark_priorities_dirty(new_base_fee);
            }
            match (new_blob_fee.cmp(&prev_blob_fee), base_fee_ordering) {
                (Ordering::Less, _) | (Ordering::Equal | Ordering::Greater, Ordering::Less) => {
                    #[cfg(debug_assertions)]
                    debug_assert!(
                        !self.blob_pool.has_eligible_for_fees(&self.all_transactions.pending_fees),
                        "blob pool should not contain eligible txs after full fee sync"
                    );
                    self.blob_pool.set_pending_fees(self.all_transactions.pending_fees);
                }
                _ => {}
            }
            return;
        }

        // IMPORTANT:
        // Restore previous fees so that the update fee functions correctly handle fee swings
        self.all_transactions.pending_fees.base_fee = prev_base_fee;
        self.all_transactions.pending_fees.blob_fee = prev_blob_fee;

        let base_fee_ordering = self.update_basefee(new_base_fee, |tx| {
            outcome.promoted.push(tx.clone());
        });

        self.update_blob_fee(new_blob_fee, base_fee_ordering, |tx| {
            outcome.promoted.push(tx.clone());
        });
    }

    /// Updates the transactions for the changed senders.
    pub(crate) fn update_accounts(
        &mut self,
        changed_senders: impl Into<ChangedSenders>,
    ) -> UpdateOutcome<T::Transaction> {
        let changed_senders = changed_senders.into();
        // Apply the state changes to the total set of transactions which triggers sub-pool updates.
        let mut updates = self
            .all_transactions
            .update_inner(&changed_senders, !self.config.enforce_tracked_nonce);

        if updates.len() >= 16 {
            self.pending_pool.clear_highest_nonces_by_priority();
            self.blob_pool.clear_ordered();
            self.basefee_pool.clear_ordered();
            self.queued_pool.clear_ordered();
        }

        // Process the sub-pool updates
        let mut outcome = UpdateOutcome::default();
        if self.config.enforce_tracked_nonce {
            // Track the changed accounts only after the discards: a discard that removes the
            // sender's last transaction also removes its info, and the tracked nonce must survive
            // for `add_transaction` to reject a stale validation result.
            self.process_updates_slice(&updates, &mut outcome);
            updates.clear();
            match changed_senders {
                ChangedSenders::Empty => {}
                ChangedSenders::Small(s) => {
                    for (sender, info) in s {
                        self.all_transactions.set_sender_info(sender, info);
                    }
                }
                ChangedSenders::Map(m) => {
                    for (sender, info) in m {
                        self.all_transactions.set_sender_info(sender, info);
                    }
                }
            }
        } else {
            self.process_updates_slice(&updates, &mut outcome);
            updates.clear();
        }
        self.all_transactions.update_buffer = updates;
        // update the metrics after the update
        self.update_size_metrics();
        outcome
    }

    /// Updates the entire pool after a new block was mined.
    ///
    /// This removes all mined transactions, updates according to the new base fee and blob fee and
    /// rechecks sender allowance based on the given changed sender infos.
    pub(crate) fn on_canonical_state_change(
        &mut self,
        block_info: BlockInfo,
        mined_transactions: Vec<TxHash>,
        changed_senders: impl Into<ChangedSenders>,
        _update_kind: PoolUpdateKind,
    ) -> OnNewCanonicalStateOutcome<T::Transaction> {
        // update block info
        let block_hash = block_info.last_seen_block_hash;

        // This update changes many pending transactions and does not evict. Building the eviction
        // order again at the next eviction is cheaper than keeping it up to date.
        self.pending_pool.clear_highest_nonces_by_priority();
        self.blob_pool.clear_ordered();
        self.basefee_pool.clear_ordered();
        self.queued_pool.clear_ordered();
        if mined_transactions.len() >= 128 {
            self.pending_pool.invalidate_caches_for_bulk_update(mined_transactions.len());
        }

        // Remove all transaction that were included in the block
        let mut removed_txs_count = 0;
        for tx_hash in &mined_transactions {
            if self.prune_transaction_by_hash(tx_hash).is_some() {
                removed_txs_count += 1;
            }
        }

        // Update removed transactions metric
        self.metrics.removed_transactions.increment(removed_txs_count);

        // Update fees internally first without triggering subpool updates based on fee movements
        // This must happen before we update the changed so that all account updates use the new fee
        // values, this way all changed accounts remain unaffected by the fee updates that are
        // performed in next step and we don't collect promotions twice
        let (prev_base_fee, prev_blob_fee) =
            self.update_pending_fees_only(block_info.pending_basefee, block_info.pending_blob_fee);

        // Now update accounts with the new fees already set
        let mut outcome = self.update_accounts(changed_senders);

        // Apply subpool updates based on fee changes
        // This will record any additional promotions based on fee movements
        self.apply_fee_updates(prev_base_fee, prev_blob_fee, &mut outcome);

        // Update the rest of block info (without triggering fee updates again)
        self.all_transactions.set_block_info(block_info);

        self.update_transaction_type_metrics();
        self.metrics.performed_state_updates.increment(1);

        OnNewCanonicalStateOutcome {
            block_hash,
            mined: mined_transactions,
            promoted: outcome.promoted,
            discarded: outcome.discarded,
        }
    }

    /// Update sub-pools size metrics.
    pub(crate) fn update_size_metrics(&self) {
        self.all_transactions.update_size_metrics();
        let stats = self.size();
        self.metrics.pending_pool_transactions.set(stats.pending as f64);
        self.metrics.pending_pool_size_bytes.set(stats.pending_size as f64);
        self.metrics.basefee_pool_transactions.set(stats.basefee as f64);
        self.metrics.basefee_pool_size_bytes.set(stats.basefee_size as f64);
        self.metrics.queued_pool_transactions.set(stats.queued as f64);
        self.metrics.queued_pool_size_bytes.set(stats.queued_size as f64);
        self.metrics.blob_pool_transactions.set(stats.blob as f64);
        self.metrics.blob_pool_size_bytes.set(stats.blob_size as f64);
        self.metrics.total_transactions.set(stats.total as f64);
    }

    /// Updates transaction type metrics for the entire pool.
    pub(crate) fn update_transaction_type_metrics(&self) {
        let counts = &self.all_transactions.tx_type_counts;
        self.metrics.total_legacy_transactions.set(counts.legacy as f64);
        self.metrics.total_eip2930_transactions.set(counts.eip2930 as f64);
        self.metrics.total_eip1559_transactions.set(counts.eip1559 as f64);
        self.metrics.total_eip4844_transactions.set(counts.eip4844 as f64);
        self.metrics.total_eip7702_transactions.set(counts.eip7702 as f64);
        self.metrics.total_other_transactions.set(counts.other as f64);
    }

    #[cfg(test)]
    pub(crate) fn add_transaction(
        &mut self,
        tx: ValidPoolTransaction<T::Transaction>,
        on_chain_balance: U256,
        on_chain_nonce: u64,
        on_chain_code_hash: Option<B256>,
    ) -> PoolResult<AddedTransaction<T::Transaction>> {
        let has_pending_receivers = self.pending_pool.has_live_receivers();
        self.add_transaction_with_notifier(
            tx,
            on_chain_balance,
            on_chain_nonce,
            on_chain_code_hash,
            has_pending_receivers,
        )
    }

    #[inline]
    pub(crate) fn has_pending_receivers(&self) -> bool {
        self.pending_pool.has_live_receivers()
    }

    /// Fast batch insertion path used by `PoolInner::add_transactions_with_origins` when no
    /// per-transaction event listeners are installed. Appends any promoted/discarded transactions
    /// into a single caller-owned `UpdateOutcome` buffer instead of allocating per-tx `Vec`s.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn add_transaction_into_batch_slot(
        &mut self,
        pending_tx: &mut ValidOutcomeSlot<'_, T::Transaction>,
        mut on_chain_balance: U256,
        mut on_chain_nonce: u64,
        on_chain_code_hash: Option<B256>,
        is_new_sender: bool,
        has_pending_receivers: bool,
        batch_outcome: &mut UpdateOutcome<T::Transaction>,
        replaced_blobs: &mut Vec<B256>,
        sidecar_out: &mut Option<PooledBlobSidecar>,
    ) -> PoolResult<(AddedTransactionOutcome, BatchAddedTx<T::Transaction>)> {
        let insert_res = {
            let by_hash = &mut self.all_transactions.by_hash;
            let inner = &mut self.all_transactions.inner;
            let tx_hash = *pending_tx.hash();
            let hash_entry = match by_hash.entry(tx_hash) {
                AlloyEntry::Occupied(_) => {
                    return Err(PoolError::new(tx_hash, PoolErrorKind::AlreadyImported))
                }
                AlloyEntry::Vacant(entry) => entry,
            };

            let check_tracked_nonce = !is_new_sender &&
                self.config.enforce_tracked_nonce &&
                pending_tx.tx_ref().requires_nonce_check();
            let needs_auth_check = pending_tx.authority_ids().is_some() ||
                (on_chain_code_hash.is_some() && on_chain_code_hash != Some(KECCAK_EMPTY)) ||
                (!is_new_sender && !inner.auths.is_empty());

            let fold_tracked_nonce = if needs_auth_check {
                if check_tracked_nonce &&
                    let Some(info) = inner.sender_info(&pending_tx.sender_id()) &&
                    info.state_nonce > on_chain_nonce
                {
                    if pending_tx.nonce() < info.state_nonce {
                        return Err(PoolError::new(
                            tx_hash,
                            InvalidPoolTransactionError::Consensus(
                                InvalidTransactionError::NonceNotConsistent {
                                    tx: pending_tx.nonce(),
                                    state: info.state_nonce,
                                },
                            ),
                        ))
                    }
                    on_chain_nonce = info.state_nonce;
                    on_chain_balance = info.balance;
                }
                Self::validate_auth_parts(
                    &self.pending_pool,
                    &inner.by_sender,
                    &inner.auths,
                    &self.config,
                    pending_tx.tx_ref(),
                    pending_tx.transaction_id(),
                    pending_tx.authority_ids(),
                    on_chain_nonce,
                    on_chain_code_hash,
                    is_new_sender,
                )?;
                false
            } else {
                check_tracked_nonce
            };

            match inner.insert_tx_slot(
                pending_tx,
                &mut on_chain_balance,
                on_chain_nonce,
                InsertSlotOptions {
                    update_sender_info: true,
                    check_tracked_nonce: fold_tracked_nonce,
                    track_rejected_sender: self.config.enforce_tracked_nonce,
                },
                sidecar_out,
            ) {
                Ok(ok) => {
                    hash_entry.insert(Arc::clone(&ok.transaction));
                    if let Some((replaced, _)) = &ok.replaced_tx {
                        by_hash.remove(replaced.hash());
                    }
                    Ok(ok)
                }
                Err(err) => Err(err),
            }
        };

        match insert_res {
            Ok(InsertSlotOk { transaction, move_to, replaced_tx, has_updates, state }) => {
                let replaced_info = replaced_tx.as_ref().map(|(tx, subpool)| (*tx.id(), *subpool));
                if let Some((replaced, _)) = &replaced_tx &&
                    replaced.is_eip4844()
                {
                    replaced_blobs.push(*replaced.transaction.hash());
                }
                let promoted_start = batch_outcome.promoted.len() as u32;
                if has_updates {
                    let mut updates =
                        std::mem::take(&mut self.all_transactions.inner.update_buffer);
                    let new_nonce = transaction.id().nonce;
                    let split = updates.partition_point(|u| u.id.nonce < new_nonce);
                    let sender = transaction.id().sender;
                    let is_gap_fill_pending = split == 0 &&
                        replaced_info.is_none() &&
                        move_to.is_pending() &&
                        updates.iter().all(|u| {
                            u.id.sender == sender &&
                                u.current == SubPool::Queued &&
                                matches!(u.destination, Destination::Pool(SubPool::Pending))
                        });
                    if is_gap_fill_pending {
                        let mut nonces = SmallVec::<[u64; 8]>::new();
                        let mut moved =
                            SmallVec::<[Arc<ValidPoolTransaction<T::Transaction>>; 8]>::new();
                        for u in &updates {
                            nonces.push(u.id.nonce);
                        }
                        self.queued_pool.remove_sender_nonces(sender, &nonces, &mut moved);
                        self.pending_pool.add_tx_and_promoted_for_sender(
                            sender,
                            Arc::clone(&transaction),
                            &mut moved,
                            self.all_transactions.pending_fees.base_fee,
                            has_pending_receivers,
                            &mut batch_outcome.promoted,
                        );
                    } else {
                        self.process_updates_slice(&updates[..split], batch_outcome);
                        self.add_new_transaction_with_notifier(
                            Arc::clone(&transaction),
                            replaced_info,
                            move_to,
                            has_pending_receivers,
                        );
                        self.process_updates_slice(&updates[split..], batch_outcome);
                    }
                    updates.clear();
                    self.all_transactions.inner.update_buffer = updates;
                } else {
                    self.add_new_transaction_with_notifier(
                        Arc::clone(&transaction),
                        replaced_info,
                        move_to,
                        has_pending_receivers,
                    );
                }
                let promoted_len = batch_outcome.promoted.len() as u32 - promoted_start;
                self.metrics.inserted_transactions.increment(1);

                let hash = *transaction.hash();
                let tx_state = if move_to.is_pending() {
                    AddedTransactionState::Pending
                } else {
                    AddedTransactionState::Queued(
                        state.determine_queued_reason(move_to).unwrap_or(QueuedReason::NonceGap),
                    )
                };
                Ok((
                    AddedTransactionOutcome { hash, state: tx_state },
                    BatchAddedTx { transaction, subpool: move_to, promoted_start, promoted_len },
                ))
            }
            Err(err) => {
                if let InsertErr::NonceNotConsistent { hash, tx, state } = err {
                    return Err(PoolError::new(
                        hash,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::NonceNotConsistent { tx, state },
                        ),
                    ))
                }
                self.metrics.invalid_transactions.increment(1);
                match err {
                    InsertErr::NonceNotConsistent { .. } => unreachable!(),
                    InsertErr::Underpriced { existing: _, hash } => {
                        Err(PoolError::new(hash, PoolErrorKind::ReplacementUnderpriced))
                    }
                    InsertErr::FeeCapBelowMinimumProtocolFeeCap { hash, fee_cap } => {
                        Err(PoolError::new(
                            hash,
                            PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(fee_cap),
                        ))
                    }
                    InsertErr::ExceededSenderTransactionsCapacity { hash, sender } => {
                        Err(PoolError::new(hash, PoolErrorKind::SpammerExceededCapacity(sender)))
                    }
                    InsertErr::TxGasLimitMoreThanAvailableBlockGas {
                        hash,
                        block_gas_limit,
                        tx_gas_limit,
                    } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::InvalidTransaction(
                            InvalidPoolTransactionError::ExceedsGasLimit(
                                tx_gas_limit,
                                block_gas_limit,
                            ),
                        ),
                    )),
                    InsertErr::BlobTxHasNonceGap { hash } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::InvalidTransaction(
                            Eip4844PoolTransactionError::Eip4844NonceGap.into(),
                        ),
                    )),
                    InsertErr::Overdraft { hash, cost } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Overdraft {
                            cost,
                            balance: on_chain_balance,
                        }),
                    )),
                    InsertErr::TxTypeConflict { hash, sender, tx_type } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::ExistingConflictingTransactionType(sender, tx_type),
                    )),
                }
            }
        }
    }

    pub(crate) fn add_transaction_with_notifier(
        &mut self,
        tx: ValidPoolTransaction<T::Transaction>,
        mut on_chain_balance: U256,
        mut on_chain_nonce: u64,
        on_chain_code_hash: Option<B256>,
        has_pending_receivers: bool,
    ) -> PoolResult<AddedTransaction<T::Transaction>> {
        let insert_res = {
            let mut tx_md = ManuallyDrop::new(tx);
            let mut pending_tx = PoolTxSlot::new(&mut tx_md);
            let mut unused_sidecar = None;
            let by_hash = &mut self.all_transactions.by_hash;
            let inner = &mut self.all_transactions.inner;
            let tx_hash = *pending_tx.hash();
            let hash_entry = match by_hash.entry(tx_hash) {
                AlloyEntry::Occupied(_) => {
                    return Err(PoolError::new(tx_hash, PoolErrorKind::AlreadyImported))
                }
                AlloyEntry::Vacant(entry) => entry,
            };

            // Validation reads state outside the pool lock, so its snapshot can predate the last
            // canonical update. Opt-in because it assumes nonces only move forward, which a reorg
            // breaks. Transactions exempt from the nonce check keep the validator's verdict.
            if self.config.enforce_tracked_nonce &&
                pending_tx.tx_ref().requires_nonce_check() &&
                let Some(info) = inner.sender_info(&pending_tx.sender_id()) &&
                info.state_nonce > on_chain_nonce
            {
                // Below the tracked nonce the transaction was validated against outdated state;
                // inserted as pending it would shadow the sender's executable transactions in the
                // payload builder.
                if pending_tx.nonce() < info.state_nonce {
                    return Err(PoolError::new(
                        tx_hash,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::NonceNotConsistent {
                                tx: pending_tx.nonce(),
                                state: info.state_nonce,
                            },
                        ),
                    ))
                }
                on_chain_nonce = info.state_nonce;
                on_chain_balance = info.balance;
            }

            Self::validate_auth_parts(
                &self.pending_pool,
                &inner.by_sender,
                &inner.auths,
                &self.config,
                pending_tx.tx_ref(),
                pending_tx.transaction_id(),
                pending_tx.authority_ids(),
                on_chain_nonce,
                on_chain_code_hash,
                false,
            )?;

            match inner.insert_tx_slot(
                &mut pending_tx,
                &mut on_chain_balance,
                on_chain_nonce,
                InsertSlotOptions {
                    update_sender_info: true,
                    check_tracked_nonce: false,
                    track_rejected_sender: self.config.enforce_tracked_nonce,
                },
                &mut unused_sidecar,
            ) {
                Ok(ok) => {
                    hash_entry.insert(Arc::clone(&ok.transaction));
                    if let Some((replaced, _)) = &ok.replaced_tx {
                        by_hash.remove(replaced.hash());
                    }
                    Ok(ok)
                }
                Err(err) => Err(err),
            }
        };

        match insert_res {
            Ok(InsertSlotOk { transaction, move_to, replaced_tx, has_updates, state }) => {
                // Interleave update processing and new-tx insertion so that live
                // `BestTransactions` iterators always receive transactions in nonce order.
                // Updates are already in nonce-ascending order, so we split them around
                // the new transaction's nonce:
                //  1. Promote lower-nonce txs first  (e.g. balance-unlock scenario)
                //  2. Add the new transaction
                //  3. Promote higher-nonce txs last   (e.g. gap-fill scenario)
                let replaced_info = replaced_tx.as_ref().map(|(tx, subpool)| (*tx.id(), *subpool));
                let UpdateOutcome { promoted, discarded } = if has_updates {
                    let mut updates =
                        std::mem::take(&mut self.all_transactions.inner.update_buffer);
                    let new_nonce = transaction.id().nonce;
                    let split = updates.partition_point(|u| u.id.nonce < new_nonce);
                    let mut outcome = UpdateOutcome::default();
                    self.process_updates_slice(&updates[..split], &mut outcome);
                    self.add_new_transaction_with_notifier(
                        transaction.clone(),
                        replaced_info,
                        move_to,
                        has_pending_receivers,
                    );
                    self.process_updates_slice(&updates[split..], &mut outcome);
                    updates.clear();
                    self.all_transactions.inner.update_buffer = updates;
                    outcome
                } else {
                    self.add_new_transaction_with_notifier(
                        transaction.clone(),
                        replaced_info,
                        move_to,
                        has_pending_receivers,
                    );
                    UpdateOutcome::default()
                };
                self.metrics.inserted_transactions.increment(1);

                let replaced = replaced_tx.map(|(tx, _)| tx);

                // This transaction was moved to the pending pool.
                let res = if move_to.is_pending() {
                    AddedTransaction::Pending(AddedPendingTransaction {
                        transaction,
                        promoted,
                        discarded,
                        replaced,
                    })
                } else {
                    // Determine the specific queued reason based on the transaction state
                    let queued_reason = state.determine_queued_reason(move_to);
                    AddedTransaction::Parked {
                        transaction,
                        subpool: move_to,
                        replaced,
                        queued_reason,
                        promoted,
                    }
                };

                Ok(res)
            }
            Err(err) => {
                // Update invalid transactions metric
                if let InsertErr::NonceNotConsistent { hash, tx, state } = err {
                    return Err(PoolError::new(
                        hash,
                        InvalidPoolTransactionError::Consensus(
                            InvalidTransactionError::NonceNotConsistent { tx, state },
                        ),
                    ))
                }
                self.metrics.invalid_transactions.increment(1);
                match err {
                    InsertErr::NonceNotConsistent { .. } => unreachable!(),
                    InsertErr::Underpriced { existing: _, hash } => {
                        Err(PoolError::new(hash, PoolErrorKind::ReplacementUnderpriced))
                    }
                    InsertErr::FeeCapBelowMinimumProtocolFeeCap { hash, fee_cap } => {
                        Err(PoolError::new(
                            hash,
                            PoolErrorKind::FeeCapBelowMinimumProtocolFeeCap(fee_cap),
                        ))
                    }
                    InsertErr::ExceededSenderTransactionsCapacity { hash, sender } => {
                        Err(PoolError::new(hash, PoolErrorKind::SpammerExceededCapacity(sender)))
                    }
                    InsertErr::TxGasLimitMoreThanAvailableBlockGas {
                        hash,
                        block_gas_limit,
                        tx_gas_limit,
                    } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::InvalidTransaction(
                            InvalidPoolTransactionError::ExceedsGasLimit(
                                tx_gas_limit,
                                block_gas_limit,
                            ),
                        ),
                    )),
                    InsertErr::BlobTxHasNonceGap { hash } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::InvalidTransaction(
                            Eip4844PoolTransactionError::Eip4844NonceGap.into(),
                        ),
                    )),
                    InsertErr::Overdraft { hash, cost } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Overdraft {
                            cost,
                            balance: on_chain_balance,
                        }),
                    )),
                    InsertErr::TxTypeConflict { hash, sender, tx_type } => Err(PoolError::new(
                        hash,
                        PoolErrorKind::ExistingConflictingTransactionType(sender, tx_type),
                    )),
                }
            }
        }
    }

    /// Determines if the tx sender is delegated or has a  pending delegation, and if so, ensures
    /// they have at most one configured amount of in-flight **executable** transactions (default at
    /// most one), e.g. disallow stacked and nonce-gapped transactions from the account.
    #[expect(clippy::too_many_arguments)]
    fn check_delegation_limit_parts(
        pending_pool: &PendingPool<T>,
        auths: &FxHashMap<SenderId, B256Set>,
        config: &PoolConfig,
        transaction: &T::Transaction,
        transaction_id: TransactionId,
        on_chain_nonce: u64,
        on_chain_code_hash: Option<B256>,
        is_new_sender: bool,
    ) -> Result<(), PoolError> {
        // Short circuit if the sender has neither delegation nor pending delegation.
        if (on_chain_code_hash.is_none() || on_chain_code_hash == Some(KECCAK_EMPTY)) &&
            (is_new_sender || auths.is_empty() || !auths.contains_key(&transaction_id.sender))
        {
            return Ok(())
        }

        if is_new_sender {
            let nonce_gap_distance = transaction.nonce().saturating_sub(on_chain_nonce);
            if nonce_gap_distance >= config.max_inflight_delegated_slot_limit as u64 {
                return Err(PoolError::new(
                    *transaction.hash(),
                    PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip7702(
                        Eip7702PoolTransactionError::OutOfOrderTxFromDelegated,
                    )),
                ))
            }
            return Ok(())
        }

        let mut txs_by_sender = pending_pool.iter_txs_by_sender(transaction_id.sender).peekable();

        if txs_by_sender.peek().is_none() {
            // Transaction with gapped nonce is not supported for delegated accounts
            // but transaction can arrive out of order if more slots are allowed
            // by default with a slot limit of 1 this will fail if the transaction's nonce >
            // on_chain
            let nonce_gap_distance = transaction.nonce().saturating_sub(on_chain_nonce);
            if nonce_gap_distance >= config.max_inflight_delegated_slot_limit as u64 {
                return Err(PoolError::new(
                    *transaction.hash(),
                    PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip7702(
                        Eip7702PoolTransactionError::OutOfOrderTxFromDelegated,
                    )),
                ))
            }
            return Ok(())
        }

        let mut count = 0;
        for id in txs_by_sender {
            if id == &transaction_id {
                // Transaction replacement is supported
                return Ok(())
            }
            count += 1;
        }

        if count < config.max_inflight_delegated_slot_limit {
            // account still has an available slot
            return Ok(())
        }

        Err(PoolError::new(
            *transaction.hash(),
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip7702(
                Eip7702PoolTransactionError::InflightTxLimitReached,
            )),
        ))
    }

    /// This verifies that the transaction complies with code authorization
    /// restrictions brought by EIP-7702 transaction type:
    /// 1. Any account with a deployed delegation or an in-flight authorization to deploy a
    ///    delegation will only be allowed a certain amount of transaction slots (default 1) instead
    ///    of the standard limit. This is due to the possibility of the account being sweeped by an
    ///    unrelated account.
    /// 2. In case the pool is tracking a pending / queued transaction from a specific account, at
    ///    most the configured inflight delegation slot limit of in-flight transactions is allowed;
    ///    any additional delegated transactions from that account will be rejected.
    #[expect(clippy::too_many_arguments)]
    #[cold]
    #[inline(never)]
    fn validate_auth_parts(
        pending_pool: &PendingPool<T>,
        by_sender: &SenderMap<SenderEntry<T::Transaction>>,
        auths: &FxHashMap<SenderId, B256Set>,
        config: &PoolConfig,
        transaction: &T::Transaction,
        transaction_id: TransactionId,
        authority_ids: Option<&[SenderId]>,
        on_chain_nonce: u64,
        on_chain_code_hash: Option<B256>,
        is_new_sender: bool,
    ) -> Result<(), PoolError> {
        // Ensure in-flight limit for delegated accounts or those with a pending authorization.
        Self::check_delegation_limit_parts(
            pending_pool,
            auths,
            config,
            transaction,
            transaction_id,
            on_chain_nonce,
            on_chain_code_hash,
            is_new_sender,
        )?;

        if let Some(authority_list) = authority_ids {
            for sender_id in authority_list {
                // Ensure authority does not exceed the configured inflight delegation slot limit.
                if by_sender
                    .get(sender_id)
                    .is_some_and(|e| e.txs.len() > config.max_inflight_delegated_slot_limit)
                {
                    return Err(PoolError::new(
                        *transaction.hash(),
                        PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip7702(
                            Eip7702PoolTransactionError::AuthorityReserved,
                        )),
                    ))
                }
            }
        }

        Ok(())
    }

    /// Maintenance task to apply a series of updates.
    ///
    /// This will move/discard the given transaction according to the `PoolUpdate`
    fn process_updates_slice(
        &mut self,
        updates: &[PoolUpdate],
        outcome: &mut UpdateOutcome<T::Transaction>,
    ) {
        if updates.is_empty() {
            return
        }
        let mut removed = 0;
        let has_pending_receivers = self.pending_pool.has_live_receivers();
        let base_fee = self.all_transactions.pending_fees.base_fee;
        if updates.len() >= 128 {
            self.pending_pool.invalidate_caches_for_bulk_update(updates.len());
        }
        let mut batch_nonces = SmallVec::<[u64; 8]>::new();
        let mut batch_txs = SmallVec::<[Arc<ValidPoolTransaction<T::Transaction>>; 8]>::new();

        let mut i = 0usize;
        while i < updates.len() {
            let first = &updates[i];
            let mut j = i + 1;
            while j < updates.len() &&
                updates[j].id.sender == first.id.sender &&
                updates[j].current == first.current &&
                match (&updates[j].destination, &first.destination) {
                    (Destination::Discard, Destination::Discard) => true,
                    (Destination::Pool(a), Destination::Pool(b)) => a == b,
                    _ => false,
                }
            {
                j += 1;
            }
            let run = &updates[i..j];
            i = j;

            if run.len() == 1 {
                let id = first.id;
                let current = first.current;
                match first.destination {
                    Destination::Discard => {
                        if let Some(tx) = self.prune_transaction_by_id(&id) {
                            outcome.discarded.push(tx);
                        }
                        removed += 1;
                    }
                    Destination::Pool(move_to) => {
                        debug_assert_ne!(&move_to, &current, "destination must be different");
                        if move_to.is_pending() {
                            if let Some(tx) = self.remove_from_subpool(current, &id) {
                                self.pending_pool.add_transaction_with_notifier(
                                    Arc::clone(&tx),
                                    base_fee,
                                    has_pending_receivers,
                                );
                                trace!(target: "txpool", hash=%tx.transaction.hash(), "Promoted transaction to pending");
                                outcome.promoted.push(tx);
                            }
                        } else {
                            self.move_transaction_no_return(current, move_to, &id);
                        }
                    }
                }
                continue
            }

            let sender = first.id.sender;
            let current = first.current;
            match first.destination {
                Destination::Discard => {
                    batch_nonces.clear();
                    batch_txs.clear();
                    for u in run {
                        batch_nonces.push(u.id.nonce);
                    }
                    self.all_transactions.remove_sender_nonces(sender, &batch_nonces);
                    self.remove_sender_nonces_from_subpool(
                        current,
                        sender,
                        &batch_nonces,
                        &mut batch_txs,
                    );
                    outcome.discarded.extend(batch_txs.drain(..));
                    removed += run.len() as u64;
                }
                Destination::Pool(move_to) => {
                    debug_assert_ne!(&move_to, &current, "destination must be different");
                    batch_nonces.clear();
                    batch_txs.clear();
                    for u in run {
                        batch_nonces.push(u.id.nonce);
                    }
                    self.remove_sender_nonces_from_subpool(
                        current,
                        sender,
                        &batch_nonces,
                        &mut batch_txs,
                    );
                    if !batch_txs.is_empty() {
                        match move_to {
                            SubPool::Pending => {
                                self.pending_pool.add_sender_transactions(
                                    sender,
                                    &mut batch_txs,
                                    base_fee,
                                    has_pending_receivers,
                                    &mut outcome.promoted,
                                );
                            }
                            SubPool::Queued => {
                                self.queued_pool.add_sender_transactions(sender, &mut batch_txs);
                            }
                            SubPool::BaseFee => {
                                self.basefee_pool.add_sender_transactions(sender, &mut batch_txs);
                            }
                            SubPool::Blob => {
                                self.blob_pool.add_sender_transactions(sender, &mut batch_txs);
                            }
                        }
                    }
                }
            }
        }

        if removed > 0 {
            self.metrics.removed_transactions.increment(removed);
        }
    }

    #[inline]
    fn remove_sender_nonces_from_subpool(
        &mut self,
        pool: SubPool,
        sender: SenderId,
        nonces: &[u64],
        out: &mut SmallVec<[Arc<ValidPoolTransaction<T::Transaction>>; 8]>,
    ) {
        match pool {
            SubPool::Queued => self.queued_pool.remove_sender_nonces(sender, nonces, out),
            SubPool::Pending => self.pending_pool.remove_sender_nonces(sender, nonces, out),
            SubPool::BaseFee => self.basefee_pool.remove_sender_nonces(sender, nonces, out),
            SubPool::Blob => self.blob_pool.remove_sender_nonces(sender, nonces, out),
        }
    }

    /// Moves a transaction from one sub pool to another without cloning the `Arc`.
    fn move_transaction_no_return(&mut self, from: SubPool, to: SubPool, id: &TransactionId) {
        if let Some(tx) = self.remove_from_subpool(from, id) {
            self.add_transaction_to_subpool(to, tx);
        }
    }

    /// Removes and returns all matching transactions from the pool.
    ///
    /// Note: this does not advance any descendants of the removed transactions and does not apply
    /// any additional updates.
    pub(crate) fn remove_transactions(
        &mut self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        if hashes.len() >= 16 {
            self.pending_pool.clear_highest_nonces_by_priority();
            self.blob_pool.clear_ordered();
            self.basefee_pool.clear_ordered();
            self.queued_pool.clear_ordered();
            if hashes.len() >= 128 {
                self.pending_pool.invalidate_caches_for_bulk_update(hashes.len());
            }
        }
        let mut txs = Vec::with_capacity(hashes.len());
        for hash in hashes {
            if let Some(tx) = self.remove_transaction_by_hash(&hash) {
                txs.push(tx);
            }
        }
        self.update_size_metrics();
        txs
    }

    /// Removes and returns all matching transactions and their descendants from the pool.
    pub(crate) fn remove_transactions_and_descendants(
        &mut self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        if hashes.len() >= 16 {
            self.pending_pool.clear_highest_nonces_by_priority();
            self.blob_pool.clear_ordered();
            self.basefee_pool.clear_ordered();
            self.queued_pool.clear_ordered();
            if hashes.len() >= 128 {
                self.pending_pool.invalidate_caches_for_bulk_update(hashes.len());
            }
        }
        let mut removed = Vec::with_capacity(hashes.len());
        let mut descendants =
            SmallVec::<[(Arc<ValidPoolTransaction<T::Transaction>>, SubPool); 4]>::new();
        for hash in hashes {
            if let Some((tx, pool)) = self
                .all_transactions
                .remove_transaction_and_descendants_by_hash(&hash, &mut descendants)
            {
                if let Some(tx) = self.remove_from_subpool(pool, tx.id()) {
                    removed.push(tx);
                }
                for (desc_tx, desc_pool) in descendants.drain(..) {
                    if let Some(desc_tx) = self.remove_from_subpool(desc_pool, desc_tx.id()) {
                        removed.push(desc_tx);
                    }
                }
            }
        }
        self.update_size_metrics();
        removed
    }

    /// Removes all transactions from the given sender.
    pub(crate) fn remove_transactions_by_sender(
        &mut self,
        sender_id: SenderId,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        let mut by_sender =
            SmallVec::<[(Arc<ValidPoolTransaction<T::Transaction>>, SubPool); 8]>::new();
        self.all_transactions.remove_transactions_by_sender(sender_id, &mut by_sender);
        if by_sender.is_empty() {
            return Vec::new()
        }
        let mut pools_mask = 0u8;
        let mut removed = Vec::with_capacity(by_sender.len());
        for (tx, pool) in by_sender {
            pools_mask |= match pool {
                SubPool::Queued => 1 << 0,
                SubPool::BaseFee => 1 << 1,
                SubPool::Blob => 1 << 2,
                SubPool::Pending => 1 << 3,
            };
            removed.push(tx);
        }
        if pools_mask & (1 << 0) != 0 {
            self.queued_pool.remove_sender(sender_id);
        }
        if pools_mask & (1 << 1) != 0 {
            self.basefee_pool.remove_sender(sender_id);
        }
        if pools_mask & (1 << 2) != 0 {
            self.blob_pool.remove_sender(sender_id);
        }
        if pools_mask & (1 << 3) != 0 {
            self.pending_pool.remove_sender(sender_id);
        }
        self.update_size_metrics();
        removed
    }

    /// Prunes and returns all matching transactions from the pool.
    ///
    /// This uses [`Self::prune_transaction_by_hash`] which does **not** park descendant
    /// transactions, so they remain in their current sub-pool and can be included in subsequent
    /// blocks.
    pub(crate) fn prune_transactions(
        &mut self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        if hashes.len() >= 16 {
            self.pending_pool.clear_highest_nonces_by_priority();
            self.blob_pool.clear_ordered();
            self.basefee_pool.clear_ordered();
            self.queued_pool.clear_ordered();
            if hashes.len() >= 128 {
                self.pending_pool.invalidate_caches_for_bulk_update(hashes.len());
            }
        }
        let mut txs = Vec::with_capacity(hashes.len());
        for hash in hashes {
            if let Some(tx) = self.prune_transaction_by_hash(&hash) {
                txs.push(tx);
            }
        }
        self.update_size_metrics();
        txs
    }

    #[cfg(test)]
    /// Remove the transaction from the __entire__ pool.
    ///
    /// This includes the total set of transaction and the subpool it currently resides in.
    fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let (tx, pool) = self.all_transactions.remove_transaction(id)?;
        self.remove_from_subpool(pool, tx.id())
    }

    /// Remove the transaction from the entire pool via its hash. This includes the total set of
    /// transactions and the subpool it currently resides in.
    ///
    /// This treats the descendants as if this transaction is discarded and removing the transaction
    /// reduces a nonce gap.
    fn remove_transaction_by_hash(
        &mut self,
        tx_hash: &B256,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let mut updates = std::mem::take(&mut self.all_transactions.update_buffer);
        let Some((tx, pool)) = self
            .all_transactions
            .remove_transaction_by_hash_and_park_descendants(tx_hash, &mut updates)
        else {
            self.all_transactions.update_buffer = updates;
            return None
        };

        if !updates.is_empty() {
            self.process_updates_slice(&updates, &mut UpdateOutcome::default());
            updates.clear();
        }
        self.all_transactions.update_buffer = updates;
        self.remove_from_subpool(pool, tx.id())
    }

    /// This removes the transaction from the pool and advances any descendant state inside the
    /// subpool.
    ///
    /// This is intended to be used when a transaction is included in a block,
    /// [`Self::on_canonical_state_change`]. So its descendants will not change from pending to
    /// parked, just like what we do in `remove_transaction_by_hash`.
    fn prune_transaction_by_hash(
        &mut self,
        tx_hash: &B256,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let (tx, pool) = self.all_transactions.remove_transaction_by_hash(tx_hash)?;
        // Pruning leaves the descendants' states untouched. If the pruned transaction was parked,
        // a remaining descendant still carries the parked-ancestor flag until the next full pass
        // over all senders re-derives it, so inserts must not start from lower-nonce states.
        let id = *tx.id();
        if !pool.is_pending() &&
            self.all_transactions.last_tx(id.sender).is_some_and(|last| last.nonce > id.nonce)
        {
            self.all_transactions.pending_fees_synced = false;
        }
        self.remove_from_subpool(pool, tx.id())
    }
    /// This removes the transaction from the pool and advances any descendant state inside the
    /// subpool.
    ///
    /// This is intended to be used when we call [`Self::process_updates`].
    fn prune_transaction_by_id(
        &mut self,
        tx_id: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let (tx, pool) = self.all_transactions.remove_transaction_by_id(tx_id)?;
        self.remove_from_subpool(pool, tx.id())
    }

    /// Removes the transaction from the given pool.
    ///
    /// Caution: this only removes the tx from the sub-pool and not from the pool itself
    fn remove_from_subpool(
        &mut self,
        pool: SubPool,
        tx: &TransactionId,
    ) -> Option<Arc<ValidPoolTransaction<T::Transaction>>> {
        let tx = match pool {
            SubPool::Queued => self.queued_pool.remove_transaction(tx),
            SubPool::Pending => self.pending_pool.remove_transaction(tx),
            SubPool::BaseFee => self.basefee_pool.remove_transaction(tx),
            SubPool::Blob => self.blob_pool.remove_transaction(tx),
        };

        if let Some(ref tx) = tx {
            // We trace here instead of in subpool structs directly, because the `ParkedPool` type
            // is generic and it would not be possible to distinguish whether a transaction is
            // being removed from the `BaseFee` pool, or the `Queued` pool.
            trace!(target: "txpool", hash=%tx.transaction.hash(), ?pool, "Removed transaction from a subpool");
        }

        tx
    }

    /// Removes _only_ the descendants of the given transaction from the __entire__ pool.
    ///
    /// All removed transactions are added to the `removed` vec.
    #[cfg(test)]
    fn remove_descendants(
        &mut self,
        tx: &TransactionId,
        removed: &mut Vec<Arc<ValidPoolTransaction<T::Transaction>>>,
    ) {
        let mut descendants =
            SmallVec::<[(Arc<ValidPoolTransaction<T::Transaction>>, SubPool); 4]>::new();
        self.all_transactions.remove_descendants_only(tx, &mut descendants);
        for (desc_tx, desc_pool) in descendants {
            if let Some(desc_tx) = self.remove_from_subpool(desc_pool, desc_tx.id()) {
                removed.push(desc_tx);
            }
        }
    }

    /// Inserts the transaction into the given sub-pool.
    fn add_transaction_to_subpool(
        &mut self,
        pool: SubPool,
        tx: Arc<ValidPoolTransaction<T::Transaction>>,
    ) {
        // We trace here instead of in structs directly, because the `ParkedPool` type is
        // generic and it would not be possible to distinguish whether a transaction is being
        // added to the `BaseFee` pool, or the `Queued` pool.
        trace!(target: "txpool", hash=%tx.transaction.hash(), ?pool, "Adding transaction to a subpool");
        match pool {
            SubPool::Queued => self.queued_pool.add_transaction(tx),
            SubPool::Pending => {
                self.pending_pool.add_transaction(tx, self.all_transactions.pending_fees.base_fee);
            }
            SubPool::BaseFee => {
                self.basefee_pool.add_transaction(tx);
            }
            SubPool::Blob => {
                self.blob_pool.add_transaction(tx);
            }
        }
    }

    /// Inserts the transaction into the given sub-pool.
    /// Optionally, removes the replacement transaction.
    fn add_new_transaction_with_notifier(
        &mut self,
        transaction: Arc<ValidPoolTransaction<T::Transaction>>,
        replaced: Option<(TransactionId, SubPool)>,
        pool: SubPool,
        has_pending_receivers: bool,
    ) {
        if let Some((replaced_id, replaced_pool)) = replaced {
            if replaced_pool == pool && replaced_id == *transaction.id() {
                match pool {
                    SubPool::Pending => self.pending_pool.replace_transaction(
                        transaction,
                        self.all_transactions.pending_fees.base_fee,
                    ),
                    SubPool::Blob => self.blob_pool.replace_transaction(transaction),
                    SubPool::BaseFee => self.basefee_pool.replace_transaction(transaction),
                    SubPool::Queued => self.queued_pool.replace_transaction(transaction),
                }
                return
            }
            // Remove the replaced transaction
            self.remove_from_subpool(replaced_pool, &replaced_id);
        }

        if pool.is_pending() {
            self.pending_pool.add_transaction_with_notifier(
                transaction,
                self.all_transactions.pending_fees.base_fee,
                has_pending_receivers,
            );
        } else {
            self.add_transaction_to_subpool(pool, transaction);
        }
    }

    /// Ensures that the transactions in the sub-pools are within the given bounds.
    ///
    /// If the current size exceeds the given bounds, the worst transactions are evicted from the
    /// pool and returned.
    ///
    /// This returns all transactions that were removed from the entire pool.
    pub(crate) fn discard_worst(&mut self) -> Vec<Arc<ValidPoolTransaction<T::Transaction>>> {
        if !self.pending_pool.exceeds(&self.config.pending_limit) &&
            !self.basefee_pool.exceeds(&self.config.basefee_limit) &&
            !self.blob_pool.exceeds(&self.config.blob_limit) &&
            !self.queued_pool.exceeds(&self.config.queued_limit)
        {
            return Vec::new()
        }
        let mut removed = Vec::new();
        let mut descendants =
            SmallVec::<[(Arc<ValidPoolTransaction<T::Transaction>>, SubPool); 4]>::new();

        // Helper macro that discards the worst transactions for the pools
        macro_rules! discard_worst {
            ($this:ident, $removed:ident, $descendants:ident, [$($limit:ident => ($pool:ident, $metric:ident)),* $(,)*]) => {
                $ (
                while $this.$pool.exceeds(&$this.config.$limit)
                    {
                        trace!(
                            target: "txpool",
                            "discarding transactions from {}, limit: {:?}, curr size: {}, curr len: {}",
                            stringify!($pool),
                            $this.config.$limit,
                            $this.$pool.size(),
                            $this.$pool.len(),
                        );

                        // 1. first remove the worst transaction from the subpool
                        let removed_from_subpool = $this.$pool.truncate_pool($this.config.$limit.clone());

                        trace!(
                            target: "txpool",
                            "removed {} transactions from {}, limit: {:?}, curr size: {}, curr len: {}",
                            removed_from_subpool.len(),
                            stringify!($pool),
                            $this.config.$limit,
                            $this.$pool.size(),
                            $this.$pool.len()
                        );
                        $this.metrics.$metric.increment(removed_from_subpool.len() as u64);

                        // 2. remove all transactions from the total set
                        for tx in removed_from_subpool {
                            let id = *tx.id();
                            $this.all_transactions.remove_transaction_and_descendants(&id, &mut $descendants);

                            // keep track of removed transaction
                            removed.push(tx);

                            // 3. remove all its descendants from the entire pool
                            for (desc_tx, desc_pool) in $descendants.drain(..) {
                                if let Some(desc_tx) = $this.remove_from_subpool(desc_pool, desc_tx.id()) {
                                    $removed.push(desc_tx);
                                }
                            }
                        }
                    }

                )*
            };
        }

        discard_worst!(
            self, removed, descendants, [
                pending_limit => (pending_pool, pending_transactions_evicted),
                basefee_limit => (basefee_pool, basefee_transactions_evicted),
                blob_limit    => (blob_pool, blob_transactions_evicted),
                queued_limit  => (queued_pool, queued_transactions_evicted),
            ]
        );

        removed
    }

    /// Number of transactions in the entire pool
    pub(crate) fn len(&self) -> usize {
        self.all_transactions.len()
    }

    /// Pre-reserves hash table capacity for an incoming batch of transactions.
    #[inline]
    pub(crate) fn reserve_for_batch(&mut self, additional: usize) {
        let max_txs = self
            .config
            .pending_limit
            .max_txs
            .saturating_add(self.config.basefee_limit.max_txs)
            .saturating_add(self.config.queued_limit.max_txs)
            .saturating_add(self.config.blob_limit.max_txs);
        let room = max_txs.saturating_sub(self.all_transactions.len);
        let hash_add = additional.min(room.saturating_add(additional.min(128)));
        if hash_add > 0 {
            self.all_transactions.by_hash.reserve(hash_add);
        }
        let sender_add = (additional / 2).min(room);
        if sender_add > 0 {
            self.all_transactions.inner.by_sender.reserve_direct(sender_add);
            self.pending_pool.reserve_senders(sender_add);
        }
    }

    /// Whether the pool is empty
    pub(crate) fn is_empty(&self) -> bool {
        self.all_transactions.is_empty()
    }

    /// Asserts all invariants of the  pool's:
    ///
    ///  - All maps are bijections (`by_id`, `by_hash`)
    ///  - Total size is equal to the sum of all sub-pools
    ///
    /// # Panics
    /// if any invariant is violated
    #[cfg(any(test, feature = "test-utils"))]
    pub fn assert_invariants(&self) {
        let size = self.size();
        let actual = size.basefee + size.pending + size.queued + size.blob;
        assert_eq!(
            size.total, actual,
            "total size must be equal to the sum of all sub-pools, basefee:{}, pending:{}, queued:{}, blob:{}",
            size.basefee, size.pending, size.queued, size.blob
        );
        self.all_transactions.assert_invariants();
        self.pending_pool.assert_invariants();
        self.basefee_pool.assert_invariants();
        self.queued_pool.assert_invariants();
        self.blob_pool.assert_invariants();
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl TxPool<crate::test_utils::MockOrdering> {
    /// Creates a mock instance for testing.
    pub fn mock() -> Self {
        Self::new(crate::test_utils::MockOrdering::default(), PoolConfig::default())
    }
}

#[cfg(test)]
impl<T: TransactionOrdering> Drop for TxPool<T> {
    fn drop(&mut self) {
        self.assert_invariants();
    }
}

impl<T: TransactionOrdering> TxPool<T> {
    /// Pending subpool
    pub const fn pending(&self) -> &PendingPool<T> {
        &self.pending_pool
    }

    /// Base fee subpool
    pub const fn base_fee(&self) -> &ParkedPool<BasefeeOrd<T::Transaction>> {
        &self.basefee_pool
    }

    /// Queued sub pool
    pub const fn queued(&self) -> &ParkedPool<QueuedOrd<T::Transaction>> {
        &self.queued_pool
    }
}

impl<T: TransactionOrdering> fmt::Debug for TxPool<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TxPool").field("config", &self.config).finish_non_exhaustive()
    }
}

/// Minimum number of live senders before the changed-sender ratio can trigger a full update.
///
/// Account-update benchmarks put the paths near parity at 500 senders and favor a full traversal
/// from 1,000 senders at the ratio below.
const FULL_UPDATE_MIN_SENDERS: usize = 1_000;

/// Run a full update when at least one in this many live senders changed.
const FULL_UPDATE_SENDER_RATIO: usize = 4;

/// Threshold above which a sender's transactions spill from inline `SmallVec` storage to a
/// `BTreeMap` so insertion and removal remain `O(log n)` for accounts with many transactions.
const SENDER_TXS_TREE_THRESHOLD: usize = 64;
/// Maximum number of per-sender `Vec` buffers retained in `AllTxInner::vec_pool` for reuse.
const MAX_RECYCLED_SENDER_VECS: usize = 2048;

#[inline]
fn take_sender_vec<T: PoolTransaction>(
    pool: &mut Vec<Vec<PoolInternalTransaction<T>>>,
    min_cap: usize,
) -> Vec<PoolInternalTransaction<T>> {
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
fn recycle_sender_vec<T: PoolTransaction>(
    pool: &mut Vec<Vec<PoolInternalTransaction<T>>>,
    mut v: Vec<PoolInternalTransaction<T>>,
) {
    let cap = v.capacity();
    if cap > 0 && cap <= SENDER_TXS_TREE_THRESHOLD && pool.len() < MAX_RECYCLED_SENDER_VECS {
        v.clear();
        pool.push(v);
    }
}

/// Transactions for a single sender, sorted by ascending nonce.
#[derive(Debug)]
pub(crate) enum SenderTxs<T: PoolTransaction> {
    /// Single transaction stored inline with zero heap allocation.
    Single(PoolInternalTransaction<T>),
    /// Contiguous sorted storage for 2..=[`SENDER_TXS_TREE_THRESHOLD`] transactions (recycled via
    /// `AllTxInner::vec_pool`).
    Multi(Vec<PoolInternalTransaction<T>>),
    /// Tree storage for senders with many transactions (e.g. local accounts).
    Tree(BTreeMap<u64, PoolInternalTransaction<T>>),
}

impl<T: PoolTransaction> Default for SenderTxs<T> {
    fn default() -> Self {
        Self::Multi(Vec::new())
    }
}

impl<T: PoolTransaction> SenderTxs<T> {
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
    fn first(&self) -> Option<&PoolInternalTransaction<T>> {
        match self {
            Self::Single(tx) => Some(tx),
            Self::Multi(txs) => txs.first(),
            Self::Tree(map) => map.values().next(),
        }
    }

    #[inline]
    fn last(&self) -> Option<&PoolInternalTransaction<T>> {
        match self {
            Self::Single(tx) => Some(tx),
            Self::Multi(txs) => txs.last(),
            Self::Tree(map) => map.values().next_back(),
        }
    }

    #[inline]
    const fn as_mut_slice(&mut self) -> Option<&mut [PoolInternalTransaction<T>]> {
        match self {
            Self::Single(tx) => Some(std::slice::from_mut(tx)),
            Self::Multi(txs) => Some(txs.as_mut_slice()),
            Self::Tree(_) => None,
        }
    }

    /// Finds the index of `nonce` in an inline sorted slice using O(1) end checks before binary
    /// search.
    #[inline]
    fn find_inline(txs: &[PoolInternalTransaction<T>], nonce: u64) -> Result<usize, usize> {
        let len = txs.len();
        if len == 0 {
            return Err(0)
        }
        let last_nonce = txs[len - 1].nonce;
        match nonce.cmp(&last_nonce) {
            Ordering::Greater => return Err(len),
            Ordering::Equal => return Ok(len - 1),
            Ordering::Less => {}
        }
        let first_nonce = txs[0].nonce;
        match nonce.cmp(&first_nonce) {
            Ordering::Less => return Err(0),
            Ordering::Equal => return Ok(0),
            Ordering::Greater => {}
        }
        txs.binary_search_by_key(&nonce, |tx| tx.nonce)
    }

    #[inline]
    fn contains_nonce(&self, nonce: u64) -> bool {
        match self {
            Self::Single(tx) => tx.nonce == nonce,
            Self::Multi(txs) => Self::find_inline(txs, nonce).is_ok(),
            Self::Tree(map) => map.contains_key(&nonce),
        }
    }

    #[inline]
    fn get(&self, nonce: u64) -> Option<&PoolInternalTransaction<T>> {
        match self {
            Self::Single(tx) => (tx.nonce == nonce).then_some(tx),
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|idx| &txs[idx]),
            Self::Tree(map) => map.get(&nonce),
        }
    }

    #[inline]
    fn get_mut(&mut self, nonce: u64) -> Option<&mut PoolInternalTransaction<T>> {
        match self {
            Self::Single(tx) => (tx.nonce == nonce).then_some(tx),
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|idx| &mut txs[idx]),
            Self::Tree(map) => map.get_mut(&nonce),
        }
    }

    #[inline]
    fn remove(&mut self, nonce: u64) -> Option<PoolInternalTransaction<T>> {
        match self {
            Self::Single(tx) => {
                if tx.nonce == nonce &&
                    let Self::Single(removed) = std::mem::replace(self, Self::Multi(Vec::new()))
                {
                    return Some(removed)
                }
                None
            }
            Self::Multi(txs) => Self::find_inline(txs, nonce).ok().map(|idx| txs.remove(idx)),
            Self::Tree(map) => map.remove(&nonce),
        }
    }

    fn iter(&self) -> SenderTxsIter<'_, T> {
        match self {
            Self::Single(tx) => SenderTxsIter::Inline(std::slice::from_ref(tx).iter()),
            Self::Multi(txs) => SenderTxsIter::Inline(txs.iter()),
            Self::Tree(map) => SenderTxsIter::Tree(map.range(..)),
        }
    }

    fn iter_mut(&mut self) -> SenderTxsIterMut<'_, T> {
        match self {
            Self::Single(tx) => SenderTxsIterMut::Inline(std::slice::from_mut(tx).iter_mut()),
            Self::Multi(txs) => SenderTxsIterMut::Inline(txs.iter_mut()),
            Self::Tree(map) => SenderTxsIterMut::Tree(map.range_mut(..)),
        }
    }

    fn range_from(&self, start_nonce: u64) -> SenderTxsIter<'_, T> {
        match self {
            Self::Single(tx) => {
                if tx.nonce >= start_nonce {
                    SenderTxsIter::Inline(std::slice::from_ref(tx).iter())
                } else {
                    SenderTxsIter::Empty
                }
            }
            Self::Multi(txs) => {
                let start = match Self::find_inline(txs, start_nonce) {
                    Ok(idx) | Err(idx) => idx,
                };
                SenderTxsIter::Inline(txs[start..].iter())
            }
            Self::Tree(map) => SenderTxsIter::Tree(map.range(start_nonce..)),
        }
    }

    #[cfg(test)]
    fn range_after(&self, nonce: u64) -> SenderTxsIter<'_, T> {
        match self {
            Self::Single(tx) => {
                if tx.nonce > nonce {
                    SenderTxsIter::Inline(std::slice::from_ref(tx).iter())
                } else {
                    SenderTxsIter::Empty
                }
            }
            Self::Multi(txs) => {
                let start = match Self::find_inline(txs, nonce) {
                    Ok(idx) => idx + 1,
                    Err(idx) => idx,
                };
                SenderTxsIter::Inline(txs[start..].iter())
            }
            Self::Tree(map) => SenderTxsIter::Tree(map.range((Excluded(nonce), Unbounded))),
        }
    }

    fn range_from_mut(&mut self, start_nonce: u64) -> SenderTxsIterMut<'_, T> {
        match self {
            Self::Single(tx) => {
                let slice = std::slice::from_mut(tx);
                if slice[0].nonce >= start_nonce {
                    SenderTxsIterMut::Inline(slice.iter_mut())
                } else {
                    SenderTxsIterMut::Inline([].iter_mut())
                }
            }
            Self::Multi(txs) => {
                let start = match Self::find_inline(txs, start_nonce) {
                    Ok(idx) | Err(idx) => idx,
                };
                SenderTxsIterMut::Inline(txs[start..].iter_mut())
            }
            Self::Tree(map) => SenderTxsIterMut::Tree(map.range_mut(start_nonce..)),
        }
    }

    fn range_after_mut(&mut self, nonce: u64) -> SenderTxsIterMut<'_, T> {
        match self {
            Self::Single(tx) => {
                let slice = std::slice::from_mut(tx);
                if slice[0].nonce > nonce {
                    SenderTxsIterMut::Inline(slice.iter_mut())
                } else {
                    SenderTxsIterMut::Inline([].iter_mut())
                }
            }
            Self::Multi(txs) => {
                let start = match Self::find_inline(txs, nonce) {
                    Ok(idx) => idx + 1,
                    Err(idx) => idx,
                };
                SenderTxsIterMut::Inline(txs[start..].iter_mut())
            }
            Self::Tree(map) => SenderTxsIterMut::Tree(map.range_mut((Excluded(nonce), Unbounded))),
        }
    }

    fn spill_to_tree(&mut self, vec_pool: &mut Vec<Vec<PoolInternalTransaction<T>>>) {
        if let Self::Multi(txs) = self {
            let map = txs.drain(..).map(|tx| (tx.nonce, tx)).collect();
            recycle_sender_vec(vec_pool, std::mem::take(txs));
            *self = Self::Tree(map);
        }
    }
}

enum SenderTxsIter<'a, T: PoolTransaction> {
    Empty,
    Inline(std::slice::Iter<'a, PoolInternalTransaction<T>>),
    Tree(btree_map::Range<'a, u64, PoolInternalTransaction<T>>),
}

impl<'a, T: PoolTransaction> Iterator for SenderTxsIter<'a, T> {
    type Item = &'a PoolInternalTransaction<T>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::Inline(iter) => iter.next(),
            Self::Tree(iter) => iter.next().map(|(_, tx)| tx),
        }
    }
}

enum SenderTxsIterMut<'a, T: PoolTransaction> {
    Inline(std::slice::IterMut<'a, PoolInternalTransaction<T>>),
    Tree(btree_map::RangeMut<'a, u64, PoolInternalTransaction<T>>),
}

impl<'a, T: PoolTransaction> Iterator for SenderTxsIterMut<'a, T> {
    type Item = &'a mut PoolInternalTransaction<T>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Inline(iter) => iter.next(),
            Self::Tree(iter) => iter.next().map(|(_, tx)| tx),
        }
    }
}

/// Per-sender state stored in [`AllTransactions`].
#[derive(Debug)]
pub(crate) struct SenderEntry<T: PoolTransaction> {
    /// Known on-chain nonce and balance for the sender.
    pub(crate) info: SenderInfo,
    /// Whether `info` has been initialized.
    has_info: bool,
    /// Whether all transactions currently in `txs` have been evaluated against `info`.
    info_synced: bool,
    /// All pooled transactions of this sender, sorted by ascending nonce.
    pub(crate) txs: SenderTxs<T>,
}

impl<T: PoolTransaction> SenderEntry<T> {
    #[inline]
    const fn info_ref(&self) -> Option<&SenderInfo> {
        if self.has_info {
            Some(&self.info)
        } else {
            None
        }
    }
}

impl<T: PoolTransaction> Default for SenderEntry<T> {
    fn default() -> Self {
        Self {
            info: SenderInfo::default(),
            has_info: false,
            info_synced: false,
            txs: SenderTxs::default(),
        }
    }
}

/// Lazily cached dense lists of propagatable hashes and transactions, invalidated together in O(1)
/// on mutations to propagatable transactions.
struct PropagatableCache<T: PoolTransaction> {
    hashes: Option<Vec<TxHash>>,
    txs: Option<Vec<Arc<ValidPoolTransaction<T>>>>,
}

/// Container for _all_ transaction in the pool.
///
/// This is the sole entrypoint that's guarding all sub-pools, all sub-pool actions are always
/// derived from this set. Updates returned from this type must be applied to the sub-pools.
pub(crate) struct AllTransactions<T: PoolTransaction> {
    /// _All_ transactions identified by their hash.
    by_hash: B256Map<Arc<ValidPoolTransaction<T>>>,
    /// All remaining pool state, kept in an inner struct so callers can hold a `by_hash`
    /// `VacantEntry` while mutating the rest with zero stack-pointer copying or indirection.
    inner: AllTxInner<T>,
}

/// All fields of [`AllTransactions`] other than `by_hash`.
pub(crate) struct AllTxInner<T: PoolTransaction> {
    /// Minimum base fee required by the protocol.
    ///
    /// Transactions with a lower base fee will never be included by the chain
    minimal_protocol_basefee: u64,
    /// The max gas limit of the block
    block_gas_limit: u64,
    /// Max number of executable transaction slots guaranteed per account
    max_account_slots: usize,
    /// Number of transactions currently in `by_hash` with `propagate == true`.
    propagatable_len: usize,
    /// Lazily cached dense lists of propagatable hashes and transactions, invalidated in O(1) on
    /// mutations to propagatable transactions.
    propagatable_hashes: RwLock<Option<PropagatableCache<T>>>,
    /// _All_ transactions grouped by sender alongside each sender's tracked account info.
    by_sender: SenderMap<SenderEntry<T>>,
    /// Tracked [`SenderInfo`] for senders with no live transactions in `by_sender` (only populated
    /// when `enforce_tracked_nonce` retains account info after discards or explicit
    /// `set_sender_info` calls). Keeping this out of `by_sender` avoids empty entries in full
    /// scans.
    tracked_sender_info: FxHashMap<SenderId, SenderInfo>,
    /// Total number of transactions in the pool.
    len: usize,
    /// Number of senders with at least one transaction in `by_sender`.
    live_senders: usize,
    /// The current block number the pool keeps track of.
    last_seen_block_number: u64,
    /// The current block hash the pool keeps track of.
    last_seen_block_hash: B256,
    /// Expected blob and base fee for the pending block.
    pending_fees: PendingFees,
    /// Snapshot of [`Self::pending_fees`] recorded after the most recent all-transactions pass in
    /// [`Self::update`].
    ///
    /// The all-transactions pass calls [`Self::update_txs`] over every entry in [`Self::txs`].
    /// This field is initialized to the default fees because an empty pool trivially reflects
    /// them. It is not necessarily the immediately preceding fee value: partial sender updates
    /// and fee changes do not modify it.
    last_full_update_fees: PendingFees,
    /// Whether all transactions currently in the pool have fee bits synchronized with
    /// `pending_fees`.
    pending_fees_synced: bool,
    /// Whether the most recent full fee-sync pass visited every non-queued transaction in
    /// `by_sender` and observed no fee-eligible transactions remaining in `blob_pool`.
    /// Only when `true` can `apply_fee_updates` skip subpool fee scans without missing
    /// transactions behind pruned/stale nonce gaps or parked blobs eligible for re-check.
    all_non_queued_synced: bool,
    /// Configured price bump settings for replacements
    price_bumps: PriceBumpConfig,
    /// How to handle [`TransactionOrigin::Local`](crate::TransactionOrigin) transactions.
    local_transactions_config: LocalTransactionConfig,
    /// All accounts with a pooled authorization
    auths: FxHashMap<SenderId, B256Set>,
    /// Number of transactions in the pool by transaction type, tracked incrementally so metrics
    /// updates don't require iterating the entire pool.
    tx_type_counts: TxTypeCounts,
    /// Scratch space for sub-pool changes. Update methods take this buffer and return it to
    /// `TxPool`, which drains the updates and restores the empty buffer for reuse.
    update_buffer: Vec<PoolUpdate>,
    /// Bounded freelist of recycled per-sender `Vec` buffers to avoid malloc/free churn across
    /// evictions and block confirmations.
    vec_pool: Vec<Vec<PoolInternalTransaction<T>>>,
    /// All Transactions metrics
    metrics: AllTransactionsMetrics,
}

impl<T: PoolTransaction> Deref for AllTransactions<T> {
    type Target = AllTxInner<T>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T: PoolTransaction> DerefMut for AllTransactions<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl<T: PoolTransaction> AllTransactions<T> {
    /// Create a new instance
    fn new(config: &PoolConfig) -> Self {
        Self {
            by_hash: Default::default(),
            inner: AllTxInner {
                max_account_slots: config.max_account_slots,
                price_bumps: config.price_bumps,
                local_transactions_config: config.local_transactions_config.clone(),
                minimal_protocol_basefee: config.minimal_protocol_basefee,
                block_gas_limit: config.gas_limit,
                ..Default::default()
            },
        }
    }

    /// Returns an iterator over all _unique_ hashes in the pool
    #[expect(dead_code)]
    pub(crate) fn hashes_iter(&self) -> impl Iterator<Item = TxHash> + '_ {
        self.by_hash.keys().copied()
    }

    /// Returns an iterator over all transactions in the pool
    pub(crate) fn transactions_iter(
        &self,
    ) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> + '_ {
        self.by_hash.values()
    }

    /// Returns the number of propagatable transactions currently in the pool.
    #[inline]
    pub(crate) const fn propagatable_len(&self) -> usize {
        self.inner.propagatable_len
    }

    #[inline]
    fn invalidate_propagatable_hashes(&mut self) {
        let cache = self.propagatable_hashes.get_mut();
        if cache.is_some() {
            *cache = None;
        }
    }

    /// Appends hashes of all propagatable transactions, using the cached dense vector when warm.
    pub(crate) fn append_propagatable_hashes(&self, out: &mut Vec<TxHash>) {
        if self.propagatable_len == 0 {
            return
        }
        if let Some(cached) =
            self.propagatable_hashes.read().as_ref().and_then(|c| c.hashes.as_ref())
        {
            out.extend_from_slice(cached);
            return
        }
        let mut guard = self.propagatable_hashes.write();
        let cache = guard.get_or_insert_with(|| PropagatableCache { hashes: None, txs: None });
        let cached = cache.hashes.get_or_insert_with(|| {
            let mut hashes = Vec::with_capacity(self.propagatable_len);
            if self.propagatable_len == self.len {
                for hash in self.by_hash.keys() {
                    hashes.push(*hash);
                }
            } else {
                for (hash, tx) in &self.by_hash {
                    if tx.propagate {
                        hashes.push(*hash);
                    }
                }
            }
            hashes
        });
        out.extend_from_slice(cached);
    }

    /// Returns up to `max` hashes of propagatable transactions.
    pub(crate) fn propagatable_hashes_max(&self, max: usize) -> Vec<TxHash> {
        if self.propagatable_len == 0 || max == 0 {
            return Vec::new()
        }
        if let Some(cached) =
            self.propagatable_hashes.read().as_ref().and_then(|c| c.hashes.as_ref())
        {
            return cached[..max.min(cached.len())].to_vec()
        }
        if max >= self.propagatable_len {
            let mut out = Vec::with_capacity(self.propagatable_len);
            self.append_propagatable_hashes(&mut out);
            return out
        }
        let mut out = Vec::with_capacity(max);
        if self.propagatable_len == self.len {
            for hash in self.by_hash.keys().take(max) {
                out.push(*hash);
            }
        } else {
            for (hash, tx) in &self.by_hash {
                if tx.propagate {
                    out.push(*hash);
                    if out.len() == max {
                        break
                    }
                }
            }
        }
        out
    }

    /// Returns up to `max` propagatable transactions.
    pub(crate) fn pooled_transactions_max(&self, max: usize) -> Vec<Arc<ValidPoolTransaction<T>>> {
        if self.propagatable_len == 0 || max == 0 {
            return Vec::new()
        }
        let take = max.min(self.propagatable_len);
        if let Some(cached) = self.propagatable_hashes.read().as_ref().and_then(|c| c.txs.as_ref()) &&
            cached.len() >= take
        {
            return cached[..take].to_vec()
        }
        let mut guard = self.propagatable_hashes.write();
        let cache = guard.get_or_insert_with(|| PropagatableCache { hashes: None, txs: None });
        let needs_build = cache.txs.as_ref().is_none_or(|c| c.len() < take);
        if needs_build {
            let mut built = Vec::with_capacity(take);
            if self.propagatable_len == self.len {
                for tx in self.by_hash.values().take(take) {
                    built.push(Arc::clone(tx));
                }
            } else {
                for tx in self.by_hash.values() {
                    if tx.propagate {
                        built.push(Arc::clone(tx));
                        if built.len() == take {
                            break
                        }
                    }
                }
            }
            cache.txs = Some(built);
        }
        cache.txs.as_ref().unwrap()[..take].to_vec()
    }

    /// Returns if the transaction for the given hash is already included in this pool
    pub(crate) fn contains(&self, tx_hash: &TxHash) -> bool {
        self.by_hash.contains_key(tx_hash)
    }

    /// Returns the internal transaction with additional metadata
    pub(crate) fn get(&self, id: &TransactionId) -> Option<&PoolInternalTransaction<T>> {
        self.by_sender.get(&id.sender)?.txs.get(id.nonce)
    }

    /// Returns a mutable reference to the internal transaction with additional metadata.
    pub(crate) fn get_mut(
        &mut self,
        id: &TransactionId,
    ) -> Option<&mut PoolInternalTransaction<T>> {
        self.by_sender.get_mut(&id.sender)?.txs.get_mut(id.nonce)
    }

    /// Returns the highest-nonce transaction for the given sender in O(1).
    pub(crate) fn last_tx(&self, sender: SenderId) -> Option<&PoolInternalTransaction<T>> {
        self.by_sender.get(&sender)?.txs.last()
    }

    /// Returns the tracked [`SenderInfo`] for the given sender, if any.
    pub(crate) fn sender_info(&self, sender: &SenderId) -> Option<&SenderInfo> {
        self.by_sender
            .get(sender)
            .and_then(SenderEntry::info_ref)
            .or_else(|| self.tracked_sender_info.get(sender))
    }

    /// Sets the tracked [`SenderInfo`] for the given sender without changing its transactions.
    pub(crate) fn set_sender_info(&mut self, sender: SenderId, info: SenderInfo) {
        if let Some(entry) = self.by_sender.get_mut(&sender) {
            entry.info = info;
            entry.has_info = true;
            entry.info_synced = false;
            self.tracked_sender_info.remove(&sender);
        } else {
            self.tracked_sender_info.insert(sender, info);
        }
    }

    /// Updates the block specific info
    fn set_block_info(&mut self, block_info: BlockInfo) {
        let BlockInfo {
            block_gas_limit,
            last_seen_block_hash,
            last_seen_block_number,
            pending_basefee,
            pending_blob_fee,
        } = block_info;
        self.last_seen_block_number = last_seen_block_number;
        self.last_seen_block_hash = last_seen_block_hash;

        if self.pending_fees.base_fee != pending_basefee {
            self.pending_fees_synced = false;
            self.all_non_queued_synced = false;
        }
        self.pending_fees.base_fee = pending_basefee;
        self.metrics.base_fee.set(pending_basefee as f64);

        self.block_gas_limit = block_gas_limit;

        if let Some(pending_blob_fee) = pending_blob_fee {
            if self.pending_fees.blob_fee != pending_blob_fee {
                self.pending_fees_synced = false;
                self.all_non_queued_synced = false;
            }
            self.pending_fees.blob_fee = pending_blob_fee;
            self.metrics.blob_base_fee.set(pending_blob_fee as f64);
        }
    }

    /// Updates the size metrics
    pub(crate) fn update_size_metrics(&self) {
        self.metrics.all_transactions_by_hash.set(self.by_hash.len() as f64);
        self.metrics.all_transactions_by_id.set(self.len as f64);
    }

    #[cfg(test)]
    /// Rechecks all transactions in the pool against the changes.
    ///
    /// Possible changes are:
    ///
    /// For all transactions:
    ///   - decreased basefee: promotes from `basefee` to `pending` sub-pool.
    ///   - increased basefee: demotes from `pending` to `basefee` sub-pool.
    ///
    /// Individually:
    ///   - decreased sender allowance: demote from (`basefee`|`pending`) to `queued`.
    ///   - increased sender allowance: promote from `queued` to
    ///       - `pending` if basefee condition is met.
    ///       - `basefee` if basefee condition is _not_ met.
    ///
    /// Additionally, this will also update the `cumulative_gas_used` for transactions of a sender
    /// that got transaction included in the block.
    pub(crate) fn update(
        &mut self,
        changed_accounts: &FxHashMap<SenderId, SenderInfo>,
    ) -> Vec<PoolUpdate> {
        let mut updates = std::mem::take(&mut self.update_buffer);
        let pending_fees = self.pending_fees;
        let fees_changed = self.last_full_update_fees != self.pending_fees ||
            self.should_update_all_senders(changed_accounts.len());
        if fees_changed {
            let has_changed = !changed_accounts.is_empty();
            let mut all_synced = true;
            for (sender_id, entry) in &mut self.by_sender {
                if entry.txs.is_empty() {
                    continue
                }
                let changed = if has_changed { changed_accounts.get(sender_id) } else { None };
                all_synced &= Self::update_sender_txs(
                    *sender_id,
                    pending_fees,
                    changed,
                    &mut updates,
                    &mut entry.txs,
                );
                if changed.is_some() {
                    entry.info_synced = false;
                }
            }
            if updates.len() > 1 {
                updates.sort_unstable_by_key(|u| u.id);
            }
            self.last_full_update_fees = self.pending_fees;
            self.pending_fees_synced = true;
            self.all_non_queued_synced = all_synced;
        } else {
            for (sender, info) in changed_accounts {
                if let Some(entry) = self.by_sender.get_mut(sender) &&
                    !entry.txs.is_empty()
                {
                    Self::update_sender_txs(
                        *sender,
                        pending_fees,
                        Some(info),
                        &mut updates,
                        &mut entry.txs,
                    );
                    entry.info_synced = false;
                }
            }
        }
        updates
    }

    /// Internal update helper that can also persist `changed_accounts` into `by_sender` in the
    /// same pass.
    fn update_inner(
        &mut self,
        changed_accounts: &ChangedSenders,
        update_sender_info: bool,
    ) -> Vec<PoolUpdate> {
        let mut updates = std::mem::take(&mut self.update_buffer);
        let pending_fees = self.pending_fees;

        let fees_changed = self.last_full_update_fees != self.pending_fees ||
            self.should_update_all_senders(changed_accounts.len());

        if fees_changed {
            let mut all_synced = true;
            let visited_sorted = match changed_accounts {
                ChangedSenders::Empty => self.by_sender.for_each_sorted_mut(|sender_id, entry| {
                    if entry.txs.is_empty() {
                        return
                    }
                    all_synced &= Self::update_sender_txs(
                        sender_id,
                        pending_fees,
                        None,
                        &mut updates,
                        &mut entry.txs,
                    );
                }),
                ChangedSenders::Small(small) => {
                    let mut mask = 0u64;
                    for (s, _) in small {
                        mask |= 1u64 << ((s.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) & 63);
                    }
                    self.by_sender.for_each_sorted_mut(|sender_id, entry| {
                        if entry.txs.is_empty() {
                            return
                        }
                        let bit = (sender_id.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) & 63;
                        let changed = if mask & (1u64 << bit) != 0 {
                            small.iter().find(|(k, _)| *k == sender_id).map(|(_, v)| v)
                        } else {
                            None
                        };
                        all_synced &= Self::update_sender_txs(
                            sender_id,
                            pending_fees,
                            changed,
                            &mut updates,
                            &mut entry.txs,
                        );
                        if update_sender_info && let Some(info) = changed {
                            entry.info = info.clone();
                            entry.has_info = true;
                            entry.info_synced = true;
                        } else if changed.is_some() {
                            entry.info_synced = false;
                        }
                    })
                }
                ChangedSenders::Map(map) => {
                    // 2048-bit Bloom filter avoids probing `map` for the ~90%+ unchanged senders.
                    let mut bloom = [0u64; 32];
                    for s in map.keys() {
                        let bit = (s.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 53) as usize;
                        bloom[bit >> 6] |= 1u64 << (bit & 63);
                    }
                    self.by_sender.for_each_sorted_mut(|sender_id, entry| {
                        if entry.txs.is_empty() {
                            return
                        }
                        let bit =
                            (sender_id.raw().wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 53) as usize;
                        let changed = if bloom[bit >> 6] & (1u64 << (bit & 63)) != 0 {
                            map.get(&sender_id)
                        } else {
                            None
                        };
                        all_synced &= Self::update_sender_txs(
                            sender_id,
                            pending_fees,
                            changed,
                            &mut updates,
                            &mut entry.txs,
                        );
                        if update_sender_info && let Some(info) = changed {
                            entry.info = info.clone();
                            entry.has_info = true;
                            entry.info_synced = true;
                        } else if changed.is_some() {
                            entry.info_synced = false;
                        }
                    })
                }
            };
            // Restore canonical ascending TransactionId order for emitted sub-pool updates.
            if !visited_sorted && updates.len() > 1 {
                updates.sort_unstable_by_key(|u| u.id);
            }
            self.last_full_update_fees = self.pending_fees;
            self.pending_fees_synced = true;
            self.all_non_queued_synced = all_synced;
        } else {
            // Fee eligibility is unchanged, while nonce gaps, ancestors, and cumulative cost are
            // sender-local; only transactions from changed accounts can require updates.
            let mut process_one = |sender: &SenderId, info: &SenderInfo| {
                if let Some(entry) = self.by_sender.get_mut(sender) &&
                    !entry.txs.is_empty()
                {
                    Self::update_sender_txs(
                        *sender,
                        pending_fees,
                        Some(info),
                        &mut updates,
                        &mut entry.txs,
                    );
                    if update_sender_info {
                        entry.info = info.clone();
                        entry.has_info = true;
                        entry.info_synced = true;
                    } else {
                        entry.info_synced = false;
                    }
                }
            };
            match changed_accounts {
                ChangedSenders::Empty => {}
                ChangedSenders::Small(small) => {
                    for (sender, info) in small {
                        process_one(sender, info);
                    }
                }
                ChangedSenders::Map(map) => {
                    for (sender, info) in map {
                        process_one(sender, info);
                    }
                }
            }
        }

        updates
    }

    /// Returns whether one full traversal is preferable to a range lookup per changed sender.
    fn should_update_all_senders(&self, changed_sender_count: usize) -> bool {
        let pool_sender_count = self.live_senders;
        changed_sender_count >= pool_sender_count ||
            (pool_sender_count >= FULL_UPDATE_MIN_SENDERS &&
                changed_sender_count >= pool_sender_count.div_ceil(FULL_UPDATE_SENDER_RATIO))
    }

    #[inline]
    fn blob_tx_is_fee_eligible(tx: &PoolInternalTransaction<T>) -> bool {
        tx.subpool.is_blob() &&
            tx.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK | TxState::ENOUGH_BLOB_FEE_CAP_BLOCK)
    }

    #[cold]
    #[inline(never)]
    fn next_blob_fee_state(
        pending_fees: PendingFees,
        tx: &PoolInternalTransaction<T>,
        mut state: TxState,
    ) -> TxState {
        let cap = tx.blob_fee_cap_inline();
        let enough = if cap == BLOB_FEE_CAP_OVERFLOW {
            tx.transaction
                .max_fee_per_blob_gas()
                .is_none_or(|blob_fee_cap| blob_fee_cap >= pending_fees.blob_fee)
        } else {
            (cap as u128) >= pending_fees.blob_fee
        };
        if enough {
            state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
        } else {
            state.remove(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
        }
        state
    }

    #[inline]
    fn next_tx_fees_state(
        pending_fees: PendingFees,
        tx: &PoolInternalTransaction<T>,
        mut state: TxState,
    ) -> TxState {
        if tx.max_fee_per_gas_sat >= pending_fees.base_fee {
            state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
        } else {
            state.remove(TxState::ENOUGH_FEE_CAP_BLOCK);
        }
        if state.is_blob() {
            state = Self::next_blob_fee_state(pending_fees, tx, state);
        }
        state
    }

    /// Updates all transactions of a single sender in ascending nonce order.
    ///
    /// Records a [`PoolUpdate`] for every transaction whose sub-pool changed.
    ///
    /// Returns `true` if every non-queued transaction of this sender was visited and no visited
    /// transaction remains in `SubPool::Blob` while satisfying `pending_fees`.
    fn update_sender_txs(
        sender_id: SenderId,
        pending_fees: PendingFees,
        changed_info: Option<&SenderInfo>,
        updates: &mut Vec<PoolUpdate>,
        txs: &mut SenderTxs<T>,
    ) -> bool {
        let mut all_synced = true;

        // Fast path when sender account info did not change: fee eligibility and parked-ancestor
        // propagation depend only on inline `nonce`, `max_fee_per_gas_sat`, and `state` (plus
        // blob fee cap for blob txs), avoiding `Arc` dereferences and redundant `U256` math.
        if changed_info.is_none() {
            if let Some(slice) = txs.as_mut_slice() {
                let Some((first, rest)) = slice.split_first_mut() else { return true };
                if first.state.has_nonce_gap() {
                    return first.subpool.is_queued() && rest.iter().all(|tx| tx.subpool.is_queued())
                }
                // Fast read-only path for the common unchanged single-tx non-blob sender: avoids
                // dirtying the cache line when neither fee eligibility nor parked-ancestor state
                // changed.
                if rest.is_empty() && !first.state.is_blob() {
                    let old_state = first.state;
                    let mut new_state = old_state | TxState::NO_PARKED_ANCESTORS;
                    if first.max_fee_per_gas_sat >= pending_fees.base_fee {
                        new_state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
                    } else {
                        new_state.remove(TxState::ENOUGH_FEE_CAP_BLOCK);
                    }
                    if new_state != old_state {
                        first.state = new_state;
                        Self::record_subpool_update(sender_id, updates, first);
                    }
                    return true
                }
                {
                    let old_state = first.state;
                    let new_state = Self::next_tx_fees_state(
                        pending_fees,
                        first,
                        old_state | TxState::NO_PARKED_ANCESTORS,
                    );
                    if new_state != old_state {
                        first.state = new_state;
                        Self::record_subpool_update(sender_id, updates, first);
                    }
                    if Self::blob_tx_is_fee_eligible(first) {
                        all_synced = false;
                    }
                }

                let mut has_parked_ancestor = !first.state.is_pending();
                let mut next_nonce_in_line = first.nonce.saturating_add(1);
                let mut rest_iter = rest.iter_mut();
                while let Some(tx) = rest_iter.next() {
                    if tx.nonce == next_nonce_in_line {
                        let old_state = tx.state;
                        let mut new_state = old_state | TxState::NO_NONCE_GAPS;
                        next_nonce_in_line = next_nonce_in_line.saturating_add(1);
                        if has_parked_ancestor {
                            new_state.remove(TxState::NO_PARKED_ANCESTORS);
                        } else {
                            new_state.insert(TxState::NO_PARKED_ANCESTORS);
                        }
                        new_state = Self::next_tx_fees_state(pending_fees, tx, new_state);
                        if new_state != old_state {
                            tx.state = new_state;
                            Self::record_subpool_update(sender_id, updates, tx);
                        }
                        if Self::blob_tx_is_fee_eligible(tx) {
                            all_synced = false;
                        }
                        has_parked_ancestor = !new_state.is_pending();
                    } else {
                        return all_synced &&
                            tx.subpool.is_queued() &&
                            rest_iter.all(|rem| rem.subpool.is_queued())
                    }
                }
                return all_synced
            }
            let mut iter = txs.iter_mut();
            let Some(first) = iter.next() else { return true };
            if first.state.has_nonce_gap() {
                return first.subpool.is_queued() && iter.all(|tx| tx.subpool.is_queued())
            }
            first.state.insert(TxState::NO_PARKED_ANCESTORS);
            Self::update_tx_fees(pending_fees, first);
            Self::record_subpool_update(sender_id, updates, first);
            if Self::blob_tx_is_fee_eligible(first) {
                all_synced = false;
            }

            let mut has_parked_ancestor = !first.state.is_pending();
            let mut next_nonce_in_line = first.nonce.saturating_add(1);
            while let Some(tx) = iter.next() {
                if tx.nonce == next_nonce_in_line {
                    tx.state.insert(TxState::NO_NONCE_GAPS);
                } else {
                    return all_synced &&
                        tx.subpool.is_queued() &&
                        iter.all(|rem| rem.subpool.is_queued())
                }
                next_nonce_in_line = next_nonce_in_line.saturating_add(1);
                if has_parked_ancestor {
                    tx.state.remove(TxState::NO_PARKED_ANCESTORS);
                } else {
                    tx.state.insert(TxState::NO_PARKED_ANCESTORS);
                }
                Self::update_tx_fees(pending_fees, tx);
                Self::record_subpool_update(sender_id, updates, tx);
                if Self::blob_tx_is_fee_eligible(tx) {
                    all_synced = false;
                }
                has_parked_ancestor = !tx.state.is_pending();
            }
            return all_synced
        }

        if let (Some(info), Some(slice)) = (changed_info, txs.as_mut_slice()) {
            let mut start_idx = 0usize;
            while start_idx < slice.len() {
                let tx = &mut slice[start_idx];
                let nonce = tx.nonce;
                if nonce < info.state_nonce {
                    updates.push(PoolUpdate {
                        id: TransactionId::new(sender_id, nonce),
                        current: tx.subpool,
                        destination: Destination::Discard,
                    });
                    start_idx += 1;
                    continue
                }
                if nonce == info.state_nonce {
                    tx.state.insert(TxState::NO_NONCE_GAPS | TxState::NO_PARKED_ANCESTORS);
                    tx.cumulative_cost = U256::ZERO;
                    if tx.cost() > info.balance {
                        tx.state.remove(TxState::ENOUGH_BALANCE);
                    } else {
                        tx.state.insert(TxState::ENOUGH_BALANCE);
                    }
                }
                break
            }
            let Some((first, rest)) = slice[start_idx..].split_first_mut() else { return true };
            if first.state.has_nonce_gap() {
                return first.subpool.is_queued() && rest.iter().all(|tx| tx.subpool.is_queued())
            }
            first.state.insert(TxState::NO_PARKED_ANCESTORS);
            Self::update_tx_fees(pending_fees, first);
            Self::record_subpool_update(sender_id, updates, first);
            if Self::blob_tx_is_fee_eligible(first) {
                all_synced = false;
            }
            if rest.is_empty() {
                return all_synced
            }
            let mut has_parked_ancestor = !first.state.is_pending();
            let mut cumulative_cost = first.next_cumulative_cost();
            let mut next_nonce_in_line = first.nonce.saturating_add(1);
            let mut rest_iter = rest.iter_mut();
            while let Some(tx) = rest_iter.next() {
                if tx.nonce == next_nonce_in_line {
                    tx.state.insert(TxState::NO_NONCE_GAPS);
                } else {
                    return all_synced &&
                        tx.subpool.is_queued() &&
                        rest_iter.all(|rem| rem.subpool.is_queued())
                }
                next_nonce_in_line = next_nonce_in_line.saturating_add(1);
                tx.cumulative_cost = cumulative_cost;
                cumulative_cost = tx.next_cumulative_cost();
                if cumulative_cost > info.balance {
                    tx.state.remove(TxState::ENOUGH_BALANCE);
                } else {
                    tx.state.insert(TxState::ENOUGH_BALANCE);
                }
                if has_parked_ancestor {
                    tx.state.remove(TxState::NO_PARKED_ANCESTORS);
                } else {
                    tx.state.insert(TxState::NO_PARKED_ANCESTORS);
                }
                Self::update_tx_fees(pending_fees, tx);
                Self::record_subpool_update(sender_id, updates, tx);
                if Self::blob_tx_is_fee_eligible(tx) {
                    all_synced = false;
                }
                has_parked_ancestor = !tx.state.is_pending();
            }
            return all_synced
        }

        let mut iter = txs.iter_mut();

        let first = if let Some(info) = changed_info {
            let mut found = None;
            for tx in iter.by_ref() {
                let nonce = tx.nonce;
                if nonce < info.state_nonce {
                    updates.push(PoolUpdate {
                        id: TransactionId::new(sender_id, nonce),
                        current: tx.subpool,
                        destination: Destination::Discard,
                    });
                    continue
                }

                // If nonce == state_nonce, there is no ancestor and this is the next executable tx.
                if nonce == info.state_nonce {
                    tx.state.insert(TxState::NO_NONCE_GAPS | TxState::NO_PARKED_ANCESTORS);
                    tx.cumulative_cost = U256::ZERO;
                    if tx.cost() > info.balance {
                        tx.state.remove(TxState::ENOUGH_BALANCE);
                    } else {
                        tx.state.insert(TxState::ENOUGH_BALANCE);
                    }
                }
                found = Some(tx);
                break
            }
            let Some(first) = found else { return true };
            first
        } else {
            let Some(first) = iter.next() else { return true };
            first
        };

        // If there's a nonce gap, we can short-circuit because there's nothing to update yet.
        if first.state.has_nonce_gap() {
            return first.subpool.is_queued() && iter.all(|tx| tx.subpool.is_queued())
        }

        // Since this is the first transaction of the sender, it has no parked ancestors.
        first.state.insert(TxState::NO_PARKED_ANCESTORS);
        Self::update_tx_fees(pending_fees, first);
        Self::record_subpool_update(sender_id, updates, first);
        if Self::blob_tx_is_fee_eligible(first) {
            all_synced = false;
        }

        let mut has_parked_ancestor = !first.state.is_pending();
        let mut cumulative_cost = first.next_cumulative_cost();
        let mut next_nonce_in_line = first.nonce.saturating_add(1);
        let changed_balance = changed_info.map(|info| &info.balance);

        // Update all consecutive transactions of this sender.
        while let Some(tx) = iter.next() {
            if tx.nonce == next_nonce_in_line {
                tx.state.insert(TxState::NO_NONCE_GAPS);
            } else {
                return all_synced &&
                    tx.subpool.is_queued() &&
                    iter.all(|rem| rem.subpool.is_queued())
            }

            next_nonce_in_line = next_nonce_in_line.saturating_add(1);
            tx.cumulative_cost = cumulative_cost;
            cumulative_cost = tx.next_cumulative_cost();

            if let Some(changed_balance) = changed_balance {
                if &cumulative_cost > changed_balance {
                    tx.state.remove(TxState::ENOUGH_BALANCE);
                } else {
                    tx.state.insert(TxState::ENOUGH_BALANCE);
                }
            }

            if has_parked_ancestor {
                tx.state.remove(TxState::NO_PARKED_ANCESTORS);
            } else {
                tx.state.insert(TxState::NO_PARKED_ANCESTORS);
            }

            Self::update_tx_fees(pending_fees, tx);
            Self::record_subpool_update(sender_id, updates, tx);
            if Self::blob_tx_is_fee_eligible(tx) {
                all_synced = false;
            }
            has_parked_ancestor = !tx.state.is_pending();
        }
        all_synced
    }

    /// This will update the transaction's `subpool` based on its state.
    ///
    /// If the sub-pool derived from the state differs from the current pool, it will record a
    /// `PoolUpdate` for this transaction to move it to the new sub-pool.
    #[inline]
    fn record_subpool_update(
        sender_id: SenderId,
        updates: &mut Vec<PoolUpdate>,
        tx: &mut PoolInternalTransaction<T>,
    ) {
        let current_pool = tx.subpool;
        tx.subpool = tx.state.into();
        if current_pool != tx.subpool {
            updates.push(PoolUpdate {
                id: TransactionId::new(sender_id, tx.nonce),
                current: current_pool,
                destination: tx.subpool.into(),
            })
        }
    }

    /// Rechecks the transaction's dynamic fee conditions.
    #[inline]
    fn update_tx_fees(pending_fees: PendingFees, tx: &mut PoolInternalTransaction<T>) {
        if tx.max_fee_per_gas_sat >= pending_fees.base_fee {
            tx.state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
        } else {
            tx.state.remove(TxState::ENOUGH_FEE_CAP_BLOCK);
        }

        if tx.state.is_blob() {
            let cap = tx.blob_fee_cap_inline();
            let enough = if cap == BLOB_FEE_CAP_OVERFLOW {
                tx.transaction
                    .max_fee_per_blob_gas()
                    .is_none_or(|blob_fee_cap| blob_fee_cap >= pending_fees.blob_fee)
            } else {
                (cap as u128) >= pending_fees.blob_fee
            };
            if enough {
                tx.state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
            } else {
                tx.state.remove(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
            }
        }
    }

    /// Returns an iterator over all transactions for the given sender, starting with the lowest
    /// nonce
    pub(crate) fn txs_iter(
        &self,
        sender: SenderId,
    ) -> impl Iterator<Item = (&TransactionId, &PoolInternalTransaction<T>)> + '_ {
        let iter = match self.by_sender.get(&sender) {
            Some(entry) => entry.txs.iter(),
            None => SenderTxsIter::Empty,
        };
        iter.map(|tx| (tx.transaction.id(), tx))
    }

    /// Returns all transactions that _follow_ after the given id and have the same sender.
    ///
    /// NOTE: The range is _exclusive_
    #[cfg(test)]
    #[expect(dead_code)]
    pub(crate) fn descendant_txs_exclusive<'a, 'b: 'a>(
        &'a self,
        id: &'b TransactionId,
    ) -> impl Iterator<Item = (&'a TransactionId, &'a PoolInternalTransaction<T>)> + 'a {
        let iter = match self.by_sender.get(&id.sender) {
            Some(entry) => entry.txs.range_after(id.nonce),
            None => SenderTxsIter::Empty,
        };
        iter.map(|tx| (tx.transaction.id(), tx))
    }

    /// Returns all transactions that _follow_ after the given id but have the same sender.
    ///
    /// NOTE: The range is _inclusive_: if the transaction that belongs to `id` it will be the
    /// first value.
    pub(crate) fn descendant_txs_inclusive<'a, 'b: 'a>(
        &'a self,
        id: &'b TransactionId,
    ) -> impl Iterator<Item = (&'a TransactionId, &'a PoolInternalTransaction<T>)> + 'a {
        let iter = match self.by_sender.get(&id.sender) {
            Some(entry) => entry.txs.range_from(id.nonce),
            None => SenderTxsIter::Empty,
        };
        iter.map(|tx| (tx.transaction.id(), tx))
    }

    /// Removes a transaction from the set using its hash.
    pub(crate) fn remove_transaction_by_hash(
        &mut self,
        tx_hash: &B256,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, SubPool)> {
        let tx = self.by_hash.remove(tx_hash)?;
        if tx.propagate {
            self.propagatable_len -= 1;
            self.invalidate_propagatable_hashes();
        }
        let internal = self.remove_from_sender(&tx.transaction_id)?;
        Self::remove_auths_from(&mut self.auths, &internal);
        self.tx_type_counts.dec(internal.transaction.transaction.ty());
        Some((tx, internal.subpool))
    }

    /// Removes a transaction by hash and parks any higher-nonce descendants in a single
    /// `by_sender` lookup.
    pub(crate) fn remove_transaction_by_hash_and_park_descendants(
        &mut self,
        tx_hash: &B256,
        updates: &mut Vec<PoolUpdate>,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, SubPool)> {
        let tx = self.by_hash.remove(tx_hash)?;
        if tx.propagate {
            self.propagatable_len -= 1;
            self.invalidate_propagatable_hashes();
        }
        let id = tx.transaction_id;
        let SenderMapEntry::Occupied(mut entry) = self.inner.by_sender.entry(id.sender) else {
            return None
        };
        let internal = entry.get_mut().txs.remove(id.nonce)?;
        self.inner.len -= 1;
        self.inner.metrics.all_transactions_by_all_senders.decrement(1.0);
        if entry.get().txs.is_empty() {
            let removed = entry.remove();
            if let SenderTxs::Multi(v) = removed.txs {
                recycle_sender_vec(&mut self.inner.vec_pool, v);
            }
            self.inner.live_senders -= 1;
        } else if entry.get().txs.last().is_some_and(|last| last.nonce > id.nonce) {
            let sender_entry = entry.get_mut();
            sender_entry.info_synced = false;
            for desc in sender_entry.txs.range_after_mut(id.nonce) {
                let current_pool = desc.subpool;
                desc.state.remove(TxState::NO_NONCE_GAPS);
                desc.subpool = desc.state.into();
                if current_pool != desc.subpool {
                    updates.push(PoolUpdate {
                        id: *desc.transaction.id(),
                        current: current_pool,
                        destination: desc.subpool.into(),
                    });
                }
            }
        }
        Self::remove_auths_from(&mut self.auths, &internal);
        self.tx_type_counts.dec(internal.transaction.transaction.ty());
        Some((tx, internal.subpool))
    }

    /// Removes a transaction from the set using its id.
    ///
    /// This is intended for processing updates after state changes.
    pub(crate) fn remove_transaction_by_id(
        &mut self,
        tx_id: &TransactionId,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, SubPool)> {
        let internal = self.remove_from_sender(tx_id)?;
        let tx = self.by_hash.remove(internal.transaction.hash())?;
        if tx.propagate {
            self.propagatable_len -= 1;
            self.invalidate_propagatable_hashes();
        }
        Self::remove_auths_from(&mut self.auths, &internal);
        self.tx_type_counts.dec(internal.transaction.transaction.ty());
        Some((tx, internal.subpool))
    }

    /// Removes a single transaction from `by_sender`, updating `len`, `live_senders`, and metrics.
    fn remove_from_sender(&mut self, id: &TransactionId) -> Option<PoolInternalTransaction<T>> {
        let SenderMapEntry::Occupied(mut entry) = self.inner.by_sender.entry(id.sender) else {
            return None
        };
        let internal = entry.get_mut().txs.remove(id.nonce)?;
        self.inner.len -= 1;
        self.inner.metrics.all_transactions_by_all_senders.decrement(1.0);
        if entry.get().txs.is_empty() {
            let removed = entry.remove();
            if let SenderTxs::Multi(v) = removed.txs {
                recycle_sender_vec(&mut self.inner.vec_pool, v);
            }
            self.inner.live_senders -= 1;
        }
        Some(internal)
    }

    /// Removes a sorted slice of nonces belonging to `sender` from `by_sender` and `by_hash` in a
    /// single `by_sender` lookup.
    pub(crate) fn remove_sender_nonces(&mut self, sender: SenderId, nonces: &[u64]) {
        if nonces.is_empty() {
            return
        }
        let SenderMapEntry::Occupied(mut entry) = self.inner.by_sender.entry(sender) else {
            return
        };
        let mut removed_count = 0usize;
        let mut removed_prop = 0usize;
        let whole_match = match &entry.get().txs {
            SenderTxs::Single(tx) => {
                (nonces.len() == 1 && tx.nonce == nonces[0]) ||
                    nonces.binary_search(&tx.nonce).is_ok()
            }
            SenderTxs::Multi(txs) => {
                txs.len() == nonces.len() && txs.iter().zip(nonces).all(|(e, &n)| e.nonce == n)
            }
            SenderTxs::Tree(map) => {
                map.len() == nonces.len() && map.keys().zip(nonces).all(|(&k, &n)| k == n)
            }
        };
        if whole_match {
            let removed_entry = entry.remove();
            self.inner.live_senders -= 1;
            match removed_entry.txs {
                SenderTxs::Single(internal) => {
                    removed_count = 1;
                    if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) &&
                        tx.propagate
                    {
                        removed_prop += 1;
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &internal);
                    self.inner.tx_type_counts.dec(internal.transaction.transaction.ty());
                }
                SenderTxs::Multi(txs) => {
                    removed_count = txs.len();
                    for internal in &txs {
                        if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) &&
                            tx.propagate
                        {
                            removed_prop += 1;
                        }
                        Self::remove_auths_from(&mut self.inner.auths, internal);
                        self.inner.tx_type_counts.dec(internal.transaction.transaction.ty());
                    }
                    recycle_sender_vec(&mut self.inner.vec_pool, txs);
                }
                SenderTxs::Tree(map) => {
                    removed_count = map.len();
                    for internal in map.into_values() {
                        if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) &&
                            tx.propagate
                        {
                            removed_prop += 1;
                        }
                        Self::remove_auths_from(&mut self.inner.auths, &internal);
                        self.inner.tx_type_counts.dec(internal.transaction.transaction.ty());
                    }
                }
            }
        } else {
            match &mut entry.get_mut().txs {
                SenderTxs::Single(_) => {}
                SenderTxs::Multi(txs) => {
                    let tlen = txs.len();
                    let nlen = nonces.len();
                    let is_prefix =
                        nlen <= tlen && txs[..nlen].iter().zip(nonces).all(|(e, &n)| e.nonce == n);
                    if is_prefix {
                        for internal in txs.drain(..nlen) {
                            removed_count += 1;
                            if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) &&
                                tx.propagate
                            {
                                removed_prop += 1;
                            }
                            Self::remove_auths_from(&mut self.inner.auths, &internal);
                            self.inner.tx_type_counts.dec(internal.transaction.transaction.ty());
                        }
                    } else if nlen <= tlen &&
                        txs[tlen - nlen..].iter().zip(nonces).all(|(e, &n)| e.nonce == n)
                    {
                        for internal in txs.drain(tlen - nlen..) {
                            removed_count += 1;
                            if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) &&
                                tx.propagate
                            {
                                removed_prop += 1;
                            }
                            Self::remove_auths_from(&mut self.inner.auths, &internal);
                            self.inner.tx_type_counts.dec(internal.transaction.transaction.ty());
                        }
                    } else {
                        let mut ni = 0usize;
                        let mut kept = Vec::with_capacity(tlen.saturating_sub(nlen));
                        for internal in txs.drain(..) {
                            while ni < nlen && nonces[ni] < internal.nonce {
                                ni += 1;
                            }
                            if ni < nlen && nonces[ni] == internal.nonce {
                                ni += 1;
                                removed_count += 1;
                                if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) &&
                                    tx.propagate
                                {
                                    removed_prop += 1;
                                }
                                Self::remove_auths_from(&mut self.inner.auths, &internal);
                                self.inner
                                    .tx_type_counts
                                    .dec(internal.transaction.transaction.ty());
                            } else {
                                kept.push(internal);
                            }
                        }
                        *txs = kept;
                    }
                }
                SenderTxs::Tree(map) => {
                    for &nonce in nonces {
                        if let Some(internal) = map.remove(&nonce) {
                            removed_count += 1;
                            if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) &&
                                tx.propagate
                            {
                                removed_prop += 1;
                            }
                            Self::remove_auths_from(&mut self.inner.auths, &internal);
                            self.inner.tx_type_counts.dec(internal.transaction.transaction.ty());
                        }
                    }
                }
            }
            if entry.get().txs.is_empty() {
                let removed = entry.remove();
                if let SenderTxs::Multi(v) = removed.txs {
                    recycle_sender_vec(&mut self.inner.vec_pool, v);
                }
                self.inner.live_senders -= 1;
            }
        }
        if removed_count > 0 {
            self.inner.len -= removed_count;
            self.inner.metrics.all_transactions_by_all_senders.decrement(removed_count as f64);
        }
        if removed_prop > 0 {
            self.inner.propagatable_len -= removed_prop;
            self.invalidate_propagatable_hashes();
        }
    }

    #[cfg(test)]
    /// Removes a transaction from the set.
    ///
    /// This will _not_ trigger additional updates, because descendants without nonce gaps are
    /// already in the pending pool, and this transaction will be the first transaction of the
    /// sender in this pool.
    pub(crate) fn remove_transaction(
        &mut self,
        id: &TransactionId,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, SubPool)> {
        let internal = self.remove_from_sender(id)?;
        self.tx_type_counts.dec(internal.transaction.transaction.ty());

        let removed = self.by_hash.remove(internal.transaction.hash());
        let result = removed.map(|tx| {
            if tx.propagate {
                self.propagatable_len -= 1;
                self.invalidate_propagatable_hashes();
            }
            (tx, internal.subpool)
        });

        Self::remove_auths_from(&mut self.auths, &internal);

        result
    }

    /// Removes a transaction and all of its higher-nonce descendants for the same sender in a
    /// single `by_sender` lookup.
    ///
    /// Returns the removed target transaction and its subpool (if present), and appends any
    /// removed descendants (in ascending nonce order) to `descendants`.
    pub(crate) fn remove_transaction_and_descendants(
        &mut self,
        id: &TransactionId,
        descendants: &mut SmallVec<[TxInSubPool<T>; 4]>,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, SubPool)> {
        let SenderMapEntry::Occupied(mut entry) = self.inner.by_sender.entry(id.sender) else {
            return None
        };

        let removed_target = match &mut entry.get_mut().txs {
            SenderTxs::Single(tx) => {
                if tx.nonce != id.nonce {
                    return None
                }
                let SenderTxs::Single(target) = entry.remove().txs else { unreachable!() };
                self.inner.live_senders -= 1;
                self.inner.len -= 1;
                self.inner.metrics.all_transactions_by_all_senders.decrement(1.0);
                self.inner.tx_type_counts.dec(target.transaction.transaction.ty());
                Self::remove_auths_from(&mut self.inner.auths, &target);
                return self.by_hash.remove(target.transaction.hash()).map(|tx| {
                    if tx.propagate {
                        self.inner.propagatable_len -= 1;
                        self.invalidate_propagatable_hashes();
                    }
                    (tx, target.subpool)
                })
            }
            SenderTxs::Multi(txs) => {
                let idx = SenderTxs::find_inline(txs, id.nonce).ok()?;
                let mut drained = txs.drain(idx..);
                let target = drained.next()?;
                let mut count = 1usize;
                for desc in drained {
                    count += 1;
                    self.inner.tx_type_counts.dec(desc.transaction.transaction.ty());
                    if let Some(tx) = self.by_hash.remove(desc.transaction.hash()) {
                        if tx.propagate {
                            self.inner.propagatable_len -= 1;
                            let cache = self.inner.propagatable_hashes.get_mut();
                            if cache.is_some() {
                                *cache = None;
                            }
                        }
                        descendants.push((tx, desc.subpool));
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &desc);
                }
                self.inner.len -= count;
                self.inner.metrics.all_transactions_by_all_senders.decrement(count as f64);
                target
            }
            SenderTxs::Tree(map) => {
                let mut split = map.split_off(&id.nonce);
                let Some(target) = split.remove(&id.nonce) else {
                    // Target nonce not present; restore split-off entries.
                    map.append(&mut split);
                    return None
                };
                let mut count = 1usize;
                for (_, desc) in split {
                    count += 1;
                    self.inner.tx_type_counts.dec(desc.transaction.transaction.ty());
                    if let Some(tx) = self.by_hash.remove(desc.transaction.hash()) {
                        if tx.propagate {
                            self.inner.propagatable_len -= 1;
                            let cache = self.inner.propagatable_hashes.get_mut();
                            if cache.is_some() {
                                *cache = None;
                            }
                        }
                        descendants.push((tx, desc.subpool));
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &desc);
                }
                self.inner.len -= count;
                self.inner.metrics.all_transactions_by_all_senders.decrement(count as f64);
                target
            }
        };

        if entry.get().txs.is_empty() {
            let removed = entry.remove();
            if let SenderTxs::Multi(v) = removed.txs {
                recycle_sender_vec(&mut self.inner.vec_pool, v);
            }
            self.inner.live_senders -= 1;
        }

        self.inner.tx_type_counts.dec(removed_target.transaction.transaction.ty());
        Self::remove_auths_from(&mut self.inner.auths, &removed_target);
        self.by_hash.remove(removed_target.transaction.hash()).map(|tx| {
            if tx.propagate {
                self.inner.propagatable_len -= 1;
                self.invalidate_propagatable_hashes();
            }
            (tx, removed_target.subpool)
        })
    }

    /// Removes a transaction by hash and all of its higher-nonce descendants in a single
    /// `by_sender` lookup.
    pub(crate) fn remove_transaction_and_descendants_by_hash(
        &mut self,
        tx_hash: &B256,
        descendants: &mut SmallVec<[TxInSubPool<T>; 4]>,
    ) -> Option<(Arc<ValidPoolTransaction<T>>, SubPool)> {
        let tx = self.by_hash.remove(tx_hash)?;
        if tx.propagate {
            self.propagatable_len -= 1;
            self.invalidate_propagatable_hashes();
        }
        let id = tx.transaction_id;
        let SenderMapEntry::Occupied(mut entry) = self.inner.by_sender.entry(id.sender) else {
            return None
        };
        let removed_target = match &mut entry.get_mut().txs {
            SenderTxs::Single(s_tx) => {
                if s_tx.nonce != id.nonce {
                    return None
                }
                let SenderTxs::Single(target) = entry.remove().txs else { unreachable!() };
                self.inner.live_senders -= 1;
                self.inner.len -= 1;
                self.inner.metrics.all_transactions_by_all_senders.decrement(1.0);
                self.inner.tx_type_counts.dec(target.transaction.transaction.ty());
                Self::remove_auths_from(&mut self.inner.auths, &target);
                return Some((tx, target.subpool))
            }
            SenderTxs::Multi(txs) => {
                let idx = SenderTxs::find_inline(txs, id.nonce).ok()?;
                let mut drained = txs.drain(idx..);
                let target = drained.next()?;
                let mut count = 1usize;
                for desc in drained {
                    count += 1;
                    self.inner.tx_type_counts.dec(desc.transaction.transaction.ty());
                    if let Some(desc_tx) = self.by_hash.remove(desc.transaction.hash()) {
                        if desc_tx.propagate {
                            self.inner.propagatable_len -= 1;
                            let cache = self.inner.propagatable_hashes.get_mut();
                            if cache.is_some() {
                                *cache = None;
                            }
                        }
                        descendants.push((desc_tx, desc.subpool));
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &desc);
                }
                self.inner.len -= count;
                self.inner.metrics.all_transactions_by_all_senders.decrement(count as f64);
                target
            }
            SenderTxs::Tree(map) => {
                let mut split = map.split_off(&id.nonce);
                let Some(target) = split.remove(&id.nonce) else {
                    map.append(&mut split);
                    return None
                };
                let mut count = 1usize;
                for (_, desc) in split {
                    count += 1;
                    self.inner.tx_type_counts.dec(desc.transaction.transaction.ty());
                    if let Some(desc_tx) = self.by_hash.remove(desc.transaction.hash()) {
                        if desc_tx.propagate {
                            self.inner.propagatable_len -= 1;
                            let cache = self.inner.propagatable_hashes.get_mut();
                            if cache.is_some() {
                                *cache = None;
                            }
                        }
                        descendants.push((desc_tx, desc.subpool));
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &desc);
                }
                self.inner.len -= count;
                self.inner.metrics.all_transactions_by_all_senders.decrement(count as f64);
                target
            }
        };
        if entry.get().txs.is_empty() {
            let removed = entry.remove();
            if let SenderTxs::Multi(v) = removed.txs {
                recycle_sender_vec(&mut self.inner.vec_pool, v);
            }
            self.inner.live_senders -= 1;
        }
        self.inner.tx_type_counts.dec(removed_target.transaction.transaction.ty());
        Self::remove_auths_from(&mut self.inner.auths, &removed_target);
        Some((tx, removed_target.subpool))
    }

    /// Removes only higher-nonce descendants of `id` for the same sender.
    #[cfg(test)]
    pub(crate) fn remove_descendants_only(
        &mut self,
        id: &TransactionId,
        descendants: &mut SmallVec<[TxInSubPool<T>; 4]>,
    ) {
        let SenderMapEntry::Occupied(mut entry) = self.inner.by_sender.entry(id.sender) else {
            return
        };
        let mut count = 0usize;
        match &mut entry.get_mut().txs {
            SenderTxs::Single(s_tx) => {
                if s_tx.nonce > id.nonce {
                    let SenderTxs::Single(desc) = entry.remove().txs else { unreachable!() };
                    self.inner.live_senders -= 1;
                    self.inner.len -= 1;
                    self.inner.metrics.all_transactions_by_all_senders.decrement(1.0);
                    self.inner.tx_type_counts.dec(desc.transaction.transaction.ty());
                    if let Some(tx) = self.by_hash.remove(desc.transaction.hash()) {
                        if tx.propagate {
                            self.inner.propagatable_len -= 1;
                            let cache = self.inner.propagatable_hashes.get_mut();
                            if cache.is_some() {
                                *cache = None;
                            }
                        }
                        descendants.push((tx, desc.subpool));
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &desc);
                }
                return
            }
            SenderTxs::Multi(txs) => {
                let start = match SenderTxs::find_inline(txs, id.nonce) {
                    Ok(idx) => idx + 1,
                    Err(idx) => idx,
                };
                for desc in txs.drain(start..) {
                    count += 1;
                    self.inner.tx_type_counts.dec(desc.transaction.transaction.ty());
                    if let Some(tx) = self.by_hash.remove(desc.transaction.hash()) {
                        if tx.propagate {
                            self.inner.propagatable_len -= 1;
                            let cache = self.inner.propagatable_hashes.get_mut();
                            if cache.is_some() {
                                *cache = None;
                            }
                        }
                        descendants.push((tx, desc.subpool));
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &desc);
                }
            }
            SenderTxs::Tree(map) => {
                let Some(next_nonce) = id.nonce.checked_add(1) else { return };
                let split = map.split_off(&next_nonce);
                for (_, desc) in split {
                    count += 1;
                    self.inner.tx_type_counts.dec(desc.transaction.transaction.ty());
                    if let Some(tx) = self.by_hash.remove(desc.transaction.hash()) {
                        if tx.propagate {
                            self.inner.propagatable_len -= 1;
                            let cache = self.inner.propagatable_hashes.get_mut();
                            if cache.is_some() {
                                *cache = None;
                            }
                        }
                        descendants.push((tx, desc.subpool));
                    }
                    Self::remove_auths_from(&mut self.inner.auths, &desc);
                }
            }
        }
        if count > 0 {
            self.inner.len -= count;
            self.inner.metrics.all_transactions_by_all_senders.decrement(count as f64);
            if entry.get().txs.is_empty() {
                let removed = entry.remove();
                if let SenderTxs::Multi(v) = removed.txs {
                    recycle_sender_vec(&mut self.inner.vec_pool, v);
                }
                self.inner.live_senders -= 1;
            }
        }
    }

    /// Removes all transactions for a sender in a single `by_sender` removal.
    pub(crate) fn remove_transactions_by_sender(
        &mut self,
        sender: SenderId,
        out: &mut SmallVec<[TxInSubPool<T>; 8]>,
    ) {
        let SenderMapEntry::Occupied(entry) = self.inner.by_sender.entry(sender) else { return };
        if entry.get().txs.is_empty() {
            return
        }
        let entry = entry.remove();
        let count = entry.txs.len();
        self.inner.live_senders -= 1;
        self.inner.len -= count;
        self.inner.metrics.all_transactions_by_all_senders.decrement(count as f64);

        let mut remove_one = |internal: &PoolInternalTransaction<T>| {
            self.inner.tx_type_counts.dec(internal.transaction.transaction.ty());
            Self::remove_auths_from(&mut self.inner.auths, internal);
            if let Some(tx) = self.by_hash.remove(internal.transaction.hash()) {
                if tx.propagate {
                    self.inner.propagatable_len -= 1;
                    let cache = self.inner.propagatable_hashes.get_mut();
                    if cache.is_some() {
                        *cache = None;
                    }
                }
                out.push((tx, internal.subpool));
            }
        };

        match entry.txs {
            SenderTxs::Single(internal) => {
                remove_one(&internal);
            }
            SenderTxs::Multi(txs) => {
                txs.iter().for_each(&mut remove_one);
                recycle_sender_vec(&mut self.inner.vec_pool, txs);
            }
            SenderTxs::Tree(map) => {
                map.values().for_each(remove_one);
            }
        }
    }

    /// Removes any pending auths for the given transaction.
    ///
    /// This is a noop for non EIP-7702 transactions.
    fn remove_auths_from(
        auths_map: &mut FxHashMap<SenderId, B256Set>,
        tx: &PoolInternalTransaction<T>,
    ) {
        let Some(auths) = &tx.transaction.authority_ids else { return };

        let tx_hash = tx.transaction.hash();
        for auth in auths {
            if let Some(list) = auths_map.get_mut(auth) {
                list.remove(tx_hash);
                if list.is_empty() {
                    auths_map.remove(auth);
                }
            }
        }
    }

    /// Enforces additional constraints for blob transactions before attempting to insert:
    ///    - new blob transactions must not have any nonce gaps
    ///    - blob transactions cannot go into overdraft
    ///    - replacement blob transaction with a higher fee must not shift an already propagated
    ///      descending blob transaction into overdraft
    fn ensure_valid_blob_transaction_in_sender(
        metrics: &AllTransactionsMetrics,
        sender_txs: &SenderTxs<T>,
        new_blob_tx: &T,
        on_chain_balance: U256,
        ancestor: Option<TransactionId>,
    ) -> Result<(), InsertErr> {
        // the cost of all preceding transactions of the sender
        let mut cumulative_cost = if let Some(ancestor) = ancestor {
            let Some(ancestor_tx) = sender_txs.get(ancestor.nonce) else {
                // ancestor tx is missing, so we can't insert the new blob
                metrics.blob_transactions_nonce_gaps.increment(1);
                return Err(InsertErr::BlobTxHasNonceGap { hash: *new_blob_tx.hash() })
            };
            if ancestor_tx.state.has_nonce_gap() {
                // the ancestor transaction already has a nonce gap, so we can't insert the new
                // blob
                metrics.blob_transactions_nonce_gaps.increment(1);
                return Err(InsertErr::BlobTxHasNonceGap { hash: *new_blob_tx.hash() })
            }

            ancestor_tx.next_cumulative_cost()
        } else {
            U256::ZERO
        };

        // the max cost executing this transaction requires
        cumulative_cost += new_blob_tx.cost();

        // check if the new blob would go into overdraft
        if cumulative_cost > on_chain_balance {
            // the transaction would go into overdraft
            return Err(InsertErr::Overdraft {
                hash: *new_blob_tx.hash(),
                cost: *new_blob_tx.cost(),
            })
        }

        // ensure that a replacement would not shift already propagated blob transactions into
        // overdraft
        let nonce = new_blob_tx.nonce();
        let mut descendants = sender_txs.range_from(nonce).peekable();
        if let Some(maybe_replacement) = descendants.peek() &&
            maybe_replacement.transaction.nonce() == nonce
        {
            // replacement transaction
            descendants.next();

            // check if any of descendant blob transactions should be shifted into overdraft
            for tx in descendants {
                cumulative_cost += tx.transaction.cost();
                if tx.transaction.is_eip4844() && cumulative_cost > on_chain_balance {
                    // the transaction would shift
                    return Err(InsertErr::Overdraft {
                        hash: *new_blob_tx.hash(),
                        cost: *new_blob_tx.cost(),
                    })
                }
            }
        }

        Ok(())
    }

    #[cfg(test)]
    /// Inserts a new _valid_ transaction into the pool.
    ///
    /// If the transaction already exists, it will be replaced if not underpriced.
    /// Returns info to which sub-pool the transaction should be moved.
    /// Also returns a set of pool updates triggered by this insert, that need to be handled by the
    /// caller.
    ///
    /// These can include:
    ///      - closing nonce gaps of descendant transactions
    ///      - enough balance updates
    ///
    /// Note: For EIP-4844 blob transactions additional constraints are enforced:
    ///      - new blob transactions must not have any nonce gaps
    ///      - blob transactions cannot go into overdraft
    ///
    /// ## Transaction type Exclusivity
    ///
    /// The pool enforces exclusivity of eip-4844 blob vs non-blob transactions on a per sender
    /// basis:
    ///  - If the pool already includes a blob transaction from the `transaction`'s sender, then the
    ///    `transaction` must also be a blob transaction
    ///  - If the pool already includes a non-blob transaction from the `transaction`'s sender, then
    ///    the `transaction` must _not_ be a blob transaction.
    ///
    /// In other words, the presence of blob transactions exclude non-blob transactions and vice
    /// versa.
    ///
    /// ## Replacements
    ///
    /// The replacement candidate must satisfy given price bump constraints: replacement candidate
    /// must not be underpriced
    pub(crate) fn insert_tx(
        &mut self,
        transaction: ValidPoolTransaction<T>,
        mut on_chain_balance: U256,
        on_chain_nonce: u64,
    ) -> InsertResult<T> {
        let mut tx_md = ManuallyDrop::new(transaction);
        let mut pending_tx = PoolTxSlot::new(&mut tx_md);
        let mut unused_sidecar = None;
        let ok = self.inner.insert_tx_slot(
            &mut pending_tx,
            &mut on_chain_balance,
            on_chain_nonce,
            InsertSlotOptions {
                update_sender_info: false,
                check_tracked_nonce: false,
                track_rejected_sender: false,
            },
            &mut unused_sidecar,
        )?;
        if let Some((replaced, _)) = &ok.replaced_tx {
            self.by_hash.remove(replaced.hash());
        }
        self.by_hash.insert(*ok.transaction.hash(), Arc::clone(&ok.transaction));
        let updates =
            if ok.has_updates { std::mem::take(&mut self.inner.update_buffer) } else { Vec::new() };
        Ok(InsertOk { move_to: ok.move_to, state: ok.state, replaced_tx: ok.replaced_tx, updates })
    }

    /// Number of transactions in the entire pool
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Whether the pool is empty
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Asserts that the bijection between `by_hash` and `txs` is valid.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn assert_invariants(&self) {
        assert_eq!(self.by_hash.len(), self.len, "by_hash.len() != len");
        assert!(self.auths.len() <= self.len, "auths.len() > len");
        let mut actual_len = 0;
        let mut actual_live = 0;
        for (&sender, entry) in &self.by_sender {
            assert!(!entry.txs.is_empty(), "empty SenderEntry in by_sender for {sender:?}");
            actual_live += 1;
            let mut prev_nonce: Option<u64> = None;
            if let SenderTxs::Tree(map) = &entry.txs {
                for (&key_nonce, tx) in map {
                    assert_eq!(key_nonce, tx.nonce, "Tree key != cached nonce for {sender:?}");
                }
            }
            for tx in entry.txs.iter() {
                assert_eq!(tx.transaction.sender_id(), sender, "sender mismatch in by_sender");
                assert_eq!(tx.nonce, tx.transaction.nonce(), "cached nonce mismatch in by_sender");
                assert_eq!(
                    tx.max_fee_per_gas_sat,
                    tx.transaction.max_fee_per_gas().min(u64::MAX as u128) as u64,
                    "cached max_fee_per_gas_sat mismatch in by_sender"
                );
                if let Some(prev) = prev_nonce {
                    assert!(tx.nonce > prev, "non-ascending nonces for {sender:?}");
                }
                prev_nonce = Some(tx.nonce);
                let hash_tx = self
                    .by_hash
                    .get(tx.transaction.hash())
                    .expect("tx in by_sender missing from by_hash");
                assert_eq!(hash_tx.id(), tx.transaction.id(), "by_hash/by_sender id mismatch");
                actual_len += 1;
            }
        }
        assert_eq!(actual_len, self.len, "by_sender tx count != len");
        assert_eq!(actual_live, self.live_senders, "by_sender live_senders != live_senders");
        assert_eq!(
            self.by_hash.values().filter(|tx| tx.propagate).count(),
            self.propagatable_len,
            "propagatable_len mismatch"
        );
        if let Some(cached) =
            self.propagatable_hashes.read().as_ref().and_then(|c| c.hashes.as_ref())
        {
            assert_eq!(
                cached.len(),
                self.propagatable_len,
                "propagatable_hashes cache len mismatch"
            );
        }
    }
}

/// Disjoint mutable view of [`AllTransactions`] excluding `by_hash`, used during insertion.
/// Monomorphized zero-copy transaction slot passed by `&mut` through `insert_tx_slot`, moving
/// the transaction straight into `Arc::<ValidPoolTransaction<T>>::new_uninit()` without enum
/// branching or intermediate stack copies.
pub(crate) trait InsertTxSlot<T: PoolTransaction> {
    fn tx_ref(&self) -> &T;
    #[inline]
    fn hash(&self) -> &TxHash {
        self.tx_ref().hash()
    }
    fn transaction_id(&self) -> TransactionId;
    #[inline]
    fn sender_id(&self) -> SenderId {
        self.transaction_id().sender
    }
    #[inline]
    fn nonce(&self) -> u64 {
        self.transaction_id().nonce
    }
    fn origin(&self) -> TransactionOrigin;
    fn authority_ids(&self) -> Option<&[SenderId]>;
    fn take_arc(
        &mut self,
        sidecar_out: &mut Option<PooledBlobSidecar>,
    ) -> Arc<ValidPoolTransaction<T>>;
}

/// Hot-path zero-copy slot borrowing a `ManuallyDrop<TransactionValidationOutcome<T>>` in place
/// (whose `authorities` field has already been taken).
pub(crate) struct ValidOutcomeSlot<'a, T: PoolTransaction> {
    outcome: &'a mut ManuallyDrop<TransactionValidationOutcome<T>>,
    transaction_id: TransactionId,
    propagate: bool,
    timestamp: Instant,
    origin: TransactionOrigin,
    authority_ids: Option<Vec<SenderId>>,
    taken: bool,
}

impl<'a, T: PoolTransaction> ValidOutcomeSlot<'a, T> {
    #[inline]
    pub(crate) fn new(
        outcome: &'a mut ManuallyDrop<TransactionValidationOutcome<T>>,
        transaction_id: TransactionId,
        propagate: bool,
        timestamp: Instant,
        origin: TransactionOrigin,
        authority_ids: Option<Vec<SenderId>>,
    ) -> Self {
        if let TransactionValidationOutcome::Valid {
            transaction: ValidTransaction::ValidWithSidecar { transaction, .. },
            ..
        } = &**outcome
        {
            debug_assert!(
                transaction.is_eip4844(),
                "validator returned sidecar for non EIP-4844 transaction"
            );
        }
        Self { outcome, transaction_id, propagate, timestamp, origin, authority_ids, taken: false }
    }
}

impl<T: PoolTransaction> InsertTxSlot<T> for ValidOutcomeSlot<'_, T> {
    #[inline]
    fn tx_ref(&self) -> &T {
        match &**self.outcome {
            TransactionValidationOutcome::Valid { transaction, .. } => transaction.transaction(),
            _ => unreachable!(),
        }
    }

    #[inline]
    fn transaction_id(&self) -> TransactionId {
        self.transaction_id
    }

    #[inline]
    fn origin(&self) -> TransactionOrigin {
        self.origin
    }

    #[inline]
    fn authority_ids(&self) -> Option<&[SenderId]> {
        self.authority_ids.as_deref()
    }

    #[inline(always)]
    fn take_arc(
        &mut self,
        sidecar_out: &mut Option<PooledBlobSidecar>,
    ) -> Arc<ValidPoolTransaction<T>> {
        debug_assert!(!self.taken);
        let raw = Arc::into_raw(Arc::<ValidPoolTransaction<T>>::new_uninit()).cast_mut();
        self.taken = true;
        let tx_ptr: *const T = match &mut **self.outcome {
            TransactionValidationOutcome::Valid { transaction, .. } => match transaction {
                ValidTransaction::Valid(tx) => tx as *const T,
                ValidTransaction::ValidWithSidecar { transaction, sidecar } => {
                    // SAFETY: `self.taken = true` suppresses `ManuallyDrop::drop`, so
                    // ownership of both `transaction` and `sidecar` moves out once here.
                    *sidecar_out = Some(unsafe { std::ptr::read(sidecar) });
                    transaction as *const T
                }
            },
            _ => unreachable!(),
        };
        // SAFETY: `raw` comes from a freshly created `Arc::new_uninit()` with strong=1, weak=1
        // and sole ownership transferred via `Arc::into_raw`. Every field of
        // `ValidPoolTransaction<T>` is written before `Arc::from_raw(...).assume_init()`, and
        // `self.taken = true` prevents double-drop of `self.outcome`.
        unsafe {
            let dst = (*raw).as_mut_ptr();
            std::ptr::copy_nonoverlapping(tx_ptr, std::ptr::addr_of_mut!((*dst).transaction), 1);
            std::ptr::addr_of_mut!((*dst).transaction_id).write(self.transaction_id);
            std::ptr::addr_of_mut!((*dst).propagate).write(self.propagate);
            std::ptr::addr_of_mut!((*dst).timestamp).write(self.timestamp);
            std::ptr::addr_of_mut!((*dst).origin).write(self.origin);
            std::ptr::addr_of_mut!((*dst).authority_ids).write(self.authority_ids.take());
            Arc::from_raw(raw.cast_const()).assume_init()
        }
    }
}

impl<T: PoolTransaction> Drop for ValidOutcomeSlot<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if !self.taken {
            // SAFETY: value was not moved out, so drop it once here (`authorities` is already
            // `None`).
            unsafe { ManuallyDrop::drop(self.outcome) };
        }
    }
}

/// Zero-copy slot borrowing a `ManuallyDrop<ValidPoolTransaction<T>>` in place (used by
/// `add_transaction_with_notifier` and `AllTransactions::insert_tx`).
struct PoolTxSlot<'a, T: PoolTransaction> {
    pool_tx: &'a mut ManuallyDrop<ValidPoolTransaction<T>>,
    taken: bool,
}

impl<'a, T: PoolTransaction> PoolTxSlot<'a, T> {
    #[inline]
    const fn new(pool_tx: &'a mut ManuallyDrop<ValidPoolTransaction<T>>) -> Self {
        Self { pool_tx, taken: false }
    }
}

impl<T: PoolTransaction> InsertTxSlot<T> for PoolTxSlot<'_, T> {
    #[inline]
    fn tx_ref(&self) -> &T {
        &self.pool_tx.transaction
    }

    #[inline]
    fn transaction_id(&self) -> TransactionId {
        self.pool_tx.transaction_id
    }

    #[inline]
    fn origin(&self) -> TransactionOrigin {
        self.pool_tx.origin
    }

    #[inline]
    fn authority_ids(&self) -> Option<&[SenderId]> {
        self.pool_tx.authority_ids.as_deref()
    }

    #[inline(always)]
    fn take_arc(
        &mut self,
        _sidecar_out: &mut Option<PooledBlobSidecar>,
    ) -> Arc<ValidPoolTransaction<T>> {
        debug_assert!(!self.taken);
        let raw = Arc::into_raw(Arc::<ValidPoolTransaction<T>>::new_uninit()).cast_mut();
        self.taken = true;
        // SAFETY: `raw` comes from a freshly created `Arc::new_uninit()` with sole ownership,
        // `self.pool_tx` is initialized, and `self.taken = true` prevents double-drop in `Drop`.
        unsafe {
            let dst = (*raw).as_mut_ptr();
            std::ptr::copy_nonoverlapping(&raw const **self.pool_tx, dst, 1);
            Arc::from_raw(raw.cast_const()).assume_init()
        }
    }
}

impl<T: PoolTransaction> Drop for PoolTxSlot<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if !self.taken {
            // SAFETY: value was not moved out, so drop it once here.
            unsafe { ManuallyDrop::drop(self.pool_tx) };
        }
    }
}

/// Compact 32-byte result of [`AllTxInner::insert_tx_slot`]. Any generated updates remain in
/// `AllTxInner::update_buffer` when `has_updates` is `true`.
struct InsertSlotOk<T: PoolTransaction> {
    transaction: Arc<ValidPoolTransaction<T>>,
    replaced_tx: Option<(Arc<ValidPoolTransaction<T>>, SubPool)>,
    move_to: SubPool,
    state: TxState,
    has_updates: bool,
}

impl<T: PoolTransaction> AllTxInner<T> {
    #[inline]
    fn sender_info(&self, sender: &SenderId) -> Option<&SenderInfo> {
        self.by_sender
            .get(sender)
            .and_then(SenderEntry::info_ref)
            .or_else(|| self.tracked_sender_info.get(sender))
    }

    /// Validates a transaction for a sender with no existing entries in `by_sender`.
    #[inline]
    fn validate_empty_sender_tx(
        limits: NewSenderLimits<'_>,
        transaction: &T,
        origin: TransactionOrigin,
        on_chain_balance: U256,
        on_chain_nonce: u64,
        tx_id: TransactionId,
    ) -> Result<(TxState, u64, u64), InsertErr> {
        let NewSenderLimits {
            max_account_slots,
            block_gas_limit,
            minimal_protocol_basefee,
            pending_fees,
            local_transactions_config,
            metrics,
        } = limits;
        let TransactionId { sender: sender_id, nonce: inserted_nonce } = tx_id;
        if max_account_slots == 0 &&
            inserted_nonce > on_chain_nonce &&
            !local_transactions_config.is_local(origin, transaction.sender_ref())
        {
            return Err(InsertErr::ExceededSenderTransactionsCapacity {
                hash: *transaction.hash(),
                sender: transaction.sender(),
            })
        }
        if transaction.gas_limit() > block_gas_limit {
            return Err(InsertErr::TxGasLimitMoreThanAvailableBlockGas {
                hash: *transaction.hash(),
                block_gas_limit,
                tx_gas_limit: transaction.gas_limit(),
            })
        }
        let is_blob = transaction.is_eip4844();
        let mut state = TxState::default();
        state.insert(TxState::NOT_TOO_MUCH_GAS);
        let ancestor = TransactionId::ancestor(inserted_nonce, on_chain_nonce, sender_id);
        let packed_blob_fee = if is_blob {
            state.insert(TxState::BLOB_TRANSACTION);
            if ancestor.is_some() {
                metrics.blob_transactions_nonce_gaps.increment(1);
                return Err(InsertErr::BlobTxHasNonceGap { hash: *transaction.hash() })
            }
            if *transaction.cost() > on_chain_balance {
                return Err(InsertErr::Overdraft {
                    hash: *transaction.hash(),
                    cost: *transaction.cost(),
                })
            }
            let opt_blob_cap = transaction.max_fee_per_blob_gas();
            let blob_fee_cap = opt_blob_cap.unwrap_or_default();
            if blob_fee_cap >= pending_fees.blob_fee {
                state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
            }
            match opt_blob_cap {
                Some(cap) if cap < BLOB_FEE_CAP_OVERFLOW as u128 => cap as u64,
                _ => BLOB_FEE_CAP_OVERFLOW,
            }
        } else {
            state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
            BLOB_FEE_CAP_OVERFLOW
        };
        if ancestor.is_none() {
            state.insert(TxState::NO_NONCE_GAPS | TxState::NO_PARKED_ANCESTORS);
        }
        let fee_cap = transaction.max_fee_per_gas();
        if fee_cap < minimal_protocol_basefee as u128 {
            return Err(InsertErr::FeeCapBelowMinimumProtocolFeeCap {
                hash: *transaction.hash(),
                fee_cap,
            })
        }
        if fee_cap >= pending_fees.base_fee as u128 {
            state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
        }
        let max_fee_per_gas_sat = fee_cap.min(u64::MAX as u128) as u64;
        if inserted_nonce == on_chain_nonce {
            state.insert(TxState::NO_NONCE_GAPS | TxState::NO_PARKED_ANCESTORS);
            if *transaction.cost() > on_chain_balance {
                state.remove(TxState::ENOUGH_BALANCE);
            } else {
                state.insert(TxState::ENOUGH_BALANCE);
            }
        }
        Ok((state, max_fee_per_gas_sat, packed_blob_fee))
    }

    /// Inserts a validated transaction into `by_sender` in a single lookup, returning the
    /// compact [`InsertSlotOk`]. Any generated updates are written into `self.update_buffer`.
    fn insert_tx_slot<S: InsertTxSlot<T>>(
        &mut self,
        pending_tx: &mut S,
        on_chain_balance: &mut U256,
        mut on_chain_nonce: u64,
        options: InsertSlotOptions,
        sidecar_out: &mut Option<PooledBlobSidecar>,
    ) -> Result<InsertSlotOk<T>, InsertErr> {
        let InsertSlotOptions { update_sender_info, check_tracked_nonce, track_rejected_sender } =
            options;
        let inserted_tx_id = pending_tx.transaction_id();
        let inserted_nonce = inserted_tx_id.nonce;
        let sender_id = inserted_tx_id.sender;
        let origin = pending_tx.origin();

        let mut occupied = match self.by_sender.entry(sender_id) {
            SenderMapEntry::Occupied(occupied) => occupied,
            SenderMapEntry::Vacant(vacant) => {
                if check_tracked_nonce &&
                    !self.tracked_sender_info.is_empty() &&
                    let Some(info) = self.tracked_sender_info.get(&sender_id) &&
                    info.state_nonce > on_chain_nonce
                {
                    if inserted_nonce < info.state_nonce {
                        return Err(InsertErr::NonceNotConsistent {
                            hash: *pending_tx.hash(),
                            tx: inserted_nonce,
                            state: info.state_nonce,
                        })
                    }
                    on_chain_nonce = info.state_nonce;
                    *on_chain_balance = info.balance;
                }
                assert!(on_chain_nonce <= inserted_nonce, "Invalid transaction");
                // Validate brand-new sender before inserting into `by_sender` so rejected
                // transactions never leave an empty `SenderEntry` behind.
                let balance = *on_chain_balance;
                let (state, max_fee_per_gas_sat, packed_blob_fee) =
                    match Self::validate_empty_sender_tx(
                        NewSenderLimits {
                            max_account_slots: self.max_account_slots,
                            block_gas_limit: self.block_gas_limit,
                            minimal_protocol_basefee: self.minimal_protocol_basefee,
                            pending_fees: self.pending_fees,
                            local_transactions_config: &self.local_transactions_config,
                            metrics: &self.metrics,
                        },
                        pending_tx.tx_ref(),
                        origin,
                        balance,
                        on_chain_nonce,
                        inserted_tx_id,
                    ) {
                        Ok(res) => res,
                        Err(err) => {
                            // With `enforce_tracked_nonce` the sender's validated nonce and
                            // balance are tracked before the insert is checked, so a rejected
                            // first transaction still records them (as for a known sender).
                            if track_rejected_sender {
                                self.tracked_sender_info.insert(
                                    sender_id,
                                    SenderInfo { state_nonce: on_chain_nonce, balance },
                                );
                            }
                            return Err(err)
                        }
                    };
                let move_to: SubPool = state.into();
                let transaction = pending_tx.take_arc(sidecar_out);
                if transaction.propagate {
                    self.propagatable_len += 1;
                    let cache = self.propagatable_hashes.get_mut();
                    if cache.is_some() {
                        *cache = None;
                    }
                }
                self.tx_type_counts.inc(transaction.transaction.ty());
                self.len += 1;
                self.metrics.all_transactions_by_all_senders.increment(1.0);
                self.live_senders += 1;
                let pool_tx = PoolInternalTransaction::new_cached(
                    Arc::clone(&transaction),
                    inserted_nonce,
                    max_fee_per_gas_sat,
                    packed_blob_fee,
                    move_to,
                    state,
                    U256::ZERO,
                );
                let info = if update_sender_info {
                    SenderInfo { state_nonce: on_chain_nonce, balance }
                } else {
                    SenderInfo::default()
                };
                vacant.insert(SenderEntry {
                    info,
                    has_info: update_sender_info,
                    info_synced: update_sender_info,
                    txs: SenderTxs::Single(pool_tx),
                });
                if !self.tracked_sender_info.is_empty() {
                    self.tracked_sender_info.remove(&sender_id);
                }
                if let Some(auths) = &transaction.authority_ids {
                    let tx_hash = transaction.hash();
                    for auth in auths {
                        self.auths.entry(*auth).or_default().insert(*tx_hash);
                    }
                }
                return Ok(InsertSlotOk {
                    transaction,
                    replaced_tx: None,
                    move_to,
                    state,
                    has_updates: false,
                })
            }
        };
        let entry = occupied.get_mut();
        if check_tracked_nonce &&
            let Some(info) = entry.info_ref() &&
            info.state_nonce > on_chain_nonce
        {
            if inserted_nonce < info.state_nonce {
                return Err(InsertErr::NonceNotConsistent {
                    hash: *pending_tx.hash(),
                    tx: inserted_nonce,
                    state: info.state_nonce,
                })
            }
            on_chain_nonce = info.state_nonce;
            *on_chain_balance = info.balance;
        }
        assert!(on_chain_nonce <= inserted_nonce, "Invalid transaction");
        let balance = *on_chain_balance;

        let same_info = update_sender_info &&
            entry.info_synced &&
            entry.has_info &&
            entry.info.state_nonce == on_chain_nonce &&
            entry.info.balance == balance;
        if update_sender_info {
            if !same_info {
                entry.info = SenderInfo { state_nonce: on_chain_nonce, balance };
                entry.has_info = true;
                entry.info_synced = false;
            }
        } else {
            entry.info_synced = false;
        }

        // Validate account slot capacity, block gas limit, and blob/non-blob exclusivity.
        let tx_ref = pending_tx.tx_ref();
        let current_txs = entry.txs.len();
        if current_txs >= self.max_account_slots &&
            inserted_nonce > on_chain_nonce &&
            !self.local_transactions_config.is_local(origin, tx_ref.sender_ref()) &&
            !entry.txs.contains_nonce(inserted_nonce)
        {
            return Err(InsertErr::ExceededSenderTransactionsCapacity {
                hash: *tx_ref.hash(),
                sender: tx_ref.sender(),
            })
        }
        if tx_ref.gas_limit() > self.block_gas_limit {
            return Err(InsertErr::TxGasLimitMoreThanAvailableBlockGas {
                hash: *tx_ref.hash(),
                block_gas_limit: self.block_gas_limit,
                tx_gas_limit: tx_ref.gas_limit(),
            })
        }
        let is_blob = tx_ref.is_eip4844();
        if let Some(existing) = entry.txs.first() &&
            is_blob != existing.state.is_blob()
        {
            return Err(InsertErr::TxTypeConflict {
                hash: *tx_ref.hash(),
                sender: tx_ref.sender(),
                tx_type: tx_ref.ty(),
            })
        }

        let mut state = TxState::default();
        let mut cumulative_cost = U256::ZERO;

        // Current tx does not exceed block gas limit after ensure_valid check
        state.insert(TxState::NOT_TOO_MUCH_GAS);

        // identifier of the ancestor transaction, will be None if the transaction is the next tx of
        // the sender
        let ancestor = TransactionId::ancestor(inserted_nonce, on_chain_nonce, sender_id);

        // before attempting to insert a blob transaction, we need to ensure that additional
        // constraints are met that only apply to blob transactions
        let packed_blob_fee = if is_blob {
            state.insert(TxState::BLOB_TRANSACTION);

            AllTransactions::ensure_valid_blob_transaction_in_sender(
                &self.metrics,
                &entry.txs,
                tx_ref,
                balance,
                ancestor,
            )?;
            let opt_blob_cap = tx_ref.max_fee_per_blob_gas();
            let blob_fee_cap = opt_blob_cap.unwrap_or_default();
            if blob_fee_cap >= self.pending_fees.blob_fee {
                state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
            }
            match opt_blob_cap {
                Some(cap) if cap < BLOB_FEE_CAP_OVERFLOW as u128 => cap as u64,
                _ => BLOB_FEE_CAP_OVERFLOW,
            }
        } else {
            // Non-EIP4844 transaction always satisfy the blob fee cap condition
            state.insert(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK);
            BLOB_FEE_CAP_OVERFLOW
        };

        // If there's no ancestor tx then this is the next transaction.
        if ancestor.is_none() {
            state.insert(TxState::NO_NONCE_GAPS);
            state.insert(TxState::NO_PARKED_ANCESTORS);
        }

        // Check dynamic fee
        let fee_cap = tx_ref.max_fee_per_gas();

        if fee_cap < self.minimal_protocol_basefee as u128 {
            return Err(InsertErr::FeeCapBelowMinimumProtocolFeeCap {
                hash: *tx_ref.hash(),
                fee_cap,
            })
        }
        if fee_cap >= self.pending_fees.base_fee as u128 {
            state.insert(TxState::ENOUGH_FEE_CAP_BLOCK);
        }
        let max_fee_per_gas_sat = fee_cap.min(u64::MAX as u128) as u64;

        // Check replacement pricing before allocating `Arc`.
        let mut replaced_tx = None;
        let mut inserted_inline_idx = None;

        let transaction = match &mut entry.txs {
            SenderTxs::Single(existing) => match inserted_nonce.cmp(&existing.nonce) {
                Ordering::Equal => {
                    let existing_tx = existing.transaction.as_ref();
                    if existing_tx
                        .transaction
                        .is_replacement_underpriced(pending_tx.tx_ref(), &self.price_bumps)
                    {
                        return Err(InsertErr::Underpriced {
                            hash: *pending_tx.hash(),
                            existing: *existing_tx.hash(),
                        })
                    }
                    let transaction = pending_tx.take_arc(sidecar_out);
                    let new_propagate = transaction.propagate;
                    let new_ty = transaction.transaction.ty();
                    let pool_tx = PoolInternalTransaction::new_cached(
                        Arc::clone(&transaction),
                        inserted_nonce,
                        max_fee_per_gas_sat,
                        packed_blob_fee,
                        state.into(),
                        state,
                        cumulative_cost,
                    );
                    self.tx_type_counts.inc(new_ty);
                    let replaced = std::mem::replace(existing, pool_tx);
                    self.tx_type_counts.dec(replaced.transaction.transaction.ty());
                    if replaced.transaction.propagate || new_propagate {
                        if replaced.transaction.propagate {
                            self.propagatable_len -= 1;
                        }
                        if new_propagate {
                            self.propagatable_len += 1;
                        }
                        let cache = self.propagatable_hashes.get_mut();
                        if cache.is_some() {
                            *cache = None;
                        }
                    }
                    AllTransactions::remove_auths_from(&mut self.auths, &replaced);
                    replaced_tx = Some((replaced.transaction, replaced.subpool));
                    inserted_inline_idx = Some(0);
                    transaction
                }
                Ordering::Greater | Ordering::Less => {
                    let is_greater = inserted_nonce > existing.nonce;
                    let transaction = pending_tx.take_arc(sidecar_out);
                    let new_propagate = transaction.propagate;
                    let pool_tx = PoolInternalTransaction::new_cached(
                        Arc::clone(&transaction),
                        inserted_nonce,
                        max_fee_per_gas_sat,
                        packed_blob_fee,
                        state.into(),
                        state,
                        cumulative_cost,
                    );
                    if new_propagate {
                        self.propagatable_len += 1;
                        let cache = self.propagatable_hashes.get_mut();
                        if cache.is_some() {
                            *cache = None;
                        }
                    }
                    self.tx_type_counts.inc(transaction.transaction.ty());
                    self.len += 1;
                    self.metrics.all_transactions_by_all_senders.increment(1.0);
                    let mut v = take_sender_vec(&mut self.vec_pool, 8);
                    let SenderTxs::Single(prev) =
                        std::mem::replace(&mut entry.txs, SenderTxs::Multi(Vec::new()))
                    else {
                        unreachable!()
                    };
                    if is_greater {
                        v.push(prev);
                        v.push(pool_tx);
                        inserted_inline_idx = Some(1);
                    } else {
                        v.push(pool_tx);
                        v.push(prev);
                        inserted_inline_idx = Some(0);
                    }
                    entry.txs = SenderTxs::Multi(v);
                    transaction
                }
            },
            SenderTxs::Multi(txs) => match SenderTxs::find_inline(txs, inserted_nonce) {
                Ok(idx) => {
                    let existing_transaction = txs[idx].transaction.as_ref();
                    if existing_transaction
                        .transaction
                        .is_replacement_underpriced(pending_tx.tx_ref(), &self.price_bumps)
                    {
                        return Err(InsertErr::Underpriced {
                            hash: *pending_tx.hash(),
                            existing: *existing_transaction.hash(),
                        })
                    }
                    let transaction = pending_tx.take_arc(sidecar_out);
                    let new_propagate = transaction.propagate;
                    let new_ty = transaction.transaction.ty();
                    let pool_tx = PoolInternalTransaction::new_cached(
                        Arc::clone(&transaction),
                        inserted_nonce,
                        max_fee_per_gas_sat,
                        packed_blob_fee,
                        state.into(),
                        state,
                        cumulative_cost,
                    );
                    self.tx_type_counts.inc(new_ty);
                    let replaced = std::mem::replace(&mut txs[idx], pool_tx);
                    self.tx_type_counts.dec(replaced.transaction.transaction.ty());
                    if replaced.transaction.propagate || new_propagate {
                        if replaced.transaction.propagate {
                            self.propagatable_len -= 1;
                        }
                        if new_propagate {
                            self.propagatable_len += 1;
                        }
                        let cache = self.propagatable_hashes.get_mut();
                        if cache.is_some() {
                            *cache = None;
                        }
                    }
                    AllTransactions::remove_auths_from(&mut self.auths, &replaced);
                    replaced_tx = Some((replaced.transaction, replaced.subpool));
                    inserted_inline_idx = Some(idx);
                    transaction
                }
                Err(idx) => {
                    let was_empty = txs.is_empty();
                    let transaction = pending_tx.take_arc(sidecar_out);
                    let new_propagate = transaction.propagate;
                    let pool_tx = PoolInternalTransaction::new_cached(
                        Arc::clone(&transaction),
                        inserted_nonce,
                        max_fee_per_gas_sat,
                        packed_blob_fee,
                        state.into(),
                        state,
                        cumulative_cost,
                    );
                    if new_propagate {
                        self.propagatable_len += 1;
                        let cache = self.propagatable_hashes.get_mut();
                        if cache.is_some() {
                            *cache = None;
                        }
                    }
                    self.tx_type_counts.inc(transaction.transaction.ty());
                    self.len += 1;
                    self.metrics.all_transactions_by_all_senders.increment(1.0);
                    if was_empty {
                        self.live_senders += 1;
                        entry.txs = SenderTxs::Single(pool_tx);
                        inserted_inline_idx = Some(0);
                    } else {
                        if idx == txs.len() {
                            txs.push(pool_tx);
                        } else {
                            txs.insert(idx, pool_tx);
                        }
                        if txs.len() > SENDER_TXS_TREE_THRESHOLD {
                            entry.txs.spill_to_tree(&mut self.vec_pool);
                        } else {
                            inserted_inline_idx = Some(idx);
                        }
                    }
                    transaction
                }
            },
            SenderTxs::Tree(map) => match map.entry(inserted_nonce) {
                btree_map::Entry::Occupied(mut map_entry) => {
                    let existing_transaction = map_entry.get().transaction.as_ref();
                    if existing_transaction
                        .transaction
                        .is_replacement_underpriced(pending_tx.tx_ref(), &self.price_bumps)
                    {
                        return Err(InsertErr::Underpriced {
                            hash: *pending_tx.hash(),
                            existing: *existing_transaction.hash(),
                        })
                    }
                    let transaction = pending_tx.take_arc(sidecar_out);
                    let new_propagate = transaction.propagate;
                    let new_ty = transaction.transaction.ty();
                    let pool_tx = PoolInternalTransaction::new_cached(
                        Arc::clone(&transaction),
                        inserted_nonce,
                        max_fee_per_gas_sat,
                        packed_blob_fee,
                        state.into(),
                        state,
                        cumulative_cost,
                    );
                    self.tx_type_counts.inc(new_ty);
                    let replaced = map_entry.insert(pool_tx);
                    self.tx_type_counts.dec(replaced.transaction.transaction.ty());
                    if replaced.transaction.propagate || new_propagate {
                        if replaced.transaction.propagate {
                            self.propagatable_len -= 1;
                        }
                        if new_propagate {
                            self.propagatable_len += 1;
                        }
                        let cache = self.propagatable_hashes.get_mut();
                        if cache.is_some() {
                            *cache = None;
                        }
                    }
                    AllTransactions::remove_auths_from(&mut self.auths, &replaced);
                    replaced_tx = Some((replaced.transaction, replaced.subpool));
                    transaction
                }
                btree_map::Entry::Vacant(map_entry) => {
                    let transaction = pending_tx.take_arc(sidecar_out);
                    let new_propagate = transaction.propagate;
                    let pool_tx = PoolInternalTransaction::new_cached(
                        Arc::clone(&transaction),
                        inserted_nonce,
                        max_fee_per_gas_sat,
                        packed_blob_fee,
                        state.into(),
                        state,
                        cumulative_cost,
                    );
                    if new_propagate {
                        self.propagatable_len += 1;
                        let cache = self.propagatable_hashes.get_mut();
                        if cache.is_some() {
                            *cache = None;
                        }
                    }
                    self.tx_type_counts.inc(transaction.transaction.ty());
                    self.len += 1;
                    self.metrics.all_transactions_by_all_senders.increment(1.0);
                    map_entry.insert(pool_tx);
                    transaction
                }
            },
        };

        if let Some(auths) = &transaction.authority_ids {
            let tx_hash = transaction.hash();
            for auth in auths {
                self.auths.entry(*auth).or_default().insert(*tx_hash);
            }
        }

        let pending_fees = self.pending_fees;

        let has_stale_lower = entry.txs.first().is_some_and(|t| t.nonce < on_chain_nonce);

        // Fast path 1: brand-new sender (only this single transaction exists).
        if let SenderTxs::Single(tx) = &mut entry.txs {
            if inserted_nonce == on_chain_nonce {
                tx.state.insert(TxState::NO_NONCE_GAPS | TxState::NO_PARKED_ANCESTORS);
                tx.cumulative_cost = U256::ZERO;
                if tx.cost() > balance {
                    tx.state.remove(TxState::ENOUGH_BALANCE);
                } else {
                    tx.state.insert(TxState::ENOUGH_BALANCE);
                }
                tx.subpool = tx.state.into();
                state = tx.state;
            }
            if update_sender_info {
                entry.info_synced = true;
            }
            return Ok(InsertSlotOk {
                transaction,
                replaced_tx,
                move_to: state.into(),
                state,
                has_updates: false,
            })
        }

        // Fast path 2: sender info and pool fees are already synchronized with all lower-nonce
        // transactions and no stale lower-nonce txs exist. Transactions before `idx` cannot
        // change, so start directly at `idx` (covering tail appends, gap-fills, gapped inserts,
        // and replacements without re-walking lower nonces).
        if same_info &&
            !has_stale_lower &&
            self.pending_fees_synced &&
            self.last_full_update_fees == pending_fees &&
            let (SenderTxs::Multi(txs), Some(idx)) = (&mut entry.txs, inserted_inline_idx)
        {
            let start_state = if idx == 0 {
                (inserted_nonce == on_chain_nonce).then_some((U256::ZERO, false))
            } else {
                (txs[0].nonce == on_chain_nonce && idx as u64 == inserted_nonce - on_chain_nonce)
                    .then(|| {
                        let prev = &txs[idx - 1];
                        (prev.next_cumulative_cost(), !prev.state.is_pending())
                    })
            };

            let mut has_updates = false;
            if let Some((prev_cost, prev_parked)) = start_state {
                let tx = &mut txs[idx];
                tx.state.insert(TxState::NO_NONCE_GAPS);
                tx.cumulative_cost = prev_cost;
                let mut next_cost = tx.next_cumulative_cost();
                if next_cost > balance {
                    tx.state.remove(TxState::ENOUGH_BALANCE);
                } else {
                    tx.state.insert(TxState::ENOUGH_BALANCE);
                }
                if prev_parked {
                    tx.state.remove(TxState::NO_PARKED_ANCESTORS);
                } else {
                    tx.state.insert(TxState::NO_PARKED_ANCESTORS);
                }
                tx.subpool = tx.state.into();
                state = tx.state;
                let mut has_parked_ancestor = !tx.state.is_pending();
                let mut next_nonce = inserted_nonce + 1;

                if idx + 1 < txs.len() && txs[idx + 1].nonce == next_nonce {
                    self.update_buffer.clear();
                    for desc in &mut txs[idx + 1..] {
                        if desc.nonce != next_nonce {
                            break
                        }
                        let current_pool = desc.subpool;
                        desc.state.insert(TxState::NO_NONCE_GAPS);
                        desc.cumulative_cost = next_cost;
                        next_cost = desc.next_cumulative_cost();
                        if next_cost > balance {
                            desc.state.remove(TxState::ENOUGH_BALANCE);
                        } else {
                            desc.state.insert(TxState::ENOUGH_BALANCE);
                        }
                        if has_parked_ancestor {
                            desc.state.remove(TxState::NO_PARKED_ANCESTORS);
                        } else {
                            desc.state.insert(TxState::NO_PARKED_ANCESTORS);
                        }
                        AllTransactions::update_tx_fees(pending_fees, desc);
                        desc.subpool = desc.state.into();
                        has_parked_ancestor = !desc.state.is_pending();
                        if current_pool != desc.subpool {
                            self.update_buffer.push(PoolUpdate {
                                id: *desc.transaction.id(),
                                current: current_pool,
                                destination: desc.subpool.into(),
                            });
                        }
                        next_nonce += 1;
                    }
                    has_updates = !self.update_buffer.is_empty();
                }
            }
            return Ok(InsertSlotOk {
                transaction,
                replaced_tx,
                move_to: state.into(),
                state,
                has_updates,
            })
        }

        // General path: populate `self.update_buffer` while traversing consecutive transactions
        // from `on_chain_nonce`.
        self.update_buffer.clear();
        {
            // Tracks the next nonce we expect if the transactions are gapless
            let mut next_nonce = on_chain_nonce;

            // We need to find out if the next transaction of the sender is considered pending
            // The direct descendant has _no_ parked ancestors because the `on_chain_nonce` is
            // pending, so we can set this to `false`
            let mut has_parked_ancestor = false;

            // Traverse all future transactions of the sender starting with the on chain nonce, and
            // update existing transactions: `[on_chain_nonce,..]`
            for tx in entry.txs.range_from_mut(on_chain_nonce) {
                let current_pool = tx.subpool;
                let tx_nonce = tx.nonce;

                // If there's a nonce gap, we can shortcircuit
                if next_nonce != tx_nonce {
                    break
                }

                // close the nonce gap
                tx.state.insert(TxState::NO_NONCE_GAPS);

                // set cumulative cost
                tx.cumulative_cost = cumulative_cost;

                // Update for next transaction
                cumulative_cost = tx.next_cumulative_cost();

                if cumulative_cost > balance {
                    // sender lacks sufficient funds to pay for this transaction
                    tx.state.remove(TxState::ENOUGH_BALANCE);
                } else {
                    tx.state.insert(TxState::ENOUGH_BALANCE);
                }

                // Update ancestor condition.
                if has_parked_ancestor {
                    tx.state.remove(TxState::NO_PARKED_ANCESTORS);
                } else {
                    tx.state.insert(TxState::NO_PARKED_ANCESTORS);
                }

                AllTransactions::update_tx_fees(pending_fees, tx);

                // update the pool based on the state
                tx.subpool = tx.state.into();
                has_parked_ancestor = !tx.state.is_pending();

                if inserted_nonce == tx_nonce {
                    // if it is the new transaction, track its updated state
                    state = tx.state;
                } else {
                    // check if anything changed
                    if current_pool != tx.subpool {
                        self.update_buffer.push(PoolUpdate {
                            id: *tx.transaction.id(),
                            current: current_pool,
                            destination: tx.subpool.into(),
                        })
                    }
                }

                // increment for next iteration
                next_nonce = tx_nonce + 1;
            }
        }

        if update_sender_info {
            entry.info_synced = !has_stale_lower;
        }

        Ok(InsertSlotOk {
            transaction,
            replaced_tx,
            move_to: state.into(),
            state,
            has_updates: !self.update_buffer.is_empty(),
        })
    }
}

#[cfg(test)]
impl<T: PoolTransaction> AllTransactions<T> {
    /// This function retrieves the number of transactions stored in the pool for a specific sender.
    ///
    /// If there are no transactions for the given sender, it returns zero by default.
    pub(crate) fn tx_count(&self, sender: SenderId) -> usize {
        self.by_sender.get(&sender).map_or(0, |entry| entry.txs.len())
    }
}

impl<T: PoolTransaction> Default for AllTransactions<T> {
    fn default() -> Self {
        Self { by_hash: Default::default(), inner: AllTxInner::default() }
    }
}

impl<T: PoolTransaction> Default for AllTxInner<T> {
    fn default() -> Self {
        Self {
            max_account_slots: TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER,
            minimal_protocol_basefee: MIN_PROTOCOL_BASE_FEE,
            block_gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
            propagatable_len: 0,
            propagatable_hashes: RwLock::new(None),
            by_sender: Default::default(),
            tracked_sender_info: Default::default(),
            len: 0,
            live_senders: 0,
            last_seen_block_number: Default::default(),
            last_seen_block_hash: Default::default(),
            pending_fees: Default::default(),
            // an empty pool trivially reflects the initial fees
            last_full_update_fees: Default::default(),
            pending_fees_synced: true,
            all_non_queued_synced: true,
            price_bumps: Default::default(),
            local_transactions_config: Default::default(),
            auths: Default::default(),
            tx_type_counts: Default::default(),
            update_buffer: Default::default(),
            vec_pool: Vec::new(),
            metrics: Default::default(),
        }
    }
}

/// Number of transactions in the pool grouped by transaction type.
///
/// Maintained incrementally on insert/remove so that metrics updates don't require iterating
/// all transactions.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TxTypeCounts {
    legacy: u64,
    eip2930: u64,
    eip1559: u64,
    eip4844: u64,
    eip7702: u64,
    other: u64,
}

impl TxTypeCounts {
    /// Returns a mutable reference to the counter for the given transaction type.
    const fn counter_mut(&mut self, tx_type: u8) -> &mut u64 {
        match tx_type {
            LEGACY_TX_TYPE_ID => &mut self.legacy,
            EIP2930_TX_TYPE_ID => &mut self.eip2930,
            EIP1559_TX_TYPE_ID => &mut self.eip1559,
            EIP4844_TX_TYPE_ID => &mut self.eip4844,
            EIP7702_TX_TYPE_ID => &mut self.eip7702,
            _ => &mut self.other,
        }
    }

    /// Increments the counter for the given transaction type.
    const fn inc(&mut self, tx_type: u8) {
        *self.counter_mut(tx_type) += 1;
    }

    /// Decrements the counter for the given transaction type.
    const fn dec(&mut self, tx_type: u8) {
        *self.counter_mut(tx_type) -= 1;
    }
}

/// Represents updated fees for the pending block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingFees {
    /// The pending base fee
    pub(crate) base_fee: u64,
    /// The pending blob fee
    pub(crate) blob_fee: u128,
}

impl Default for PendingFees {
    fn default() -> Self {
        Self { base_fee: Default::default(), blob_fee: BLOB_TX_MIN_BLOB_GASPRICE }
    }
}

#[cfg(test)]
/// Result type for inserting a transaction
pub(crate) type InsertResult<T> = Result<InsertOk<T>, InsertErr>;

/// Err variant of `InsertResult`
#[derive(Debug)]
pub(crate) enum InsertErr {
    /// Attempted to replace existing transaction, but was underpriced
    Underpriced {
        hash: TxHash,
        #[expect(dead_code)]
        existing: TxHash,
    },
    /// Attempted to insert a blob transaction with a nonce gap
    BlobTxHasNonceGap { hash: TxHash },
    /// Attempted to insert a transaction that would overdraft the sender's balance at the time of
    /// insertion.
    Overdraft { hash: TxHash, cost: U256 },
    /// Transaction nonce is below the sender's tracked on-chain nonce.
    NonceNotConsistent { hash: TxHash, tx: u64, state: u64 },
    /// The transactions feeCap is lower than the chain's minimum fee requirement.
    ///
    /// See also [`MIN_PROTOCOL_BASE_FEE`]
    FeeCapBelowMinimumProtocolFeeCap { hash: TxHash, fee_cap: u128 },
    /// Sender currently exceeds the configured limit for max account slots.
    ///
    /// The sender can be considered a spammer at this point.
    ExceededSenderTransactionsCapacity { hash: TxHash, sender: alloy_primitives::Address },
    /// Transaction gas limit exceeds block's gas limit
    TxGasLimitMoreThanAvailableBlockGas { hash: TxHash, block_gas_limit: u64, tx_gas_limit: u64 },
    /// Thrown if the mutual exclusivity constraint (blob vs normal transaction) is violated.
    TxTypeConflict { hash: TxHash, sender: alloy_primitives::Address, tx_type: u8 },
}

#[cfg(test)]
/// Transaction was successfully inserted into the pool
#[derive(Debug)]
pub(crate) struct InsertOk<T: PoolTransaction> {
    /// Where to move the transaction to.
    move_to: SubPool,
    /// Current state of the inserted tx.
    state: TxState,
    /// The transaction that was replaced by this.
    replaced_tx: Option<(Arc<ValidPoolTransaction<T>>, SubPool)>,
    /// Additional updates to transactions affected by this change.
    updates: Vec<PoolUpdate>,
}

/// Sentinel 48-bit value indicating the blob fee cap did not fit inline (or is absent).
const BLOB_FEE_CAP_OVERFLOW: u64 = (1u64 << 48) - 1;

/// The internal transaction typed used by `AllTransactions` which also additional info used for
/// determining the current state of the transaction.
#[derive(Debug)]
pub(crate) struct PoolInternalTransaction<T: PoolTransaction> {
    /// The actual transaction object.
    pub(crate) transaction: Arc<ValidPoolTransaction<T>>,
    /// Cached transaction nonce for inline lookup and traversal.
    pub(crate) nonce: u64,
    /// Saturated `max_fee_per_gas` (`min(max_fee_per_gas, u64::MAX)`), exact for comparing
    /// against `base_fee: u64` without dereferencing `transaction`.
    pub(crate) max_fee_per_gas_sat: u64,
    /// The `SubPool` that currently contains this transaction.
    pub(crate) subpool: SubPool,
    /// Keeps track of the current state of the transaction and therefore in which subpool it
    /// should reside
    pub(crate) state: TxState,
    /// Lower 16 bits of inline 48-bit `max_fee_per_blob_gas` (fits inside existing 6-byte pad).
    blob_fee_cap_hi: u16,
    /// Lower 32 bits of inline 48-bit `max_fee_per_blob_gas`.
    blob_fee_cap_lo: u32,
    /// Low and high 64 bits of an inline copy of `transaction.cost()` when it is below
    /// `u128::MAX` (the common case), so balance and cumulative-cost walks over a sender's
    /// transactions avoid dereferencing `transaction`; both `u64::MAX` means not cached.
    cost_lo: u64,
    cost_hi: u64,
    /// The total cost all transactions before this transaction.
    ///
    /// This is the combined `cost` of all transactions from the same sender that currently
    /// come before this transaction.
    pub(crate) cumulative_cost: U256,
}

// === impl PoolInternalTransaction ===

impl<T: PoolTransaction> PoolInternalTransaction<T> {
    #[inline]
    fn new_cached(
        transaction: Arc<ValidPoolTransaction<T>>,
        nonce: u64,
        max_fee_per_gas_sat: u64,
        packed_blob_fee: u64,
        subpool: SubPool,
        state: TxState,
        cumulative_cost: U256,
    ) -> Self {
        let &[lo, hi, l2, l3] = transaction.cost().as_limbs();
        // Costs of `u128::MAX` or more are not cached and keep the all-ones sentinel.
        let (cost_lo, cost_hi) = if (l2 | l3) == 0 { (lo, hi) } else { (u64::MAX, u64::MAX) };
        Self {
            transaction,
            nonce,
            max_fee_per_gas_sat,
            subpool,
            state,
            blob_fee_cap_hi: (packed_blob_fee >> 32) as u16,
            blob_fee_cap_lo: packed_blob_fee as u32,
            cost_lo,
            cost_hi,
            cumulative_cost,
        }
    }

    /// Returns `transaction.cost()`, from the inline copy when it is cached.
    #[inline]
    fn cost(&self) -> U256 {
        if (self.cost_lo & self.cost_hi) == u64::MAX {
            *self.transaction.cost()
        } else {
            U256::from_limbs([self.cost_lo, self.cost_hi, 0, 0])
        }
    }

    #[inline]
    const fn blob_fee_cap_inline(&self) -> u64 {
        ((self.blob_fee_cap_hi as u64) << 32) | (self.blob_fee_cap_lo as u64)
    }

    fn next_cumulative_cost(&self) -> U256 {
        self.cumulative_cost + self.cost()
    }
}

/// Stores relevant context about a sender.
#[derive(Debug, Clone, Default)]
pub(crate) struct SenderInfo {
    /// current nonce of the sender.
    pub(crate) state_nonce: u64,
    /// Balance of the sender at the current point.
    pub(crate) balance: U256,
}

// === impl SenderInfo ===

#[cfg(test)]
impl SenderInfo {
    /// Updates the info with the new values.
    const fn update(&mut self, state_nonce: u64, balance: U256) {
        *self = Self { state_nonce, balance };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_utils::{MockOrdering, MockTransaction, MockTransactionFactory, MockTransactionSet},
        traits::TransactionOrigin,
        SubPoolLimit,
    };
    use alloy_consensus::{Transaction, TxType};
    use alloy_primitives::address;

    #[test]
    fn test_insert_blob() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip4844().inc_price().inc_limit();
        let valid_tx = f.validated(tx);
        let InsertOk { updates, replaced_tx, move_to, state, .. } =
            pool.insert_tx(valid_tx.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert!(updates.is_empty());
        assert!(replaced_tx.is_none());
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(state.contains(TxState::ENOUGH_BALANCE));
        assert!(state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(move_to, SubPool::Pending);

        let inserted = pool.get(&valid_tx.transaction_id).unwrap();
        assert_eq!(inserted.subpool, SubPool::Pending);
    }

    #[test]
    fn test_blob_head_replacement_overdraft() {
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();

        // `with_gas_limit` recomputes the cost after the fee setters
        let head = MockTransaction::eip4844()
            .with_max_fee(100)
            .with_priority_fee(100)
            .with_nonce(on_chain_nonce)
            .with_gas_limit(10);
        let child = head.next();
        let head_id = f.validated(head.clone()).transaction_id;
        let child_id = f.validated(child.clone()).transaction_id;
        assert_eq!(*head.cost(), U256::from(1_000));

        // both fit the balance
        let on_chain_balance = U256::from(4_500);
        pool.insert_tx(f.validated(head.clone()), on_chain_balance, on_chain_nonce).unwrap();
        pool.insert_tx(f.validated(child), on_chain_balance, on_chain_nonce).unwrap();
        assert_eq!(pool.get(&child_id).unwrap().subpool, SubPool::Pending);

        // the replacement fits the balance on its own, but not together with the child
        let blob_fee = 3 * head.max_fee_per_blob_gas().unwrap();
        let replacement = head
            .rng_hash()
            .with_max_fee(400)
            .with_priority_fee(400)
            .with_blob_fee(blob_fee)
            .with_gas_limit(10);
        assert_eq!(*replacement.cost(), U256::from(4_000));
        let err =
            pool.insert_tx(f.validated(replacement), on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::Overdraft { .. }), "{err:?}");

        // nothing changed
        assert_eq!(pool.get(&head_id).unwrap().transaction.cost(), &U256::from(1_000));
        assert_eq!(pool.get(&child_id).unwrap().subpool, SubPool::Pending);
        assert!(pool.get(&child_id).unwrap().state.contains(TxState::ENOUGH_BALANCE));
    }

    #[test]
    fn test_insert_blob_not_enough_blob_fee() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        pool.pending_fees.blob_fee = 10_000_000;
        let tx = MockTransaction::eip4844().inc_price().inc_limit();
        pool.pending_fees.blob_fee = tx.max_fee_per_blob_gas().unwrap() + 1;
        let valid_tx = f.validated(tx);
        let InsertOk { state, .. } =
            pool.insert_tx(valid_tx.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(!state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));

        let _ = pool.get(&valid_tx.transaction_id).unwrap();
    }

    #[test]
    fn test_valid_tx_with_decreasing_blob_fee() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        pool.pending_fees.blob_fee = 10_000_000;
        let tx = MockTransaction::eip4844().inc_price().inc_limit();

        pool.pending_fees.blob_fee = tx.max_fee_per_blob_gas().unwrap() + 1;
        let valid_tx = f.validated(tx.clone());
        let InsertOk { state, .. } =
            pool.insert_tx(valid_tx.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(!state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));

        let _ = pool.get(&valid_tx.transaction_id).unwrap();
        pool.remove_transaction(&valid_tx.transaction_id);

        pool.pending_fees.blob_fee = tx.max_fee_per_blob_gas().unwrap();
        let InsertOk { state, .. } =
            pool.insert_tx(valid_tx.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
    }

    #[test]
    fn test_demote_valid_tx_with_increasing_blob_fee() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());
        let tx = MockTransaction::eip4844().inc_price().inc_limit();

        // set block info so the tx is initially underpriced w.r.t. blob fee
        let mut block_info = pool.block_info();
        block_info.pending_blob_fee = Some(tx.max_fee_per_blob_gas().unwrap());
        pool.set_block_info(block_info);

        let validated = f.validated(tx.clone());
        let id = *validated.id();
        pool.add_transaction(validated, on_chain_balance, on_chain_nonce, None).unwrap();

        // assert pool lengths
        assert!(pool.blob_pool.is_empty());
        assert_eq!(pool.pending_pool.len(), 1);

        // check tx state and derived subpool
        let internal_tx = pool.all_transactions.get(&id).unwrap();
        assert!(internal_tx.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(internal_tx.subpool, SubPool::Pending);

        // set block info so the pools are updated
        block_info.pending_blob_fee = Some(tx.max_fee_per_blob_gas().unwrap() + 1);
        pool.set_block_info(block_info);

        // check that the tx is promoted
        let internal_tx = pool.all_transactions.get(&id).unwrap();
        assert!(!internal_tx.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(internal_tx.subpool, SubPool::Blob);

        // make sure the blob transaction was promoted into the pending pool
        assert_eq!(pool.blob_pool.len(), 1);
        assert!(pool.pending_pool.is_empty());
    }

    #[test]
    fn test_promote_valid_tx_with_decreasing_blob_fee() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());
        let tx = MockTransaction::eip4844().inc_price().inc_limit();

        // set block info so the tx is initially underpriced w.r.t. blob fee
        let mut block_info = pool.block_info();
        block_info.pending_blob_fee = Some(tx.max_fee_per_blob_gas().unwrap() + 1);
        pool.set_block_info(block_info);

        let validated = f.validated(tx.clone());
        let id = *validated.id();
        pool.add_transaction(validated, on_chain_balance, on_chain_nonce, None).unwrap();

        // assert pool lengths
        assert!(pool.pending_pool.is_empty());
        assert_eq!(pool.blob_pool.len(), 1);

        // check tx state and derived subpool
        let internal_tx = pool.all_transactions.get(&id).unwrap();
        assert!(!internal_tx.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(internal_tx.subpool, SubPool::Blob);

        // set block info so the pools are updated
        block_info.pending_blob_fee = Some(tx.max_fee_per_blob_gas().unwrap());
        pool.set_block_info(block_info);

        // check that the tx is promoted
        let internal_tx = pool.all_transactions.get(&id).unwrap();
        assert!(internal_tx.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(internal_tx.subpool, SubPool::Pending);

        // make sure the blob transaction was promoted into the pending pool
        assert_eq!(pool.pending_pool.len(), 1);
        assert!(pool.blob_pool.is_empty());
    }

    #[test]
    fn test_queued_count_includes_blob_pool() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());
        let tx = MockTransaction::eip4844().inc_price().inc_limit();

        // set block info so the tx is underpriced w.r.t. blob fee and lands in the blob pool
        let mut block_info = pool.block_info();
        block_info.pending_blob_fee = Some(tx.max_fee_per_blob_gas().unwrap() + 1);
        pool.set_block_info(block_info);

        let validated = f.validated(tx);
        pool.add_transaction(validated, on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(pool.blob_pool.len(), 1);
        assert!(pool.pending_pool.is_empty());

        // blob pool transactions are parked and must be reported as queued
        assert_eq!(pool.queued_transactions_count(), 1);
    }

    /// A struct representing a txpool promotion test instance
    #[derive(Debug, PartialEq, Eq, Clone, Hash)]
    struct PromotionTest {
        /// The basefee at the start of the test
        basefee: u64,
        /// The blobfee at the start of the test
        blobfee: u128,
        /// The subpool at the start of the test
        subpool: SubPool,
        /// The basefee update
        basefee_update: u64,
        /// The blobfee update
        blobfee_update: u128,
        /// The subpool after the update
        new_subpool: SubPool,
    }

    impl PromotionTest {
        /// Returns the test case for the opposite update
        const fn opposite(&self) -> Self {
            Self {
                basefee: self.basefee_update,
                blobfee: self.blobfee_update,
                subpool: self.new_subpool,
                blobfee_update: self.blobfee,
                basefee_update: self.basefee,
                new_subpool: self.subpool,
            }
        }

        fn assert_subpool_lengths<T: TransactionOrdering>(
            &self,
            pool: &TxPool<T>,
            failure_message: String,
            check_subpool: SubPool,
        ) {
            match check_subpool {
                SubPool::Blob => {
                    assert_eq!(pool.blob_pool.len(), 1, "{failure_message}");
                    assert!(pool.pending_pool.is_empty(), "{failure_message}");
                    assert!(pool.basefee_pool.is_empty(), "{failure_message}");
                    assert!(pool.queued_pool.is_empty(), "{failure_message}");
                }
                SubPool::Pending => {
                    assert!(pool.blob_pool.is_empty(), "{failure_message}");
                    assert_eq!(pool.pending_pool.len(), 1, "{failure_message}");
                    assert!(pool.basefee_pool.is_empty(), "{failure_message}");
                    assert!(pool.queued_pool.is_empty(), "{failure_message}");
                }
                SubPool::BaseFee => {
                    assert!(pool.blob_pool.is_empty(), "{failure_message}");
                    assert!(pool.pending_pool.is_empty(), "{failure_message}");
                    assert_eq!(pool.basefee_pool.len(), 1, "{failure_message}");
                    assert!(pool.queued_pool.is_empty(), "{failure_message}");
                }
                SubPool::Queued => {
                    assert!(pool.blob_pool.is_empty(), "{failure_message}");
                    assert!(pool.pending_pool.is_empty(), "{failure_message}");
                    assert!(pool.basefee_pool.is_empty(), "{failure_message}");
                    assert_eq!(pool.queued_pool.len(), 1, "{failure_message}");
                }
            }
        }

        /// Runs an assertion on the provided pool, ensuring that the transaction is in the correct
        /// subpool based on the starting condition of the test, assuming the pool contains only a
        /// single transaction.
        fn assert_single_tx_starting_subpool<T: TransactionOrdering>(&self, pool: &TxPool<T>) {
            self.assert_subpool_lengths(
                pool,
                format!("pool length check failed at start of test: {self:?}"),
                self.subpool,
            );
        }

        /// Runs an assertion on the provided pool, ensuring that the transaction is in the correct
        /// subpool based on the ending condition of the test, assuming the pool contains only a
        /// single transaction.
        fn assert_single_tx_ending_subpool<T: TransactionOrdering>(&self, pool: &TxPool<T>) {
            self.assert_subpool_lengths(
                pool,
                format!("pool length check failed at end of test: {self:?}"),
                self.new_subpool,
            );
        }
    }

    #[test]
    fn test_promote_blob_tx_with_both_pending_fee_updates() {
        // this exhaustively tests all possible promotion scenarios for a single transaction moving
        // between the blob and pending pool
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let tx = MockTransaction::eip4844().inc_price().inc_limit();

        let max_fee_per_blob_gas = tx.max_fee_per_blob_gas().unwrap();
        let max_fee_per_gas = tx.max_fee_per_gas() as u64;

        // These are all _promotion_ tests or idempotent tests.
        let mut expected_promotions = vec![
            PromotionTest {
                blobfee: max_fee_per_blob_gas + 1,
                basefee: max_fee_per_gas + 1,
                subpool: SubPool::Blob,
                blobfee_update: max_fee_per_blob_gas + 1,
                basefee_update: max_fee_per_gas + 1,
                new_subpool: SubPool::Blob,
            },
            PromotionTest {
                blobfee: max_fee_per_blob_gas + 1,
                basefee: max_fee_per_gas + 1,
                subpool: SubPool::Blob,
                blobfee_update: max_fee_per_blob_gas,
                basefee_update: max_fee_per_gas + 1,
                new_subpool: SubPool::Blob,
            },
            PromotionTest {
                blobfee: max_fee_per_blob_gas + 1,
                basefee: max_fee_per_gas + 1,
                subpool: SubPool::Blob,
                blobfee_update: max_fee_per_blob_gas + 1,
                basefee_update: max_fee_per_gas,
                new_subpool: SubPool::Blob,
            },
            PromotionTest {
                blobfee: max_fee_per_blob_gas + 1,
                basefee: max_fee_per_gas + 1,
                subpool: SubPool::Blob,
                blobfee_update: max_fee_per_blob_gas,
                basefee_update: max_fee_per_gas,
                new_subpool: SubPool::Pending,
            },
            PromotionTest {
                blobfee: max_fee_per_blob_gas,
                basefee: max_fee_per_gas + 1,
                subpool: SubPool::Blob,
                blobfee_update: max_fee_per_blob_gas,
                basefee_update: max_fee_per_gas,
                new_subpool: SubPool::Pending,
            },
            PromotionTest {
                blobfee: max_fee_per_blob_gas + 1,
                basefee: max_fee_per_gas,
                subpool: SubPool::Blob,
                blobfee_update: max_fee_per_blob_gas,
                basefee_update: max_fee_per_gas,
                new_subpool: SubPool::Pending,
            },
            PromotionTest {
                blobfee: max_fee_per_blob_gas,
                basefee: max_fee_per_gas,
                subpool: SubPool::Pending,
                blobfee_update: max_fee_per_blob_gas,
                basefee_update: max_fee_per_gas,
                new_subpool: SubPool::Pending,
            },
        ];

        // extend the test cases with reversed updates - this will add all _demotion_ tests
        let reversed = expected_promotions.iter().map(|test| test.opposite()).collect::<Vec<_>>();
        expected_promotions.extend(reversed);

        // dedup the test cases
        let expected_promotions = expected_promotions.into_iter().collect::<HashSet<_>>();

        for promotion_test in &expected_promotions {
            let mut pool = TxPool::new(MockOrdering::default(), Default::default());

            // set block info so the tx is initially underpriced w.r.t. blob fee
            let mut block_info = pool.block_info();

            block_info.pending_blob_fee = Some(promotion_test.blobfee);
            block_info.pending_basefee = promotion_test.basefee;
            pool.set_block_info(block_info);

            let validated = f.validated(tx.clone());
            let id = *validated.id();
            pool.add_transaction(validated, on_chain_balance, on_chain_nonce, None).unwrap();

            // assert pool lengths
            promotion_test.assert_single_tx_starting_subpool(&pool);

            // check tx state and derived subpool, it should not move into the blob pool
            let internal_tx = pool.all_transactions.get(&id).unwrap();
            assert_eq!(
                internal_tx.subpool, promotion_test.subpool,
                "Subpools do not match at start of test: {promotion_test:?}"
            );

            // set block info with new base fee
            block_info.pending_basefee = promotion_test.basefee_update;
            block_info.pending_blob_fee = Some(promotion_test.blobfee_update);
            pool.set_block_info(block_info);

            // check tx state and derived subpool, it should not move into the blob pool
            let internal_tx = pool.all_transactions.get(&id).unwrap();
            assert_eq!(
                internal_tx.subpool, promotion_test.new_subpool,
                "Subpools do not match at end of test: {promotion_test:?}"
            );

            // assert new pool lengths
            promotion_test.assert_single_tx_ending_subpool(&pool);
        }
    }

    #[test]
    fn test_insert_pending() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip1559().inc_price().inc_limit();
        let valid_tx = f.validated(tx);
        let InsertOk { updates, replaced_tx, move_to, state, .. } =
            pool.insert_tx(valid_tx.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert!(updates.is_empty());
        assert!(replaced_tx.is_none());
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(state.contains(TxState::ENOUGH_BALANCE));
        assert_eq!(move_to, SubPool::Pending);

        let inserted = pool.get(&valid_tx.transaction_id).unwrap();
        assert_eq!(inserted.subpool, SubPool::Pending);
    }

    #[test]
    fn test_simple_insert() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let mut tx = MockTransaction::eip1559().inc_price().inc_limit();
        tx.set_priority_fee(100);
        tx.set_max_fee(100);
        let valid_tx = f.validated(tx.clone());
        let InsertOk { updates, replaced_tx, move_to, state, .. } =
            pool.insert_tx(valid_tx.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert!(updates.is_empty());
        assert!(replaced_tx.is_none());
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(!state.contains(TxState::ENOUGH_BALANCE));
        assert_eq!(move_to, SubPool::Queued);

        assert_eq!(pool.len(), 1);
        assert!(pool.contains(valid_tx.hash()));
        let expected_state = TxState::ENOUGH_FEE_CAP_BLOCK | TxState::NO_NONCE_GAPS;
        let inserted = pool.get(valid_tx.id()).unwrap();
        assert!(inserted.state.intersects(expected_state));

        // insert the same tx again
        let res = pool.insert_tx(valid_tx, on_chain_balance, on_chain_nonce);
        res.unwrap_err();
        assert_eq!(pool.len(), 1);

        let valid_tx = f.validated(tx.next());
        let InsertOk { updates, replaced_tx, move_to, state, .. } =
            pool.insert_tx(valid_tx.clone(), on_chain_balance, on_chain_nonce).unwrap();

        assert!(updates.is_empty());
        assert!(replaced_tx.is_none());
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(!state.contains(TxState::ENOUGH_BALANCE));
        assert_eq!(move_to, SubPool::Queued);

        assert!(pool.contains(valid_tx.hash()));
        assert_eq!(pool.len(), 2);
        let inserted = pool.get(valid_tx.id()).unwrap();
        assert!(inserted.state.intersects(expected_state));
    }

    #[test]
    // Test that on_canonical_state_change doesn't double-process transactions
    // when both fee and account updates would affect the same transaction
    fn test_on_canonical_state_change_no_double_processing() {
        let mut tx_factory = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        // Setup: Create a sender with a transaction in basefee pool
        let tx = MockTransaction::eip1559().with_gas_price(50).with_gas_limit(30_000);
        let sender = tx.sender();

        // Set high base fee initially
        let mut block_info = pool.block_info();
        block_info.pending_basefee = 100;
        pool.set_block_info(block_info);

        let validated = tx_factory.validated(tx);
        pool.add_transaction(validated, U256::from(10_000_000), 0, None).unwrap();

        // Get sender_id after the transaction has been added
        let sender_id = tx_factory.ids.sender_id(&sender).unwrap();

        assert_eq!(pool.basefee_pool.len(), 1);
        assert_eq!(pool.pending_pool.len(), 0);

        // Now simulate a canonical state change with:
        // 1. Lower base fee (would promote tx)
        // 2. Account balance update (would also evaluate tx)
        block_info.pending_basefee = 40;

        let mut changed_senders = FxHashMap::default();
        changed_senders.insert(
            sender_id,
            SenderInfo {
                state_nonce: 0,
                balance: U256::from(20_000_000), // Increased balance
            },
        );

        let outcome = pool.on_canonical_state_change(
            block_info,
            vec![], // no mined transactions
            changed_senders,
            PoolUpdateKind::Commit,
        );

        // Transaction should be promoted exactly once
        assert_eq!(pool.pending_pool.len(), 1, "Transaction should be in pending pool");
        assert_eq!(pool.basefee_pool.len(), 0, "Transaction should not be in basefee pool");
        assert_eq!(outcome.promoted.len(), 1, "Should report exactly one promotion");
    }

    #[test]
    // Regression test: ensure we don't double-count promotions when base fee
    // decreases and account is updated. This test would fail before the fix.
    fn test_canonical_state_change_with_basefee_update_regression() {
        let mut tx_factory = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        // Create transactions from different senders to test independently
        let sender_balance = U256::from(100_000_000);

        // Sender 1: tx will be promoted (gas price 60 > new base fee 50)
        let tx1 =
            MockTransaction::eip1559().with_gas_price(60).with_gas_limit(21_000).with_nonce(0);
        let sender1 = tx1.sender();

        // Sender 2: tx will be promoted (gas price 55 > new base fee 50)
        let tx2 =
            MockTransaction::eip1559().with_gas_price(55).with_gas_limit(21_000).with_nonce(0);
        let sender2 = tx2.sender();

        // Sender 3: tx will NOT be promoted (gas price 45 < new base fee 50)
        let tx3 =
            MockTransaction::eip1559().with_gas_price(45).with_gas_limit(21_000).with_nonce(0);
        let sender3 = tx3.sender();

        // Set high initial base fee (all txs will go to basefee pool)
        let mut block_info = pool.block_info();
        block_info.pending_basefee = 70;
        pool.set_block_info(block_info);

        // Add all transactions
        let validated1 = tx_factory.validated(tx1);
        let validated2 = tx_factory.validated(tx2);
        let validated3 = tx_factory.validated(tx3);

        pool.add_transaction(validated1, sender_balance, 0, None).unwrap();
        pool.add_transaction(validated2, sender_balance, 0, None).unwrap();
        pool.add_transaction(validated3, sender_balance, 0, None).unwrap();

        let sender1_id = tx_factory.ids.sender_id(&sender1).unwrap();
        let sender2_id = tx_factory.ids.sender_id(&sender2).unwrap();
        let sender3_id = tx_factory.ids.sender_id(&sender3).unwrap();

        // All should be in basefee pool initially
        assert_eq!(pool.basefee_pool.len(), 3, "All txs should be in basefee pool");
        assert_eq!(pool.pending_pool.len(), 0, "No txs should be in pending pool");

        // Now decrease base fee to 50 - this should promote tx1 and tx2 (prices 60 and 55)
        // but not tx3 (price 45)
        block_info.pending_basefee = 50;

        // Update all senders' balances (simulating account state changes)
        let mut changed_senders = FxHashMap::default();
        changed_senders.insert(
            sender1_id,
            SenderInfo { state_nonce: 0, balance: sender_balance + U256::from(1000) },
        );
        changed_senders.insert(
            sender2_id,
            SenderInfo { state_nonce: 0, balance: sender_balance + U256::from(1000) },
        );
        changed_senders.insert(
            sender3_id,
            SenderInfo { state_nonce: 0, balance: sender_balance + U256::from(1000) },
        );

        let outcome = pool.on_canonical_state_change(
            block_info,
            vec![],
            changed_senders,
            PoolUpdateKind::Commit,
        );

        // Check final state
        assert_eq!(pool.pending_pool.len(), 2, "tx1 and tx2 should be promoted");
        assert_eq!(pool.basefee_pool.len(), 1, "tx3 should remain in basefee");

        // CRITICAL: Should report exactly 2 promotions, not 4 (which would happen with
        // double-processing)
        assert_eq!(
            outcome.promoted.len(),
            2,
            "Should report exactly 2 promotions, not double-counted"
        );

        // Verify the correct transactions were promoted
        let promoted_prices: Vec<u128> =
            outcome.promoted.iter().map(|tx| tx.max_fee_per_gas()).collect();
        assert!(promoted_prices.contains(&60));
        assert!(promoted_prices.contains(&55));
    }

    #[test]
    fn test_basefee_decrease_with_empty_senders() {
        // Test that fee promotions still occur when basefee decreases
        // even with no changed_senders
        let mut tx_factory = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        // Create transaction that will be promoted when fee drops
        let tx = MockTransaction::eip1559().with_gas_price(60).with_gas_limit(21_000);

        // Set high initial base fee
        let mut block_info = pool.block_info();
        block_info.pending_basefee = 100;
        pool.set_block_info(block_info);

        // Add transaction - should go to basefee pool
        let validated = tx_factory.validated(tx);
        pool.add_transaction(validated, U256::from(10_000_000), 0, None).unwrap();

        assert_eq!(pool.basefee_pool.len(), 1);
        assert_eq!(pool.pending_pool.len(), 0);

        // Decrease base fee with NO changed senders
        block_info.pending_basefee = 50;
        let outcome = pool.on_canonical_state_change(
            block_info,
            vec![],
            FxHashMap::default(), // Empty changed_senders!
            PoolUpdateKind::Commit,
        );

        // Transaction should still be promoted by fee-driven logic
        assert_eq!(pool.pending_pool.len(), 1, "Fee decrease should promote tx");
        assert_eq!(pool.basefee_pool.len(), 0);
        assert_eq!(outcome.promoted.len(), 1, "Should report promotion from fee update");
    }

    #[test]
    fn test_basefee_decrease_account_makes_unfundable() {
        // Test that when basefee decreases but account update makes tx unfundable,
        // we don't get transient promote-then-discard double counting
        let mut tx_factory = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx = MockTransaction::eip1559().with_gas_price(60).with_gas_limit(21_000);
        let sender = tx.sender();

        // High initial base fee
        let mut block_info = pool.block_info();
        block_info.pending_basefee = 100;
        pool.set_block_info(block_info);

        let validated = tx_factory.validated(tx);
        pool.add_transaction(validated, U256::from(10_000_000), 0, None).unwrap();
        let sender_id = tx_factory.ids.sender_id(&sender).unwrap();

        assert_eq!(pool.basefee_pool.len(), 1);

        // Decrease base fee (would normally promote) but also drain account
        block_info.pending_basefee = 50;
        let mut changed_senders = FxHashMap::default();
        changed_senders.insert(
            sender_id,
            SenderInfo {
                state_nonce: 0,
                balance: U256::from(100), // Too low to pay for gas!
            },
        );

        let outcome = pool.on_canonical_state_change(
            block_info,
            vec![],
            changed_senders,
            PoolUpdateKind::Commit,
        );

        // With insufficient balance, transaction goes to queued pool
        assert_eq!(pool.pending_pool.len(), 0, "Unfunded tx should not be in pending");
        assert_eq!(pool.basefee_pool.len(), 0, "Tx no longer in basefee pool");
        assert_eq!(pool.queued_pool.len(), 1, "Unfunded tx should be in queued pool");

        // Transaction is not removed, just moved to queued
        let tx_count = pool.all_transactions.len();
        assert_eq!(tx_count, 1, "Transaction should still be in pool (in queued)");

        assert_eq!(outcome.promoted.len(), 0, "Should not report promotion");
        assert_eq!(outcome.discarded.len(), 0, "Queued tx is not reported as discarded");
    }

    #[test]
    fn insert_already_imported() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());
        let tx = MockTransaction::eip1559().inc_price().inc_limit();
        let tx = f.validated(tx);
        pool.add_transaction(tx.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        match pool.add_transaction(tx, on_chain_balance, on_chain_nonce, None).unwrap_err().kind {
            PoolErrorKind::AlreadyImported => {}
            _ => unreachable!(),
        }
    }

    #[test]
    fn insert_replace() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip1559().inc_price().inc_limit();
        let first = f.validated(tx.clone());
        let _ = pool.insert_tx(first.clone(), on_chain_balance, on_chain_nonce).unwrap();
        let replacement = f.validated(tx.rng_hash().inc_price());
        let InsertOk { updates, replaced_tx, .. } =
            pool.insert_tx(replacement.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert!(updates.is_empty());
        let replaced = replaced_tx.unwrap();
        assert_eq!(replaced.0.hash(), first.hash());

        // ensure replaced tx is fully removed
        assert!(!pool.contains(first.hash()));
        assert!(pool.contains(replacement.hash()));
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn insert_replace_txpool() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::mock();

        let tx = MockTransaction::eip1559().inc_price().inc_limit();
        let first = f.validated(tx.clone());
        let first_added =
            pool.add_transaction(first, on_chain_balance, on_chain_nonce, None).unwrap();
        let replacement = f.validated(tx.rng_hash().inc_price());
        let replacement_added = pool
            .add_transaction(replacement.clone(), on_chain_balance, on_chain_nonce, None)
            .unwrap();

        // // ensure replaced tx removed
        assert!(!pool.contains(first_added.hash()));
        // but the replacement is still there
        assert!(pool.subpool_contains(replacement_added.subpool(), replacement_added.id()));

        assert!(pool.contains(replacement.hash()));
        let size = pool.size();
        assert_eq!(size.total, 1);
        size.assert_invariants();
    }

    #[test]
    fn insert_replace_underpriced() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip1559().inc_price().inc_limit();
        let first = f.validated(tx.clone());
        let _res = pool.insert_tx(first, on_chain_balance, on_chain_nonce);
        let mut replacement = f.validated(tx.rng_hash());
        replacement.transaction = replacement.transaction.decr_price();
        let err = pool.insert_tx(replacement, on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::Underpriced { .. }));
    }

    #[test]
    fn insert_replace_underpriced_not_enough_bump() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let mut tx = MockTransaction::eip1559().inc_price().inc_limit();
        tx.set_priority_fee(100);
        tx.set_max_fee(100);
        let first = f.validated(tx.clone());
        let _ = pool.insert_tx(first.clone(), on_chain_balance, on_chain_nonce).unwrap();
        let mut replacement = f.validated(tx.rng_hash().inc_price());

        // a price bump of 9% is not enough for a default min price bump of 10%
        replacement.transaction.set_priority_fee(109);
        replacement.transaction.set_max_fee(109);
        let err =
            pool.insert_tx(replacement.clone(), on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::Underpriced { .. }));
        // ensure first tx is not removed
        assert!(pool.contains(first.hash()));
        assert_eq!(pool.len(), 1);

        // should also fail if the bump in max fee is not enough
        replacement.transaction.set_priority_fee(110);
        replacement.transaction.set_max_fee(109);
        let err =
            pool.insert_tx(replacement.clone(), on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::Underpriced { .. }));
        assert!(pool.contains(first.hash()));
        assert_eq!(pool.len(), 1);

        // should also fail if the bump in priority fee is not enough
        replacement.transaction.set_priority_fee(109);
        replacement.transaction.set_max_fee(110);
        let err = pool.insert_tx(replacement, on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::Underpriced { .. }));
        assert!(pool.contains(first.hash()));
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn insert_replace_underpriced_rounds_up_minimum_bump() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions {
            inner: AllTxInner { minimal_protocol_basefee: 0, ..Default::default() },
            ..Default::default()
        };
        let mut tx = MockTransaction::eip1559().inc_price().inc_limit();
        tx.set_priority_fee(1);
        tx.set_max_fee(1);

        let first = f.validated(tx.clone());
        let _ = pool.insert_tx(first.clone(), on_chain_balance, on_chain_nonce).unwrap();

        let mut replacement = f.validated(tx.rng_hash().inc_price());
        replacement.transaction.set_priority_fee(1);
        replacement.transaction.set_max_fee(2);
        let err =
            pool.insert_tx(replacement.clone(), on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::Underpriced { .. }));
        assert!(pool.contains(first.hash()));
        assert_eq!(pool.len(), 1);

        replacement.transaction.set_priority_fee(2);
        replacement.transaction.set_max_fee(2);
        let replaced = pool.insert_tx(replacement, on_chain_balance, on_chain_nonce).unwrap();
        assert!(replaced.replaced_tx.is_some());
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn insert_conflicting_type_normal_to_blob() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip1559().inc_price().inc_limit();
        let first = f.validated(tx.clone());
        pool.insert_tx(first, on_chain_balance, on_chain_nonce).unwrap();
        let tx = MockTransaction::eip4844().set_sender(tx.sender()).inc_price_by(100).inc_limit();
        let blob = f.validated(tx);
        let err = pool.insert_tx(blob, on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::TxTypeConflict { .. }), "{err:?}");
    }

    #[test]
    fn insert_conflicting_type_blob_to_normal() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip4844().inc_price().inc_limit();
        let first = f.validated(tx.clone());
        pool.insert_tx(first, on_chain_balance, on_chain_nonce).unwrap();
        let tx = MockTransaction::eip1559().set_sender(tx.sender()).inc_price_by(100).inc_limit();
        let tx = f.validated(tx);
        let err = pool.insert_tx(tx, on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::TxTypeConflict { .. }), "{err:?}");
    }

    // insert nonce then nonce - 1
    #[test]
    fn insert_previous() {
        let on_chain_balance = U256::ZERO;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip1559().inc_nonce().inc_price().inc_limit();
        let first = f.validated(tx.clone());
        let _res = pool.insert_tx(first.clone(), on_chain_balance, on_chain_nonce);

        let first_in_pool = pool.get(first.id()).unwrap();

        // has nonce gap
        assert!(!first_in_pool.state.contains(TxState::NO_NONCE_GAPS));

        let prev = f.validated(tx.prev());
        let InsertOk { updates, replaced_tx, state, move_to, .. } =
            pool.insert_tx(prev, on_chain_balance, on_chain_nonce).unwrap();

        // no updates since still in queued pool
        assert!(updates.is_empty());
        assert!(replaced_tx.is_none());
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert_eq!(move_to, SubPool::Queued);

        let first_in_pool = pool.get(first.id()).unwrap();
        // has non nonce gap
        assert!(first_in_pool.state.contains(TxState::NO_NONCE_GAPS));
    }

    // insert nonce then nonce - 1
    #[test]
    fn insert_with_updates() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let tx = MockTransaction::eip1559().inc_nonce().set_gas_price(100).inc_limit();
        let first = f.validated(tx.clone());
        let _res = pool.insert_tx(first.clone(), on_chain_balance, on_chain_nonce).unwrap();

        let first_in_pool = pool.get(first.id()).unwrap();
        // has nonce gap
        assert!(!first_in_pool.state.contains(TxState::NO_NONCE_GAPS));
        assert_eq!(SubPool::Queued, first_in_pool.subpool);

        let prev = f.validated(tx.prev());
        let InsertOk { updates, replaced_tx, state, move_to, .. } =
            pool.insert_tx(prev, on_chain_balance, on_chain_nonce).unwrap();

        // updated previous tx
        assert_eq!(updates.len(), 1);
        assert!(replaced_tx.is_none());
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert_eq!(move_to, SubPool::Pending);

        let first_in_pool = pool.get(first.id()).unwrap();
        // has non nonce gap
        assert!(first_in_pool.state.contains(TxState::NO_NONCE_GAPS));
        assert_eq!(SubPool::Pending, first_in_pool.subpool);
    }

    #[test]
    fn insert_previous_blocking() {
        let on_chain_balance = U256::from(1_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        pool.pending_fees.base_fee = pool.minimal_protocol_basefee.checked_add(1).unwrap();
        let tx = MockTransaction::eip1559().inc_nonce().inc_limit();
        let first = f.validated(tx.clone());

        let _res = pool.insert_tx(first.clone(), on_chain_balance, on_chain_nonce);

        let first_in_pool = pool.get(first.id()).unwrap();

        assert!(tx.get_gas_price() < pool.pending_fees.base_fee as u128);
        // has nonce gap
        assert!(!first_in_pool.state.contains(TxState::NO_NONCE_GAPS));

        let prev = f.validated(tx.prev());
        let InsertOk { updates, replaced_tx, state, move_to, .. } =
            pool.insert_tx(prev, on_chain_balance, on_chain_nonce).unwrap();

        assert!(!state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));
        // no updates since still in queued pool
        assert!(updates.is_empty());
        assert!(replaced_tx.is_none());
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert_eq!(move_to, SubPool::BaseFee);

        let first_in_pool = pool.get(first.id()).unwrap();
        // has non nonce gap
        assert!(first_in_pool.state.contains(TxState::NO_NONCE_GAPS));
    }

    #[test]
    fn rejects_spammer() {
        let on_chain_balance = U256::from(1_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();

        let mut tx = MockTransaction::eip1559();
        let unblocked_tx = tx.clone();
        for _ in 0..pool.max_account_slots {
            tx = tx.next();
            pool.insert_tx(f.validated(tx.clone()), on_chain_balance, on_chain_nonce).unwrap();
        }

        assert_eq!(
            pool.max_account_slots,
            pool.tx_count(f.ids.sender_id(tx.get_sender()).unwrap())
        );

        let err =
            pool.insert_tx(f.validated(tx.next()), on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::ExceededSenderTransactionsCapacity { .. }));

        assert!(pool
            .insert_tx(f.validated(unblocked_tx), on_chain_balance, on_chain_nonce)
            .is_ok());
    }

    #[test]
    fn replace_at_sender_capacity() {
        let on_chain_balance = U256::from(1_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();

        let mut tx = MockTransaction::eip1559().with_nonce(on_chain_nonce);
        pool.insert_tx(f.validated(tx.clone()), on_chain_balance, on_chain_nonce).unwrap();
        for _ in 1..pool.max_account_slots {
            tx = tx.next();
            pool.insert_tx(f.validated(tx.clone()), on_chain_balance, on_chain_nonce).unwrap();
        }
        let sender = f.ids.sender_id(tx.get_sender()).unwrap();
        assert_eq!(pool.tx_count(sender), pool.max_account_slots);

        // a fee-bumped replacement of the highest nonce does not change the sender's count
        let replacement = f.validated(tx.clone().rng_hash().inc_price_by(tx.get_gas_price()));
        let InsertOk { replaced_tx, .. } =
            pool.insert_tx(replacement.clone(), on_chain_balance, on_chain_nonce).unwrap();
        assert_eq!(replaced_tx.unwrap().0.hash(), tx.hash());
        assert!(!pool.contains(tx.hash()));
        assert!(pool.contains(replacement.hash()));
        assert_eq!(pool.tx_count(sender), pool.max_account_slots);

        // an underpriced replacement is still rejected as such
        let underpriced = f.validated(tx.clone().rng_hash());
        let err = pool.insert_tx(underpriced, on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::Underpriced { .. }));

        // a new nonce is still over capacity
        let err =
            pool.insert_tx(f.validated(tx.next()), on_chain_balance, on_chain_nonce).unwrap_err();
        assert!(matches!(err, InsertErr::ExceededSenderTransactionsCapacity { .. }));
    }

    #[test]
    fn allow_local_spamming() {
        let on_chain_balance = U256::from(1_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();

        let mut tx = MockTransaction::eip1559();
        for _ in 0..pool.max_account_slots {
            tx = tx.next();
            pool.insert_tx(
                f.validated_with_origin(TransactionOrigin::Local, tx.clone()),
                on_chain_balance,
                on_chain_nonce,
            )
            .unwrap();
        }

        assert_eq!(
            pool.max_account_slots,
            pool.tx_count(f.ids.sender_id(tx.get_sender()).unwrap())
        );

        pool.insert_tx(
            f.validated_with_origin(TransactionOrigin::Local, tx.next()),
            on_chain_balance,
            on_chain_nonce,
        )
        .unwrap();
    }

    #[test]
    fn reject_tx_over_gas_limit() {
        let on_chain_balance = U256::from(1_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();

        let tx = MockTransaction::eip1559().with_gas_limit(30_000_001);

        assert!(matches!(
            pool.insert_tx(f.validated(tx), on_chain_balance, on_chain_nonce),
            Err(InsertErr::TxGasLimitMoreThanAvailableBlockGas { .. })
        ));
    }

    #[test]
    fn test_tx_equal_gas_limit() {
        let on_chain_balance = U256::from(1_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();

        let tx = MockTransaction::eip1559().with_gas_limit(30_000_000);

        let InsertOk { state, .. } =
            pool.insert_tx(f.validated(tx), on_chain_balance, on_chain_nonce).unwrap();
        assert!(state.contains(TxState::NOT_TOO_MUCH_GAS));
    }

    #[test]
    fn full_update_sender_heuristic() {
        let mut pool = AllTransactions::<MockTransaction> {
            inner: AllTxInner { live_senders: FULL_UPDATE_MIN_SENDERS - 1, ..Default::default() },
            ..Default::default()
        };

        // Below the pool-size floor, only covering every live sender triggers a full update.
        assert!(!pool.should_update_all_senders(250));
        assert!(pool.should_update_all_senders(FULL_UPDATE_MIN_SENDERS - 1));

        pool.live_senders = FULL_UPDATE_MIN_SENDERS;

        // At the floor, one quarter of the live senders is the crossover.
        assert!(
            !pool.should_update_all_senders(FULL_UPDATE_MIN_SENDERS / FULL_UPDATE_SENDER_RATIO - 1)
        );
        assert!(pool.should_update_all_senders(FULL_UPDATE_MIN_SENDERS / FULL_UPDATE_SENDER_RATIO));
        assert!(pool.should_update_all_senders(FULL_UPDATE_MIN_SENDERS + 1));
    }

    #[test]
    fn changed_sender_update_matches_full_update() {
        let senders = [
            Address::with_last_byte(0x0a),
            Address::with_last_byte(0x0b),
            Address::with_last_byte(0x0c),
        ];
        let starting_nonces = [5, 11, 17];

        let build_pool = || {
            let mut f = MockTransactionFactory::default();
            let mut pool = AllTransactions::default();
            pool.pending_fees.base_fee = 1;

            for (sender, starting_nonce) in senders.into_iter().zip(starting_nonces) {
                for nonce in starting_nonce..starting_nonce + 3 {
                    let tx = MockTransaction::eip1559()
                        .with_sender(sender)
                        .with_nonce(nonce)
                        .inc_price_by(10)
                        .rng_hash();
                    pool.insert_tx(f.validated(tx), U256::from(1_000_000), starting_nonce).unwrap();
                }
            }

            // The fee differs from the initial marker, so this takes the all-transactions path.
            pool.update(&Default::default());
            let sender_ids = senders.map(|sender| f.ids.sender_id(&sender).unwrap());
            (pool, sender_ids)
        };

        let (mut changed_senders_only, sender_ids) = build_pool();
        let (mut full_update, full_update_sender_ids) = build_pool();
        assert_eq!(sender_ids, full_update_sender_ids);

        let mut changed = FxHashMap::default();
        changed.insert(
            sender_ids[0],
            SenderInfo { state_nonce: starting_nonces[0] + 1, balance: U256::from(1_000_000) },
        );
        changed.insert(
            sender_ids[1],
            SenderInfo { state_nonce: starting_nonces[1], balance: U256::ZERO },
        );

        let mut changed_sender_updates = changed_senders_only.update(&changed);
        // Force the reference pool through the all-transactions path with the same pending fees.
        full_update.last_full_update_fees.base_fee =
            full_update.last_full_update_fees.base_fee.saturating_add(1);
        let mut full_updates = full_update.update(&changed);

        let update_key = |update: &PoolUpdate| {
            let destination = match &update.destination {
                Destination::Discard => None,
                Destination::Pool(pool) => Some(*pool),
            };
            (update.id, update.current, destination)
        };
        changed_sender_updates.sort_unstable_by_key(|update| update.id);
        full_updates.sort_unstable_by_key(|update| update.id);
        assert_eq!(
            changed_sender_updates.iter().map(update_key).collect::<Vec<_>>(),
            full_updates.iter().map(update_key).collect::<Vec<_>>()
        );

        let metadata = |pool: &AllTransactions<MockTransaction>| {
            let mut entries =
                pool.by_sender
                    .values()
                    .flat_map(|entry| {
                        entry.txs.iter().map(|tx| {
                            (*tx.transaction.id(), tx.state, tx.subpool, tx.cumulative_cost)
                        })
                    })
                    .collect::<Vec<_>>();
            entries.sort_unstable_by_key(|(id, ..)| *id);
            entries
        };
        assert_eq!(metadata(&changed_senders_only), metadata(&full_update));
    }

    #[test]
    fn update_visits_every_sender_when_the_base_fee_moved() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx = MockTransaction::eip1559().inc_price_by(10);
        let validated = f.validated(tx.clone());
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        pool.all_transactions.update(&Default::default());
        assert!(pool
            .all_transactions
            .get(&id)
            .unwrap()
            .state
            .contains(TxState::ENOUGH_FEE_CAP_BLOCK));

        // raising the base fee past the tx must still reach it even though no account changed,
        // otherwise the fast path would leave a stale fee bit behind
        pool.all_transactions.pending_fees.base_fee = (tx.max_fee_per_gas() + 1) as u64;
        pool.all_transactions.update(&Default::default());

        assert!(
            !pool.all_transactions.get(&id).unwrap().state.contains(TxState::ENOUGH_FEE_CAP_BLOCK),
            "fee change was not applied to an unchanged sender"
        );
    }

    #[test]
    fn blob_fee_change_records_full_update() {
        let mut pool = AllTransactions::<MockTransaction>::default();
        pool.pending_fees.blob_fee += 1;

        pool.update(&Default::default());

        assert_eq!(pool.last_full_update_fees, pool.pending_fees);
    }

    #[test]
    fn gap_fill_rechecks_descendant_fee_eligibility() {
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let sender = Address::with_last_byte(0x0d);
        let balance = U256::MAX;

        pool.pending_fees.base_fee = 100;
        let descendant = MockTransaction::eip1559()
            .with_sender(sender)
            .with_nonce(1)
            .with_gas_limit(21_000)
            .with_max_fee(150)
            .with_priority_fee(1)
            .rng_hash();
        let descendant = f.validated(descendant);
        let descendant_id = *descendant.id();
        pool.insert_tx(descendant, balance, 0).unwrap();
        pool.update(&Default::default());

        // The fee increase cannot affect a nonce-gapped transaction yet, but closing its gap must
        // evaluate it against the current fee.
        pool.pending_fees.base_fee = 200;
        pool.update(&Default::default());
        assert!(pool.get(&descendant_id).unwrap().state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));

        let predecessor = MockTransaction::eip1559()
            .with_sender(sender)
            .with_nonce(0)
            .with_gas_limit(21_000)
            .with_max_fee(250)
            .with_priority_fee(1)
            .rng_hash();
        let InsertOk { move_to, .. } =
            pool.insert_tx(f.validated(predecessor), balance, 0).unwrap();

        assert_eq!(move_to, SubPool::Pending);
        let descendant = pool.get(&descendant_id).unwrap();
        assert_eq!(descendant.subpool, SubPool::BaseFee);
        assert!(!descendant.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));
        assert!(descendant.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
    }

    #[test]
    fn base_fee_update_unparks_all_descendants() {
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let sender = Address::with_last_byte(0x0e);
        let mut ids = Vec::new();

        pool.pending_fees.base_fee = 200;
        for nonce in 0..3 {
            let tx = MockTransaction::eip1559()
                .with_sender(sender)
                .with_nonce(nonce)
                .with_gas_limit(21_000)
                .with_max_fee(150)
                .with_priority_fee(1)
                .rng_hash();
            let tx = f.validated(tx);
            ids.push(*tx.id());
            pool.insert_tx(tx, U256::MAX, 0).unwrap();
        }

        pool.pending_fees.base_fee = 100;
        pool.update(&Default::default());

        for id in ids {
            assert_eq!(pool.get(&id).unwrap().subpool, SubPool::Pending);
        }
    }

    #[test]
    fn fee_update_keeps_descendants_of_underpriced_transaction_parked() {
        let mut f = MockTransactionFactory::default();
        let mut pool = AllTransactions::default();
        let sender = Address::with_last_byte(0x10);
        let fee_caps = [150, 50, 150];
        let mut ids = Vec::new();

        pool.pending_fees.base_fee = 200;
        for (nonce, fee_cap) in fee_caps.into_iter().enumerate() {
            let tx = MockTransaction::eip1559()
                .with_sender(sender)
                .with_nonce(nonce as u64)
                .with_gas_limit(21_000)
                .with_max_fee(fee_cap)
                .with_priority_fee(1)
                .rng_hash();
            let tx = f.validated(tx);
            ids.push(*tx.id());
            pool.insert_tx(tx, U256::MAX, 0).unwrap();
        }

        pool.pending_fees.base_fee = 100;
        pool.update(&Default::default());

        assert_eq!(pool.get(&ids[0]).unwrap().subpool, SubPool::Pending);
        assert_eq!(pool.get(&ids[1]).unwrap().subpool, SubPool::BaseFee);
        assert_eq!(pool.get(&ids[2]).unwrap().subpool, SubPool::Queued);
    }

    #[test]
    fn blob_fee_update_unparks_all_descendants() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());
        let sender = Address::with_last_byte(0x0f);
        let mut block_info = pool.block_info();
        block_info.pending_blob_fee = Some(200);
        pool.set_block_info(block_info);

        for nonce in 0..3 {
            let tx = MockTransaction::eip4844()
                .with_sender(sender)
                .with_nonce(nonce)
                .with_gas_limit(21_000)
                .with_max_fee(1_000)
                .with_priority_fee(1)
                .with_blob_fee(150)
                .rng_hash();
            pool.add_transaction(f.validated(tx), U256::MAX, 0, None).unwrap();
        }
        assert_eq!(pool.blob_pool.len(), 3);

        block_info.pending_blob_fee = Some(100);
        pool.on_canonical_state_change(
            block_info,
            Vec::new(),
            FxHashMap::default(),
            PoolUpdateKind::Commit,
        );

        let nonces = pool.best_transactions().map(|tx| tx.nonce()).collect::<Vec<_>>();
        assert_eq!(nonces, vec![0, 1, 2]);
    }

    #[test]
    fn update_basefee_subpools() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx = MockTransaction::eip1559().inc_price_by(10);
        let validated = f.validated(tx.clone());
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 1);

        pool.update_basefee((tx.max_fee_per_gas() + 1) as u64, |_| {});

        assert!(pool.pending_pool.is_empty());
        assert_eq!(pool.basefee_pool.len(), 1);

        assert_eq!(pool.all_transactions.get(&id).unwrap().subpool, SubPool::BaseFee)
    }

    #[test]
    fn update_basefee_subpools_setting_block_info() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx = MockTransaction::eip1559().inc_price_by(10);
        let validated = f.validated(tx.clone());
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 1);

        // use set_block_info for the basefee update
        let mut block_info = pool.block_info();
        block_info.pending_basefee = (tx.max_fee_per_gas() + 1) as u64;
        pool.set_block_info(block_info);

        assert!(pool.pending_pool.is_empty());
        assert_eq!(pool.basefee_pool.len(), 1);

        assert_eq!(pool.all_transactions.get(&id).unwrap().subpool, SubPool::BaseFee)
    }

    #[test]
    fn basefee_decrease_promotes_affordable_and_keeps_unaffordable() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        // Create transactions that will be in basefee pool (can't afford initial high fee)
        // Use different senders to avoid nonce gap issues
        let sender_a = Address::with_last_byte(0x0a);
        let sender_b = Address::with_last_byte(0x0b);
        let sender_c = Address::with_last_byte(0x0c);

        let tx1 = MockTransaction::eip1559()
            .set_sender(sender_a)
            .set_nonce(0)
            .set_max_fee(500)
            .inc_limit();
        let tx2 = MockTransaction::eip1559()
            .set_sender(sender_b)
            .set_nonce(0)
            .set_max_fee(600)
            .inc_limit();
        let tx3 = MockTransaction::eip1559()
            .set_sender(sender_c)
            .set_nonce(0)
            .set_max_fee(400)
            .inc_limit();

        // Set high initial basefee so transactions go to basefee pool
        let mut block_info = pool.block_info();
        block_info.pending_basefee = 700;
        pool.set_block_info(block_info);

        let validated1 = f.validated(tx1);
        let validated2 = f.validated(tx2);
        let validated3 = f.validated(tx3);
        let id1 = *validated1.id();
        let id2 = *validated2.id();
        let id3 = *validated3.id();

        // Add transactions - they should go to basefee pool due to high basefee
        // All transactions have nonce 0 from different senders, so on_chain_nonce should be 0 for
        // all
        pool.add_transaction(validated1, U256::from(10_000), 0, None).unwrap();
        pool.add_transaction(validated2, U256::from(10_000), 0, None).unwrap();
        pool.add_transaction(validated3, U256::from(10_000), 0, None).unwrap();

        // Debug: Check where transactions ended up
        println!("Basefee pool len: {}", pool.basefee_pool.len());
        println!("Pending pool len: {}", pool.pending_pool.len());
        println!("tx1 subpool: {:?}", pool.all_transactions.get(&id1).unwrap().subpool);
        println!("tx2 subpool: {:?}", pool.all_transactions.get(&id2).unwrap().subpool);
        println!("tx3 subpool: {:?}", pool.all_transactions.get(&id3).unwrap().subpool);

        // Verify they're in basefee pool
        assert_eq!(pool.basefee_pool.len(), 3);
        assert_eq!(pool.pending_pool.len(), 0);
        assert_eq!(pool.all_transactions.get(&id1).unwrap().subpool, SubPool::BaseFee);
        assert_eq!(pool.all_transactions.get(&id2).unwrap().subpool, SubPool::BaseFee);
        assert_eq!(pool.all_transactions.get(&id3).unwrap().subpool, SubPool::BaseFee);

        // Now decrease basefee to trigger the zero-allocation optimization
        let mut block_info = pool.block_info();
        block_info.pending_basefee = 450; // tx1 (500) and tx2 (600) can now afford it, tx3 (400)
                                          // cannot
        pool.set_block_info(block_info);

        // Verify the optimization worked correctly:
        // - tx1 and tx2 should be promoted to pending (mathematical certainty)
        // - tx3 should remain in basefee pool
        // - All state transitions should be correct
        assert_eq!(pool.basefee_pool.len(), 1);
        assert_eq!(pool.pending_pool.len(), 2);

        // tx3 should still be in basefee pool (fee 400 < basefee 450)
        assert_eq!(pool.all_transactions.get(&id3).unwrap().subpool, SubPool::BaseFee);

        // tx1 and tx2 should be in pending pool with correct state bits
        let tx1_meta = pool.all_transactions.get(&id1).unwrap();
        let tx2_meta = pool.all_transactions.get(&id2).unwrap();
        assert_eq!(tx1_meta.subpool, SubPool::Pending);
        assert_eq!(tx2_meta.subpool, SubPool::Pending);
        assert!(tx1_meta.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));
        assert!(tx2_meta.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));

        // Verify that best_transactions returns the promoted transactions
        let best: Vec<_> = pool.best_transactions().take(3).collect();
        assert_eq!(best.len(), 2); // Only tx1 and tx2 should be returned
        assert!(best.iter().any(|tx| tx.id() == &id1));
        assert!(best.iter().any(|tx| tx.id() == &id2));
    }

    #[test]
    fn apply_fee_updates_records_promotions_after_basefee_drop() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx = MockTransaction::eip1559()
            .with_gas_limit(21_000)
            .with_max_fee(500)
            .with_priority_fee(1);
        let validated = f.validated(tx);
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 1);

        // Raise base fee beyond the transaction's cap so it gets parked in BaseFee pool.
        pool.update_basefee(600, |_| {});
        assert!(pool.pending_pool.is_empty());
        assert_eq!(pool.basefee_pool.len(), 1);

        let prev_base_fee = 600;
        let prev_blob_fee = pool.all_transactions.pending_fees.blob_fee;

        // Simulate the canonical state path updating pending fees before applying promotions.
        pool.all_transactions.pending_fees.base_fee = 400;

        let mut outcome = UpdateOutcome::default();
        pool.apply_fee_updates(prev_base_fee, prev_blob_fee, &mut outcome);

        assert_eq!(pool.pending_pool.len(), 1);
        assert!(pool.basefee_pool.is_empty());
        assert_eq!(outcome.promoted.len(), 1);
        assert_eq!(outcome.promoted[0].id(), &id);
        assert_eq!(pool.all_transactions.pending_fees.base_fee, 400);
        assert_eq!(pool.all_transactions.pending_fees.blob_fee, prev_blob_fee);

        let tx_meta = pool.all_transactions.get(&id).unwrap();
        assert_eq!(tx_meta.subpool, SubPool::Pending);
        assert!(tx_meta.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));
    }

    #[test]
    fn update_blob_fee_demotes_and_promotes_when_base_fee_falls() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let initial_blob_fee = pool.all_transactions.pending_fees.blob_fee;
        let initial_base_fee = 600;
        pool.all_transactions.pending_fees.base_fee = initial_base_fee;

        let tx_to_demote = MockTransaction::eip4844()
            .with_max_fee(700)
            .with_priority_fee(1)
            .with_blob_fee(initial_blob_fee + 100);
        let validated = f.validated(tx_to_demote);
        let demoted_id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        let tx_to_promote = MockTransaction::eip4844()
            .with_max_fee(500)
            .with_priority_fee(1)
            .with_blob_fee(initial_blob_fee + 300);
        let validated = f.validated(tx_to_promote);
        let promoted_id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 1);
        assert_eq!(pool.blob_pool.len(), 1);

        // The lower base fee makes one transaction affordable while the higher blob fee makes the
        // other unaffordable, so the same update must both promote and demote.
        let raised_blob_fee = initial_blob_fee + 200;
        pool.all_transactions.pending_fees.base_fee = 400;
        let mut promoted = Vec::new();
        pool.update_blob_fee(raised_blob_fee, Ordering::Less, |tx| promoted.push(*tx.id()));

        assert_eq!(pool.pending_pool.len(), 1);
        assert_eq!(pool.blob_pool.len(), 1);
        assert_eq!(promoted, vec![promoted_id]);

        assert_eq!(pool.all_transactions.get(&demoted_id).unwrap().subpool, SubPool::Blob);
        assert_eq!(pool.all_transactions.get(&promoted_id).unwrap().subpool, SubPool::Pending);
    }

    #[test]
    fn apply_fee_updates_records_promotions_after_blob_fee_drop() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let initial_blob_fee = pool.all_transactions.pending_fees.blob_fee;

        let tx = MockTransaction::eip4844().with_blob_fee(initial_blob_fee + 100);
        let validated = f.validated(tx.clone());
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 1);

        // Raise blob fee beyond the transaction's cap so it gets parked in Blob pool.
        let increased_blob_fee = tx.max_fee_per_blob_gas().unwrap() + 200;
        pool.update_blob_fee(increased_blob_fee, Ordering::Equal, |_| {});
        assert!(pool.pending_pool.is_empty());
        assert_eq!(pool.blob_pool.len(), 1);

        let prev_base_fee = pool.all_transactions.pending_fees.base_fee;
        let prev_blob_fee = pool.all_transactions.pending_fees.blob_fee;

        // Simulate the canonical state path updating pending fees before applying promotions.
        pool.all_transactions.pending_fees.blob_fee = tx.max_fee_per_blob_gas().unwrap();

        let mut outcome = UpdateOutcome::default();
        pool.apply_fee_updates(prev_base_fee, prev_blob_fee, &mut outcome);

        assert_eq!(pool.pending_pool.len(), 1);
        assert!(pool.blob_pool.is_empty());
        assert_eq!(outcome.promoted.len(), 1);
        assert_eq!(outcome.promoted[0].id(), &id);
        assert_eq!(pool.all_transactions.pending_fees.base_fee, prev_base_fee);
        assert_eq!(pool.all_transactions.pending_fees.blob_fee, tx.max_fee_per_blob_gas().unwrap());

        let tx_meta = pool.all_transactions.get(&id).unwrap();
        assert_eq!(tx_meta.subpool, SubPool::Pending);
        assert!(tx_meta.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert!(tx_meta.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));
    }

    #[test]
    fn apply_fee_updates_promotes_blob_after_basefee_drop() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let initial_blob_fee = pool.all_transactions.pending_fees.blob_fee;

        let tx = MockTransaction::eip4844()
            .with_max_fee(500)
            .with_priority_fee(1)
            .with_blob_fee(initial_blob_fee + 100);
        let validated = f.validated(tx);
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 1);

        // Raise base fee beyond the transaction's cap so it gets parked in Blob pool.
        let high_base_fee = 600;
        pool.update_basefee(high_base_fee, |_| {});
        assert!(pool.pending_pool.is_empty());
        assert_eq!(pool.blob_pool.len(), 1);

        let prev_base_fee = high_base_fee;
        let prev_blob_fee = pool.all_transactions.pending_fees.blob_fee;

        // Simulate applying a lower base fee while keeping blob fee unchanged.
        pool.all_transactions.pending_fees.base_fee = 400;

        let mut outcome = UpdateOutcome::default();
        pool.apply_fee_updates(prev_base_fee, prev_blob_fee, &mut outcome);

        assert_eq!(pool.pending_pool.len(), 1);
        assert!(pool.blob_pool.is_empty());
        assert_eq!(outcome.promoted.len(), 1);
        assert_eq!(outcome.promoted[0].id(), &id);
        assert_eq!(pool.all_transactions.pending_fees.base_fee, 400);
        assert_eq!(pool.all_transactions.pending_fees.blob_fee, prev_blob_fee);

        let tx_meta = pool.all_transactions.get(&id).unwrap();
        assert_eq!(tx_meta.subpool, SubPool::Pending);
        assert!(tx_meta.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert!(tx_meta.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));
    }

    #[test]
    fn queued_transactions_include_blob_pool() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let initial_blob_fee = pool.all_transactions.pending_fees.blob_fee;
        let tx = MockTransaction::eip4844()
            .with_max_fee(500)
            .with_priority_fee(1)
            .with_blob_fee(initial_blob_fee + 100);
        let validated = f.validated(tx);
        let id = *validated.id();
        let sender = validated.sender_id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        // Raise the base fee beyond the transaction's cap so it gets parked in the blob pool.
        pool.update_basefee(600, |_| {});
        assert_eq!(pool.blob_pool.len(), 1);

        let queued = pool.queued_transactions();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].id(), &id);

        let by_sender = pool.queued_txs_by_sender(sender);
        assert_eq!(by_sender.len(), 1);
        assert_eq!(by_sender[0].id(), &id);
    }

    #[test]
    fn apply_fee_updates_demotes_after_basefee_rise() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx = MockTransaction::eip1559()
            .with_gas_limit(21_000)
            .with_max_fee(400)
            .with_priority_fee(1);
        let validated = f.validated(tx);
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 1);

        let prev_base_fee = pool.all_transactions.pending_fees.base_fee;
        let prev_blob_fee = pool.all_transactions.pending_fees.blob_fee;

        // Simulate canonical path raising the base fee beyond the transaction's cap.
        let new_base_fee = prev_base_fee + 1_000;
        pool.all_transactions.pending_fees.base_fee = new_base_fee;

        let mut outcome = UpdateOutcome::default();
        pool.apply_fee_updates(prev_base_fee, prev_blob_fee, &mut outcome);

        assert!(pool.pending_pool.is_empty());
        assert_eq!(pool.basefee_pool.len(), 1);
        assert!(outcome.promoted.is_empty());
        assert_eq!(pool.all_transactions.pending_fees.base_fee, new_base_fee);
        assert_eq!(pool.all_transactions.pending_fees.blob_fee, prev_blob_fee);

        let tx_meta = pool.all_transactions.get(&id).unwrap();
        assert_eq!(tx_meta.subpool, SubPool::BaseFee);
        assert!(!tx_meta.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK));
    }

    #[test]
    fn get_highest_transaction_by_sender_and_nonce() {
        // Set up a mock transaction factory and a new transaction pool.
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        // Create a mock transaction and add it to the pool.
        let tx = MockTransaction::eip1559();
        pool.add_transaction(f.validated(tx.clone()), U256::from(1_000), 0, None).unwrap();

        // Create another mock transaction with an incremented price.
        let tx1 = tx.inc_price().next();

        // Validate the second mock transaction and add it to the pool.
        let tx1_validated = f.validated(tx1.clone());
        pool.add_transaction(tx1_validated, U256::from(1_000), 0, None).unwrap();

        // Ensure that the calculated next nonce for the sender matches the expected value.
        assert_eq!(
            pool.get_highest_nonce_by_sender(f.ids.sender_id(&tx.sender()).unwrap()),
            Some(1)
        );

        // Retrieve the highest transaction by sender.
        let highest_tx = pool
            .get_highest_transaction_by_sender(f.ids.sender_id(&tx.sender()).unwrap())
            .expect("Failed to retrieve highest transaction");

        // Validate that the retrieved highest transaction matches the expected transaction.
        assert_eq!(highest_tx.as_ref().transaction, tx1);
    }

    #[test]
    fn get_highest_consecutive_transaction_by_sender() {
        // Set up a mock transaction factory and a new transaction pool.
        let mut pool = TxPool::new(MockOrdering::default(), PoolConfig::default());
        let mut f = MockTransactionFactory::default();

        // Create transactions with nonces 0, 1, 2, 4, 5.
        let sender = Address::random();
        let txs: Vec<_> = vec![0, 1, 2, 4, 5, 8, 9];
        for nonce in txs {
            let mut mock_tx = MockTransaction::eip1559();
            mock_tx.set_sender(sender);
            mock_tx.set_nonce(nonce);

            let validated_tx = f.validated(mock_tx);
            pool.add_transaction(validated_tx, U256::from(1000), 0, None).unwrap();
        }

        // Get last consecutive transaction
        let sender_id = f.ids.sender_id(&sender).unwrap();
        let next_tx =
            pool.get_highest_consecutive_transaction_by_sender(sender_id.into_transaction_id(0));
        assert_eq!(next_tx.map(|tx| tx.nonce()), Some(2), "Expected nonce 2 for on-chain nonce 0");

        let next_tx =
            pool.get_highest_consecutive_transaction_by_sender(sender_id.into_transaction_id(4));
        assert_eq!(next_tx.map(|tx| tx.nonce()), Some(5), "Expected nonce 5 for on-chain nonce 4");

        let next_tx =
            pool.get_highest_consecutive_transaction_by_sender(sender_id.into_transaction_id(5));
        assert_eq!(next_tx.map(|tx| tx.nonce()), Some(5), "Expected nonce 5 for on-chain nonce 5");

        // update the tracked nonce
        let mut info = SenderInfo::default();
        info.update(8, U256::ZERO);
        pool.all_transactions.set_sender_info(sender_id, info);
        let next_tx =
            pool.get_highest_consecutive_transaction_by_sender(sender_id.into_transaction_id(5));
        assert_eq!(next_tx.map(|tx| tx.nonce()), Some(9), "Expected nonce 9 for on-chain nonce 8");
    }

    #[test]
    fn discard_nonce_too_low() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx = MockTransaction::eip1559().inc_price_by(10);
        let validated = f.validated(tx.clone());
        let id = *validated.id();
        pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();

        let next = tx.next();
        let validated = f.validated(next.clone());
        pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();

        assert_eq!(pool.pending_pool.len(), 2);

        let mut changed_senders = HashMap::default();
        changed_senders.insert(
            id.sender,
            SenderInfo { state_nonce: next.nonce(), balance: U256::from(1_000) },
        );
        let outcome = pool.update_accounts(changed_senders);
        assert_eq!(outcome.discarded.len(), 1);
        assert_eq!(pool.pending_pool.len(), 1);
    }

    /// Pool with `enforce_tracked_nonce` enabled.
    fn stale_validation_pool() -> TxPool<MockOrdering> {
        TxPool::new(
            MockOrdering::default(),
            PoolConfig { enforce_tracked_nonce: true, ..Default::default() },
        )
    }

    #[test]
    fn stale_validation_accepted_by_default() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let template = MockTransaction::eip1559();
        let first = f.validated(template.clone().with_nonce(0).rng_hash());
        let sender = first.sender_id();
        pool.add_transaction(first, U256::from(1_000), 0, None).unwrap();

        let changed = FxHashMap::from_iter([(
            sender,
            SenderInfo { state_nonce: 1, balance: U256::from(1_000) },
        )]);
        let outcome = pool.update_accounts(changed);
        assert_eq!(outcome.discarded.len(), 1);
        // discarding the sender's last transaction drops its info
        assert!(pool.all_transactions.sender_info(&sender).is_none());

        // the validation snapshot is trusted as is
        let stale = f.validated(template.with_nonce(0).rng_hash());
        pool.add_transaction(stale, U256::from(1_000), 0, None).unwrap();
        assert_eq!(pool.pending_pool.len(), 1);
        assert_eq!(pool.all_transactions.sender_info(&sender).unwrap().state_nonce, 0);
    }

    #[test]
    fn stale_validation_does_not_regress_sender_state() {
        let mut f = MockTransactionFactory::default();
        let mut pool = stale_validation_pool();

        let template = MockTransaction::eip1559();
        let first = f.validated(template.clone().with_nonce(0).rng_hash());
        let sender = first.sender_id();
        pool.add_transaction(first, U256::from(1_000), 0, None).unwrap();

        let mut changed_senders = HashMap::default();
        changed_senders.insert(sender, SenderInfo { state_nonce: 1, balance: U256::from(1_000) });
        let outcome = pool.update_accounts(changed_senders);
        assert_eq!(outcome.discarded.len(), 1);
        assert_eq!(pool.all_transactions.sender_info(&sender).unwrap().state_nonce, 1);

        // Stale validation for the next nonce remains pending.
        let current = f.validated(template.clone().with_nonce(1).rng_hash());
        pool.add_transaction(current, U256::from(1_000), 0, None).unwrap();
        assert_eq!(pool.pending_pool.len(), 1);
        assert_eq!(pool.queued_pool.len(), 0);
        assert_eq!(pool.all_transactions.sender_info(&sender).unwrap().state_nonce, 1);

        let stale = f.validated(template.with_nonce(0).rng_hash());
        let stale_hash = *stale.hash();
        let err = pool.add_transaction(stale, U256::from(1_000), 0, None).unwrap_err();
        assert!(matches!(
            err.kind,
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Consensus(
                InvalidTransactionError::NonceNotConsistent { tx: 0, state: 1 }
            ))
        ));
        assert!(!pool.contains(&stale_hash));
        assert_eq!(pool.all_transactions.sender_info(&sender).unwrap().state_nonce, 1);
    }

    #[test]
    fn stale_validation_resubmission_after_commit() {
        let mut f = MockTransactionFactory::default();
        let mut pool = stale_validation_pool();
        let block_info = pool.block_info();

        let template = MockTransaction::eip1559();
        let tx0 = template.clone().with_nonce(0).rng_hash();
        let tx1 = template.clone().with_nonce(1).rng_hash();
        let first = f.validated(tx0.clone());
        let sender = first.sender_id();
        pool.add_transaction(first, U256::from(1_000), 0, None).unwrap();
        pool.add_transaction(f.validated(tx1.clone()), U256::from(1_000), 0, None).unwrap();
        assert_eq!(pool.pending_pool.len(), 2);

        // Nonce 0 is mined while resubmissions of both nonces are still being validated.
        let changed = FxHashMap::from_iter([(
            sender,
            SenderInfo { state_nonce: 1, balance: U256::from(1_000) },
        )]);
        pool.on_canonical_state_change(
            block_info,
            vec![*tx0.get_hash()],
            changed,
            PoolUpdateKind::Commit,
        );
        assert_eq!(pool.pending_pool.len(), 1);

        // The resubmitted mined nonce is rejected instead of shadowing nonce 1.
        let retry = f.validated(template.with_nonce(0).rng_hash());
        let err = pool.add_transaction(retry, U256::from(1_000), 0, None).unwrap_err();
        assert!(matches!(
            err.kind,
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Consensus(
                InvalidTransactionError::NonceNotConsistent { tx: 0, state: 1 }
            ))
        ));

        // The replacement of the executable nonce is accepted using the tracked nonce.
        let replacement = f.validated(tx1.inc_price_by(10).rng_hash());
        let added = pool.add_transaction(replacement, U256::from(1_000), 0, None).unwrap();
        assert!(added.as_pending().is_some());
        assert!(added.replaced().is_some());
        assert_eq!(pool.pending_pool.len(), 1);
        assert_eq!(pool.all_transactions.sender_info(&sender).unwrap().state_nonce, 1);
        let next =
            pool.get_highest_consecutive_transaction_by_sender(sender.into_transaction_id(1));
        assert_eq!(next.map(|tx| tx.nonce()), Some(1));
    }

    #[test]
    fn stale_validation_uses_tracked_balance() {
        let mut f = MockTransactionFactory::default();
        let mut pool = stale_validation_pool();

        // each transaction costs 1_500_000
        let template = MockTransaction::eip1559().with_gas_price(50).with_gas_limit(30_000);
        let first = f.validated(template.clone().with_nonce(0).rng_hash());
        let sender = first.sender_id();
        pool.add_transaction(first, U256::from(10_000_000), 0, None).unwrap();
        assert_eq!(pool.pending_pool.len(), 1);

        // The commit mines nonce 0 and drains the balance below the cost of the next transaction.
        let changed = FxHashMap::from_iter([(
            sender,
            SenderInfo { state_nonce: 1, balance: U256::from(1_000) },
        )]);
        pool.update_accounts(changed);

        // The stale snapshot still reports the old balance, the tracked balance applies.
        let next = f.validated(template.with_nonce(1).rng_hash());
        let id = *next.id();
        pool.add_transaction(next, U256::from(10_000_000), 0, None).unwrap();
        assert_eq!(pool.pending_pool.len(), 0);
        assert_eq!(pool.queued_pool.len(), 1);
        let state = pool.all_transactions.get(&id).unwrap().state;
        assert!(state.contains(TxState::NO_NONCE_GAPS));
        assert!(!state.contains(TxState::ENOUGH_BALANCE));
        assert_eq!(pool.all_transactions.sender_info(&sender).unwrap().balance, U256::from(1_000));
    }

    #[test]
    fn discard_with_large_blob_txs() {
        // init tracing
        reth_tracing::init_test_tracing();

        // this test adds large txs to the parked pool, then attempting to discard worst
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());
        let default_limits = pool.config.blob_limit;

        // create a chain of transactions by sender A
        // make sure they are all one over half the limit
        let a_sender = Address::with_last_byte(0x0a);

        // set the base fee of the pool
        let mut block_info = pool.block_info();
        block_info.pending_blob_fee = Some(100);
        block_info.pending_basefee = 100;

        // update
        pool.set_block_info(block_info);

        // 2 txs, that should put the pool over the size limit but not max txs
        let a_txs = MockTransactionSet::dependent(a_sender, 0, 2, TxType::Eip4844)
            .into_iter()
            .map(|mut tx| {
                tx.set_size(default_limits.max_size / 2 + 1);
                tx.set_max_fee((block_info.pending_basefee - 1).into());
                tx
            })
            .collect::<Vec<_>>();

        // add all the transactions to the parked pool
        for tx in a_txs {
            pool.add_transaction(f.validated(tx), U256::from(1_000), 0, None).unwrap();
        }

        // truncate the pool, it should remove at least one transaction
        let removed = pool.discard_worst();
        assert_eq!(removed.len(), 1);
    }

    #[test]
    fn discard_with_parked_large_txs() {
        // init tracing
        reth_tracing::init_test_tracing();

        // this test adds large txs to the parked pool, then attempting to discard worst
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());
        let default_limits = pool.config.queued_limit;

        // create a chain of transactions by sender A
        // make sure they are all one over half the limit
        let a_sender = Address::with_last_byte(0x0a);

        // set the base fee of the pool
        let pool_base_fee = 100;
        pool.update_basefee(pool_base_fee, |_| {});

        // 2 txs, that should put the pool over the size limit but not max txs
        let a_txs = MockTransactionSet::dependent(a_sender, 0, 3, TxType::Eip1559)
            .into_iter()
            .map(|mut tx| {
                tx.set_size(default_limits.max_size / 2 + 1);
                tx.set_max_fee((pool_base_fee - 1).into());
                tx
            })
            .collect::<Vec<_>>();

        // add all the transactions to the parked pool
        for tx in a_txs {
            pool.add_transaction(f.validated(tx), U256::from(1_000), 0, None).unwrap();
        }

        // truncate the pool, it should remove at least one transaction
        let removed = pool.discard_worst();
        assert_eq!(removed.len(), 1);
    }

    #[test]
    fn discard_at_capacity() {
        let mut f = MockTransactionFactory::default();
        let queued_limit = SubPoolLimit::new(1000, usize::MAX);
        let mut pool =
            TxPool::new(MockOrdering::default(), PoolConfig { queued_limit, ..Default::default() });

        // insert a bunch of transactions into the queued pool
        for _ in 0..queued_limit.max_txs {
            let tx = MockTransaction::eip1559().inc_price_by(10).inc_nonce();
            let validated = f.validated(tx);
            let _id = *validated.id();
            pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();
        }

        let size = pool.size();
        assert_eq!(size.queued, queued_limit.max_txs);

        for _ in 0..queued_limit.max_txs {
            let tx = MockTransaction::eip1559().inc_price_by(10).inc_nonce();
            let validated = f.validated(tx);
            let _id = *validated.id();
            pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();

            pool.discard_worst();
            pool.assert_invariants();
            assert!(pool.size().queued <= queued_limit.max_txs);
        }
    }

    #[test]
    fn discard_blobs_at_capacity() {
        let mut f = MockTransactionFactory::default();
        let blob_limit = SubPoolLimit::new(1000, usize::MAX);
        let mut pool =
            TxPool::new(MockOrdering::default(), PoolConfig { blob_limit, ..Default::default() });
        pool.all_transactions.pending_fees.blob_fee = 10000;
        // insert a bunch of transactions into the queued pool
        for _ in 0..blob_limit.max_txs {
            let tx = MockTransaction::eip4844().inc_price_by(100).with_blob_fee(100);
            let validated = f.validated(tx);
            let _id = *validated.id();
            pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();
        }

        let size = pool.size();
        assert_eq!(size.blob, blob_limit.max_txs);

        for _ in 0..blob_limit.max_txs {
            let tx = MockTransaction::eip4844().inc_price_by(100).with_blob_fee(100);
            let validated = f.validated(tx);
            let _id = *validated.id();
            pool.add_transaction(validated, U256::from(1_000), 0, None).unwrap();

            pool.discard_worst();
            pool.assert_invariants();
            assert!(pool.size().blob <= blob_limit.max_txs);
        }
    }

    #[test]
    fn reuse_update_buffer_across_pool_operations() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(
            MockOrdering::default(),
            PoolConfig { max_account_slots: 128, ..Default::default() },
        );
        let mut tx = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let first = f.validated(tx.clone());
        for _ in 0..80 {
            pool.add_transaction(f.validated(tx.clone()), U256::MAX, 0, None).unwrap();
            tx = tx.next();
        }
        assert_eq!(pool.all_transactions.update_buffer.capacity(), 0);

        let changed = |balance, state_nonce| {
            FxHashMap::from_iter([(first.sender_id(), SenderInfo { balance, state_nonce })])
        };
        let outcome = pool.update_accounts(changed(U256::ZERO, 0));
        assert!(outcome.promoted.is_empty());
        assert!(outcome.discarded.is_empty());
        assert_eq!(pool.queued_pool.len(), 80);
        let capacity = pool.all_transactions.update_buffer.capacity();
        assert!(capacity >= 80);
        let buffer = pool.all_transactions.update_buffer.as_ptr();

        for _ in 0..2 {
            let outcome = pool.update_accounts(changed(U256::MAX, 0));
            assert_eq!(outcome.promoted.len(), 80);
            assert!(outcome.discarded.is_empty());
            assert_eq!(pool.pending_pool.len(), 80);

            let outcome = pool.update_accounts(FxHashMap::default());
            assert!(outcome.promoted.is_empty());
            assert!(outcome.discarded.is_empty());

            pool.remove_transaction_by_hash(first.hash()).unwrap();
            assert_eq!(pool.queued_pool.len(), 79);

            // A rejected replacement must leave the reusable allocation available.
            let replacement = f.validated(first.transaction.next());
            assert!(pool.add_transaction(replacement, U256::MAX, 0, None).is_err());
            assert_eq!(pool.all_transactions.update_buffer.as_ptr(), buffer);

            let added = pool.add_transaction(first.clone(), U256::MAX, 0, None).unwrap();
            let AddedTransaction::Pending(added) = added else { panic!("expected pending") };
            assert_eq!(added.promoted.len(), 79);
            assert!(added.discarded.is_empty());
            assert_eq!(pool.pending_pool.len(), 80);

            pool.update_accounts(changed(U256::ZERO, 0));
            assert_eq!(pool.queued_pool.len(), 80);
            assert!(pool.all_transactions.update_buffer.is_empty());
            assert_eq!(pool.all_transactions.update_buffer.capacity(), capacity);
            assert_eq!(pool.all_transactions.update_buffer.as_ptr(), buffer);
            pool.assert_invariants();
        }

        let outcome = pool.update_accounts(changed(U256::MAX, 80));
        assert_eq!(outcome.discarded.len(), 80);
        assert!(outcome.promoted.is_empty());
        assert!(pool.is_empty());
        assert!(pool.all_transactions.update_buffer.is_empty());
        assert_eq!(pool.all_transactions.update_buffer.as_ptr(), buffer);
    }

    #[test]
    fn account_updates_sender_balance() {
        let mut on_chain_balance = U256::from(100);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = tx_1.next();

        // Create 3 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);

        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v1, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v2, on_chain_balance, on_chain_nonce, None).unwrap();

        // The sender does not have enough balance to put all txs into pending.
        assert_eq!(1, pool.pending_transactions().len());
        assert_eq!(2, pool.queued_transactions().len());

        // Simulate new block arrival - and chain balance increase.
        let mut updated_accounts = HashMap::default();
        on_chain_balance = U256::from(300);
        updated_accounts.insert(
            v0.sender_id(),
            SenderInfo { state_nonce: on_chain_nonce, balance: on_chain_balance },
        );
        pool.update_accounts(updated_accounts.clone());

        assert_eq!(3, pool.pending_transactions().len());
        assert!(pool.queued_transactions().is_empty());

        // Simulate new block arrival - and chain balance decrease.
        updated_accounts.entry(v0.sender_id()).and_modify(|v| v.balance = U256::ONE);
        pool.update_accounts(updated_accounts);

        assert!(pool.pending_transactions().is_empty());
        assert_eq!(3, pool.queued_transactions().len());
    }

    #[test]
    fn account_updates_nonce_gap() {
        let on_chain_balance = U256::from(10_000);
        let mut on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = tx_1.next();

        // Create 3 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);

        // Add first 2 to the pool
        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v1, on_chain_balance, on_chain_nonce, None).unwrap();

        assert!(pool.queued_transactions().is_empty());
        assert_eq!(2, pool.pending_transactions().len());

        // Remove first (nonce 0)
        pool.remove_transaction_by_hash(v0.hash());

        // Now add transaction with nonce 2
        let _res = pool.add_transaction(v2, on_chain_balance, on_chain_nonce, None).unwrap();

        // v1 and v2 should both be in the queue now.
        assert_eq!(2, pool.queued_transactions().len());
        assert!(pool.pending_transactions().is_empty());

        // Simulate new block arrival - and chain nonce increasing.
        let mut updated_accounts = HashMap::default();
        on_chain_nonce += 1;
        updated_accounts.insert(
            v0.sender_id(),
            SenderInfo { state_nonce: on_chain_nonce, balance: on_chain_balance },
        );
        pool.update_accounts(updated_accounts);

        // 'pending' now).
        assert!(pool.queued_transactions().is_empty());
        assert_eq!(2, pool.pending_transactions().len());
    }
    #[test]
    fn test_transaction_removal() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();

        // Create 2 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);

        // Add them to the pool
        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v1.clone(), on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(2, pool.pending_transactions().len());

        // Remove first (nonce 0) - simulating that it was taken to be a part of the block.
        pool.remove_transaction(v0.id());
        // assert the second transaction is really at the top of the queue
        let pool_txs = pool.best_transactions().map(|x| x.id().nonce).collect::<Vec<_>>();
        assert_eq!(vec![v1.nonce()], pool_txs);
    }
    #[test]
    fn test_remove_transactions() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_3 = tx_2.next();

        // Create 4 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);
        let v3 = f.validated(tx_3);

        // Add them to the pool
        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v1.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v2.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v3.clone(), on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(4, pool.pending_transactions().len());

        pool.remove_transactions(vec![*v0.hash(), *v2.hash()]);

        assert_eq!(2, pool.queued_transactions().len());
        assert!(pool.pending_transactions().is_empty());
        assert!(pool.contains(v1.hash()));
        assert!(pool.contains(v3.hash()));
    }

    #[test]
    fn test_remove_transactions_middle_pending_hash() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = tx_1.next();
        let tx_3 = tx_2.next();

        // Create 4 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);
        let v3 = f.validated(tx_3);

        // Add them to the pool
        let _res = pool.add_transaction(v0, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v1.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v2, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v3, on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(4, pool.pending_transactions().len());

        let mut removed_txs = pool.remove_transactions(vec![*v1.hash()]);
        assert_eq!(1, removed_txs.len());

        assert_eq!(2, pool.queued_transactions().len());
        assert_eq!(1, pool.pending_transactions().len());

        // reinsert
        let removed_tx = removed_txs.pop().unwrap();
        let v1 = f.validated(removed_tx.transaction.clone());
        let _res = pool.add_transaction(v1, on_chain_balance, on_chain_nonce, None).unwrap();
        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(4, pool.pending_transactions().len());
    }

    #[test]
    fn test_remove_transactions_and_descendants() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_3 = tx_2.next();
        let tx_4 = tx_3.next();

        // Create 5 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);
        let v3 = f.validated(tx_3);
        let v4 = f.validated(tx_4);

        // Add them to the pool
        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v1, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v2.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v3, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v4, on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(5, pool.pending_transactions().len());

        pool.remove_transactions_and_descendants(vec![*v0.hash(), *v2.hash()]);

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(0, pool.pending_transactions().len());
    }
    #[test]
    fn test_remove_descendants() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = tx_1.next();
        let tx_3 = tx_2.next();

        // Create 4 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);
        let v3 = f.validated(tx_3);

        // Add them to the  pool
        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v1, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v2, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v3, on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(4, pool.pending_transactions().len());

        let mut removed = Vec::new();
        pool.remove_transaction(v0.id());
        pool.remove_descendants(v0.id(), &mut removed);

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(0, pool.pending_transactions().len());
        assert_eq!(3, removed.len());
    }
    #[test]
    fn test_remove_transactions_by_sender() {
        let on_chain_balance = U256::from(10_000);
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_3 = tx_2.next();
        let tx_4 = tx_3.next();

        // Create 5 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);
        let v3 = f.validated(tx_3);
        let v4 = f.validated(tx_4);

        // Add them to the pool
        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v1.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res =
            pool.add_transaction(v2.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v3, on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v4, on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(5, pool.pending_transactions().len());

        pool.remove_transactions_by_sender(v2.sender_id());

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(2, pool.pending_transactions().len());
        assert!(pool.contains(v0.hash()));
        assert!(pool.contains(v1.hash()));
    }
    #[test]
    fn wrong_best_order_of_transactions() {
        let on_chain_balance = U256::from(10_000);
        let mut on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();
        let tx_2 = tx_1.next();
        let tx_3 = tx_2.next();

        // Create 4 transactions
        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);
        let v2 = f.validated(tx_2);
        let v3 = f.validated(tx_3);

        // Add first 2 to the pool
        let _res =
            pool.add_transaction(v0.clone(), on_chain_balance, on_chain_nonce, None).unwrap();
        let _res = pool.add_transaction(v1, on_chain_balance, on_chain_nonce, None).unwrap();

        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(2, pool.pending_transactions().len());

        // Remove first (nonce 0) - simulating that it was taken to be a part of the block.
        pool.remove_transaction(v0.id());

        // Now add transaction with nonce 2
        let _res = pool.add_transaction(v2, on_chain_balance, on_chain_nonce, None).unwrap();

        // v2 is in the queue now. v1 is still in 'pending'.
        assert_eq!(1, pool.queued_transactions().len());
        assert_eq!(1, pool.pending_transactions().len());

        // Simulate new block arrival - and chain nonce increasing.
        let mut updated_accounts = HashMap::default();
        on_chain_nonce += 1;
        updated_accounts.insert(
            v0.sender_id(),
            SenderInfo { state_nonce: on_chain_nonce, balance: on_chain_balance },
        );
        pool.update_accounts(updated_accounts);

        // Transactions are not changed (IMHO - this is a bug, as transaction v2 should be in the
        // 'pending' now).
        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(2, pool.pending_transactions().len());

        // Add transaction v3 - it 'unclogs' everything.
        let _res = pool.add_transaction(v3, on_chain_balance, on_chain_nonce, None).unwrap();
        assert_eq!(0, pool.queued_transactions().len());
        assert_eq!(3, pool.pending_transactions().len());

        // It should have returned transactions in order (v1, v2, v3 - as there is nothing blocking
        // them).
        assert_eq!(
            pool.best_transactions().map(|x| x.id().nonce).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn test_best_with_attributes() {
        let on_chain_balance = U256::MAX;
        let on_chain_nonce = 0;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let base_fee: u128 = 100;
        let blob_fee: u128 = 100;

        // set base fee and blob fee.
        let mut block_info = pool.block_info();
        block_info.pending_basefee = base_fee as u64;
        block_info.pending_blob_fee = Some(blob_fee);
        pool.set_block_info(block_info);

        // Insert transactions with varying max_fee_per_gas and max_fee_per_blob_gas.
        let tx1 = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(1))
            .with_max_fee(base_fee + 10)
            .with_blob_fee(blob_fee + 10);
        let tx2 = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(2))
            .with_max_fee(base_fee + 10)
            .with_blob_fee(blob_fee);
        let tx3 = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(3))
            .with_max_fee(base_fee)
            .with_blob_fee(blob_fee + 10);
        let tx4 = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(4))
            .with_max_fee(base_fee)
            .with_blob_fee(blob_fee);
        let tx5 = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(5))
            .with_max_fee(base_fee)
            .with_blob_fee(blob_fee - 10);
        let tx6 = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(6))
            .with_max_fee(base_fee - 10)
            .with_blob_fee(blob_fee);
        let tx7 = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(7))
            .with_max_fee(base_fee - 10)
            .with_blob_fee(blob_fee - 10);

        for tx in vec![
            tx1.clone(),
            tx2.clone(),
            tx3.clone(),
            tx4.clone(),
            tx5.clone(),
            tx6.clone(),
            tx7.clone(),
        ] {
            pool.add_transaction(f.validated(tx), on_chain_balance, on_chain_nonce, None).unwrap();
        }

        let base_fee = base_fee as u64;
        let blob_fee = blob_fee as u64;

        let cases = vec![
            // 1. Base fee increase, blob fee increase
            (BestTransactionsAttributes::new(base_fee + 5, Some(blob_fee + 5)), vec![tx1.clone()]),
            // 2. Base fee increase, blob fee not change
            (
                BestTransactionsAttributes::new(base_fee + 5, Some(blob_fee)),
                vec![tx1.clone(), tx2.clone()],
            ),
            // 3. Base fee increase, blob fee decrease
            (
                BestTransactionsAttributes::new(base_fee + 5, Some(blob_fee - 5)),
                vec![tx1.clone(), tx2.clone()],
            ),
            // 4. Base fee not change, blob fee increase
            (
                BestTransactionsAttributes::new(base_fee, Some(blob_fee + 5)),
                vec![tx1.clone(), tx3.clone()],
            ),
            // 5. Base fee not change, blob fee not change
            (
                BestTransactionsAttributes::new(base_fee, Some(blob_fee)),
                vec![tx1.clone(), tx2.clone(), tx3.clone(), tx4.clone()],
            ),
            // 6. Base fee not change, blob fee decrease
            (
                BestTransactionsAttributes::new(base_fee, Some(blob_fee - 10)),
                vec![tx1.clone(), tx2.clone(), tx3.clone(), tx4.clone(), tx5.clone()],
            ),
            // 7. Base fee decrease, blob fee increase
            (
                BestTransactionsAttributes::new(base_fee - 5, Some(blob_fee + 5)),
                vec![tx1.clone(), tx3.clone()],
            ),
            // 8. Base fee decrease, blob fee not change
            (
                BestTransactionsAttributes::new(base_fee - 10, Some(blob_fee)),
                vec![tx1.clone(), tx2.clone(), tx3.clone(), tx4.clone(), tx6.clone()],
            ),
            // 9. Base fee decrease, blob fee decrease
            (
                BestTransactionsAttributes::new(base_fee - 10, Some(blob_fee - 10)),
                vec![tx1, tx2, tx5, tx3, tx4, tx6, tx7],
            ),
        ];

        for (idx, (attribute, expected)) in cases.into_iter().enumerate() {
            let mut best = pool.best_transactions_with_attributes(attribute);

            for (tx_idx, expected_tx) in expected.into_iter().enumerate() {
                let tx = best.next().expect("Transaction should be returned");
                assert_eq!(
                    tx.transaction,
                    expected_tx,
                    "Failed tx {} in case {}",
                    tx_idx + 1,
                    idx + 1
                );
            }

            // No more transactions should be returned
            assert!(best.next().is_none());
        }
    }

    #[test]
    fn test_pending_ordering() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let tx_0 = MockTransaction::eip1559().with_nonce(1).set_gas_price(100).inc_limit();
        let tx_1 = tx_0.next();

        let v0 = f.validated(tx_0);
        let v1 = f.validated(tx_1);

        // nonce gap, tx should be queued
        pool.add_transaction(v0.clone(), U256::MAX, 0, None).unwrap();
        assert_eq!(1, pool.queued_transactions().len());

        // nonce gap is closed on-chain, both transactions should be moved to pending
        pool.add_transaction(v1, U256::MAX, 1, None).unwrap();

        assert_eq!(2, pool.pending_transactions().len());
        assert_eq!(0, pool.queued_transactions().len());

        assert_eq!(
            pool.pending_pool.independent().get(&v0.sender_id()).unwrap().transaction.nonce(),
            v0.nonce()
        );
    }

    // <https://github.com/paradigmxyz/reth/issues/12286>
    #[test]
    fn one_sender_one_independent_transaction() {
        let mut on_chain_balance = U256::from(4_999); // only enough for 4 txs
        let mut on_chain_nonce = 40;
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::mock();
        let mut submitted_txs = Vec::new();

        // We use a "template" because we want all txs to have the same sender.
        let template =
            MockTransaction::eip1559().inc_price().inc_limit().with_value(U256::from(1_001));

        // Add 8 txs. Because the balance is only sufficient for 4, so the last 4 will be
        // Queued.
        for tx_nonce in 40..48 {
            let tx = f.validated(template.clone().with_nonce(tx_nonce).rng_hash());
            submitted_txs.push(*tx.id());
            pool.add_transaction(tx, on_chain_balance, on_chain_nonce, None).unwrap();
        }

        // A block is mined with two txs (so nonce is changed from 40 to 42).
        // Now the balance gets so high that it's enough to execute alltxs.
        on_chain_balance = U256::from(999_999);
        on_chain_nonce = 42;
        pool.remove_transaction(&submitted_txs[0]);
        pool.remove_transaction(&submitted_txs[1]);

        // Add 4 txs.
        for tx_nonce in 48..52 {
            pool.add_transaction(
                f.validated(template.clone().with_nonce(tx_nonce).rng_hash()),
                on_chain_balance,
                on_chain_nonce,
                None,
            )
            .unwrap();
        }

        let best_txs: Vec<_> = pool.pending().best().map(|tx| *tx.id()).collect();
        assert_eq!(best_txs.len(), 10); // 8 - 2 + 4 = 10

        assert_eq!(pool.pending_pool.independent().len(), 1);
    }

    #[test]
    fn test_insertion_disorder() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let sender = address!("0x1234567890123456789012345678901234567890");
        let tx0 = f.validated_arc(
            MockTransaction::legacy().with_sender(sender).with_nonce(0).with_gas_price(10),
        );
        let tx1 = f.validated_arc(
            MockTransaction::eip1559()
                .with_sender(sender)
                .with_nonce(1)
                .with_gas_limit(1000)
                .with_gas_price(10),
        );
        let tx2 = f.validated_arc(
            MockTransaction::legacy().with_sender(sender).with_nonce(2).with_gas_price(10),
        );
        let tx3 = f.validated_arc(
            MockTransaction::legacy().with_sender(sender).with_nonce(3).with_gas_price(10),
        );

        // tx0 should be put in the pending subpool
        pool.add_transaction((*tx0).clone(), U256::from(1000), 0, None).unwrap();
        let mut best = pool.best_transactions();
        let t0 = best.next().expect("tx0 should be put in the pending subpool");
        assert_eq!(t0.id(), tx0.id());
        // tx1 should be put in the queued subpool due to insufficient sender balance
        pool.add_transaction((*tx1).clone(), U256::from(1000), 0, None).unwrap();
        let mut best = pool.best_transactions();
        let t0 = best.next().expect("tx0 should be put in the pending subpool");
        assert_eq!(t0.id(), tx0.id());
        assert!(best.next().is_none());

        // tx2 should be put in the pending subpool, and tx1 should be promoted to pending
        pool.add_transaction((*tx2).clone(), U256::MAX, 0, None).unwrap();

        let mut best = pool.best_transactions();

        let t0 = best.next().expect("tx0 should be put in the pending subpool");
        let t1 = best.next().expect("tx1 should be put in the pending subpool");
        let t2 = best.next().expect("tx2 should be put in the pending subpool");
        assert_eq!(t0.id(), tx0.id());
        assert_eq!(t1.id(), tx1.id());
        assert_eq!(t2.id(), tx2.id());

        // tx3 should be put in the pending subpool,
        pool.add_transaction((*tx3).clone(), U256::MAX, 0, None).unwrap();
        let mut best = pool.best_transactions();
        let t0 = best.next().expect("tx0 should be put in the pending subpool");
        let t1 = best.next().expect("tx1 should be put in the pending subpool");
        let t2 = best.next().expect("tx2 should be put in the pending subpool");
        let t3 = best.next().expect("tx3 should be put in the pending subpool");
        assert_eq!(t0.id(), tx0.id());
        assert_eq!(t1.id(), tx1.id());
        assert_eq!(t2.id(), tx2.id());
        assert_eq!(t3.id(), tx3.id());
    }

    #[test]
    fn test_non_4844_blob_fee_bit_invariant() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let non_4844_tx = MockTransaction::eip1559().set_max_fee(200).inc_limit();
        let validated = f.validated(non_4844_tx.clone());

        assert!(!non_4844_tx.is_eip4844());
        pool.add_transaction(validated.clone(), U256::from(10_000), 0, None).unwrap();

        // Core invariant: Non-4844 transactions must ALWAYS have ENOUGH_BLOB_FEE_CAP_BLOCK bit
        let tx_meta = pool.all_transactions.get(validated.id()).unwrap();
        assert!(tx_meta.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(tx_meta.subpool, SubPool::Pending);
    }

    #[test]
    fn test_blob_fee_enforcement_only_applies_to_eip4844() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        // Set blob fee higher than EIP-4844 tx can afford
        let mut block_info = pool.block_info();
        block_info.pending_blob_fee = Some(160);
        block_info.pending_basefee = 100;
        pool.set_block_info(block_info);

        let eip4844_tx = MockTransaction::eip4844()
            .with_sender(Address::with_last_byte(0x0a))
            .with_max_fee(200)
            .with_blob_fee(150) // Less than block blob fee (160)
            .inc_limit();

        let non_4844_tx = MockTransaction::eip1559()
            .with_sender(Address::with_last_byte(0x0b))
            .set_max_fee(200)
            .inc_limit();

        let validated_4844 = f.validated(eip4844_tx);
        let validated_non_4844 = f.validated(non_4844_tx);

        pool.add_transaction(validated_4844.clone(), U256::from(10_000), 0, None).unwrap();
        pool.add_transaction(validated_non_4844.clone(), U256::from(10_000), 0, None).unwrap();

        let tx_4844_meta = pool.all_transactions.get(validated_4844.id()).unwrap();
        let tx_non_4844_meta = pool.all_transactions.get(validated_non_4844.id()).unwrap();

        // EIP-4844: blob fee enforcement applies - insufficient blob fee removes bit
        assert!(!tx_4844_meta.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(tx_4844_meta.subpool, SubPool::Blob);

        // Non-4844: blob fee enforcement does NOT apply - bit always remains true
        assert!(tx_non_4844_meta.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK));
        assert_eq!(tx_non_4844_meta.subpool, SubPool::Pending);
    }

    #[test]
    fn test_basefee_decrease_preserves_non_4844_blob_fee_bit() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        // Create non-4844 transaction with fee that initially can't afford high basefee
        let non_4844_tx = MockTransaction::eip1559()
            .with_sender(Address::with_last_byte(0x0a))
            .set_max_fee(500) // Can't afford basefee of 600
            .inc_limit();

        // Set high basefee so transaction goes to BaseFee pool initially
        pool.update_basefee(600, |_| {});

        let validated = f.validated(non_4844_tx);
        let tx_id = *validated.id();
        pool.add_transaction(validated, U256::from(10_000), 0, None).unwrap();

        // Initially should be in BaseFee pool but STILL have blob fee bit (critical invariant)
        let tx_meta = pool.all_transactions.get(&tx_id).unwrap();
        assert_eq!(tx_meta.subpool, SubPool::BaseFee);
        assert!(
            tx_meta.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK),
            "Non-4844 tx in BaseFee pool must retain ENOUGH_BLOB_FEE_CAP_BLOCK bit"
        );

        // Decrease basefee - transaction should be promoted to Pending
        // This is where PR #18215 bug would manifest: blob fee bit incorrectly removed
        pool.update_basefee(400, |_| {});

        // After basefee decrease: should be promoted to Pending with blob fee bit preserved
        let tx_meta = pool.all_transactions.get(&tx_id).unwrap();
        assert_eq!(
            tx_meta.subpool,
            SubPool::Pending,
            "Non-4844 tx should be promoted from BaseFee to Pending after basefee decrease"
        );
        assert!(
            tx_meta.state.contains(TxState::ENOUGH_BLOB_FEE_CAP_BLOCK),
            "Non-4844 tx must NEVER lose ENOUGH_BLOB_FEE_CAP_BLOCK bit during basefee promotion"
        );
        assert!(
            tx_meta.state.contains(TxState::ENOUGH_FEE_CAP_BLOCK),
            "Non-4844 tx should gain ENOUGH_FEE_CAP_BLOCK bit after basefee decrease"
        );
    }

    /// Test for <https://github.com/paradigmxyz/reth/issues/17701>
    ///
    /// When a new transaction is added and its `updates` contain a same-sender transaction with
    /// a lower nonce, the lower-nonce tx must be added to the pending subpool *before* the
    /// higher-nonce tx. Otherwise, live `BestTransactions` iterators receive them out of order.
    #[test]
    fn best_transactions_nonce_order_on_balance_unlock() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let sender = Address::random();
        let on_chain_balance = U256::from(10_000);

        // tx0: nonce 0, cheap — will go straight to pending
        let tx0 = MockTransaction::eip1559().with_sender(sender).set_gas_price(100).inc_limit();
        // tx1: nonce 1, very expensive — cumulative cost (tx0 + tx1) will exceed balance
        let tx1 = tx0.next().inc_limit().with_value(on_chain_balance);
        // tx2: nonce 2
        let tx2 = tx1.next().inc_limit().with_value(U256::ZERO);

        let v0 = f.validated(tx0);
        let v1 = f.validated(tx1);
        let v2 = f.validated(tx2);

        // Add tx0 with limited balance — goes to pending (tx0 cost is small: 1 * 100 = 100)
        pool.add_transaction(v0, on_chain_balance, 0, None).unwrap();

        // Create a live BestTransactions iterator that will receive new pending txs
        let mut best = pool.best_transactions();

        // Drain tx0 from the iterator
        let first = best.next().expect("should yield tx0");
        assert_eq!(first.id().nonce, 0);

        // Add tx1 with the same limited balance — cumulative cost exceeds balance, goes to
        // queued
        pool.add_transaction(v1, on_chain_balance, 0, None).unwrap();

        // tx1 should be queued, nothing new in best
        assert!(best.next().is_none(), "tx1 should be queued, not pending");

        // Now add tx2 with U256::MAX balance — tx2 goes to pending AND tx1 gets promoted.
        // The bug: tx2 was added to pending *before* tx1, so BestTransactions yielded tx2
        // first, violating nonce ordering.
        pool.add_transaction(v2, U256::MAX, 0, None).unwrap();

        let t1 = best.next().expect("should yield a transaction");
        let t2 = best.next().expect("should yield a transaction");

        // Correct order: tx1 (nonce 1) before tx2 (nonce 2)
        assert_eq!(
            t1.id().nonce,
            1,
            "first yielded tx should be nonce 1, got nonce {}",
            t1.id().nonce
        );
        assert_eq!(
            t2.id().nonce,
            2,
            "second yielded tx should be nonce 2, got nonce {}",
            t2.id().nonce
        );
    }

    /// Gap-fill scenario: inserting a low-nonce transaction promotes a queued higher-nonce
    /// transaction. The new (lower-nonce) tx must appear before the promoted (higher-nonce)
    /// tx in the `BestTransactions` iterator.
    #[test]
    fn best_transactions_nonce_order_on_gap_fill() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let sender = Address::random();
        let balance = U256::MAX;

        // tx0: nonce 0
        let tx0 = MockTransaction::eip1559().with_sender(sender).set_gas_price(100).inc_limit();
        // tx1: nonce 1
        let tx1 = tx0.next().inc_limit();

        let v0 = f.validated(tx0);
        let v1 = f.validated(tx1);

        // Add tx1 first — goes to queued because nonce 0 is missing (nonce gap)
        pool.add_transaction(v1, balance, 0, None).unwrap();

        // Create a live BestTransactions iterator (currently empty — nothing pending)
        let mut best = pool.best_transactions();
        assert!(best.next().is_none(), "pool should have no pending txs yet");

        // Add tx0 — fills the gap, tx1 gets promoted
        pool.add_transaction(v0, balance, 0, None).unwrap();

        let t0 = best.next().expect("should yield a transaction");
        let t1 = best.next().expect("should yield a transaction");

        assert_eq!(t0.id().nonce, 0, "first yielded tx should be nonce 0, got {}", t0.id().nonce);
        assert_eq!(t1.id().nonce, 1, "second yielded tx should be nonce 1, got {}", t1.id().nonce);
    }

    /// Mixed scenario: inserting a mid-nonce transaction promotes both a lower-nonce tx
    /// (via balance update) and a higher-nonce tx (via gap fill). All three must appear
    /// in nonce order in `BestTransactions`.
    #[test]
    fn best_transactions_nonce_order_mixed_promotions() {
        let mut f = MockTransactionFactory::default();
        let mut pool = TxPool::new(MockOrdering::default(), Default::default());

        let sender = Address::random();
        let low_balance = U256::from(10_000);

        // tx0: nonce 0, cheap
        let tx0 = MockTransaction::eip1559().with_sender(sender).set_gas_price(100).inc_limit();
        // tx1: nonce 1, very expensive — will exceed balance
        let tx1 = tx0.next().inc_limit().with_value(low_balance);
        // tx2: nonce 2
        let tx2 = tx1.next().inc_limit().with_value(U256::ZERO);
        // tx3: nonce 3
        let tx3 = tx2.next().inc_limit().with_value(U256::ZERO);

        let v0 = f.validated(tx0);
        let v1 = f.validated(tx1);
        let v2 = f.validated(tx2);
        let v3 = f.validated(tx3);

        // Add tx0 — goes to pending
        pool.add_transaction(v0, low_balance, 0, None).unwrap();

        // Add tx1 — queued (cumulative cost exceeds balance)
        pool.add_transaction(v1, low_balance, 0, None).unwrap();

        // Add tx3 — queued (nonce gap: tx2 is missing)
        pool.add_transaction(v3, low_balance, 0, None).unwrap();

        let mut best = pool.best_transactions();

        // Drain tx0
        let first = best.next().expect("should yield tx0");
        assert_eq!(first.id().nonce, 0);
        assert!(best.next().is_none(), "only tx0 should be pending");

        // Add tx2 with U256::MAX balance — this should:
        //  - promote tx1 (lower-nonce, was queued due to balance)
        //  - add tx2 itself to pending
        //  - promote tx3 (higher-nonce, was queued due to nonce gap)
        pool.add_transaction(v2, U256::MAX, 0, None).unwrap();

        let t1 = best.next().expect("should yield nonce 1");
        let t2 = best.next().expect("should yield nonce 2");
        let t3 = best.next().expect("should yield nonce 3");

        assert_eq!(t1.id().nonce, 1, "expected nonce 1, got {}", t1.id().nonce);
        assert_eq!(t2.id().nonce, 2, "expected nonce 2, got {}", t2.id().nonce);
        assert_eq!(t3.id().nonce, 3, "expected nonce 3, got {}", t3.id().nonce);
    }
}
