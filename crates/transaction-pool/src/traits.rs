//! Transaction Pool Traits and Types
//!
//! This module defines the core abstractions for transaction pool implementations,
//! handling the complexity of different transaction representations across the
//! network, mempool, and the chain itself.
//!
//! ## Key Concepts
//!
//! ### Transaction Representations
//!
//! Transactions exist in different formats throughout their lifecycle:
//!
//! 1. **Consensus Format** ([`PoolTransaction::Consensus`])
//!    - The canonical format stored in blocks
//!    - Minimal size for efficient storage
//!    - Example: EIP-4844 transactions store only blob hashes: ([`TransactionSigned::Eip4844`])
//!
//! 2. **Pooled Format** ([`PoolTransaction::Pooled`])
//!    - Extended format for network propagation
//!    - Includes additional validation data
//!    - Example: EIP-4844 transactions include full blob sidecars: ([`PooledTransactionVariant`])
//!
//! ### Type Relationships
//!
//! ```text
//! NodePrimitives::SignedTx  ←──   NetworkPrimitives::BroadcastedTransaction
//!        │                              │
//!        │ (consensus format)           │ (announced to peers)
//!        │                              │
//!        └──────────┐  ┌────────────────┘
//!                   ▼  ▼
//!            PoolTransaction::Consensus
//!                   │ ▲
//!                   │ │ from pooled (always succeeds)
//!                   │ │
//!                   ▼ │ try_from consensus (may fail)
//!            PoolTransaction::Pooled  ←──→  NetworkPrimitives::PooledTransaction
//!                                             (sent on request)
//! ```
//!
//! ### Special Cases
//!
//! #### EIP-4844 Blob Transactions
//! - Consensus format: Only blob hashes (32 bytes each)
//! - Pooled format: Full blobs + commitments + proofs (large data per blob)
//! - Network behavior: Not broadcast automatically, only sent on explicit request
//!
//! #### Optimism Deposit Transactions
//! - Only exist in consensus format
//! - Never enter the mempool (system transactions)
//! - Conversion from consensus to pooled always fails

use crate::{
    blobstore::{BlobCellAvailability, BlobStore, BlobStoreError, PooledBlobSidecar},
    error::{InvalidPoolTransactionError, PoolError, PoolResult, RawPoolTransactionError},
    pool::{
        state::SubPool, BestTransactionFilter, NewTransactionEvent, TransactionEvents,
        TransactionListenerKind,
    },
    validate::{
        FrameValidation, TransactionValidationOutcome, TransactionValidator, ValidPoolTransaction,
        DEFAULT_MAX_TX_INPUT_BYTES,
    },
    AddedTransactionOutcome, AllTransactionsEvents, PriceBumpConfig, TxEip8141ValidationError,
};
use alloy_consensus::{
    error::ValueError,
    transaction::{TxEip8141Variant, TxEip8141WithSidecar, TxHashRef},
    BlockHeader, Signed, Transaction as _, Typed2718,
};
use alloy_eips::{
    eip2718::{Decodable2718, Encodable2718, WithEncoded},
    eip2930::AccessList,
    eip4844::{
        env_settings::{EnvKzgSettings, KzgSettings},
        BlobAndProofV1, BlobAndProofV2, BlobCellsAndProofsV1, BlobTransactionValidationError,
        BYTES_PER_BLOB,
    },
    eip7594::{
        BlobCellMask, BlobSidecarEncoding, BlobTransactionCellSidecar,
        BlobTransactionSidecarEip7594, BlobTransactionSidecarVariant, Encodable7594,
    },
    eip7702::SignedAuthorization,
};
use alloy_primitives::{
    map::{AddressSet, B256Map},
    Address, Bytes, Sealable, TxHash, TxKind, B256, U256,
};
use alloy_rlp::{length_of_length, Header};
use futures_util::{ready, Stream};
use reth_eth_wire_types::HandleMempoolData;
use reth_ethereum_primitives::{PooledTransactionVariant, TransactionSigned};
use reth_execution_types::ChangedAccount;
use reth_primitives_traits::{Block, InMemorySize, Recovered, SealedBlock, SignedTransaction};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fmt::Debug,
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::sync::mpsc::Receiver;

/// The `PeerId` type.
pub type PeerId = alloy_primitives::B512;

/// Helper type alias to access [`PoolTransaction`] for a given [`TransactionPool`].
pub type PoolTx<P> = <P as TransactionPool>::Transaction;
/// Helper type alias to access [`PoolTransaction::Consensus`] for a given [`TransactionPool`].
pub type PoolConsensusTx<P> = <<P as TransactionPool>::Transaction as PoolTransaction>::Consensus;

/// Helper type alias to access [`PoolTransaction::Pooled`] for a given [`TransactionPool`].
pub type PoolPooledTx<P> = <<P as TransactionPool>::Transaction as PoolTransaction>::Pooled;

/// General purpose abstraction of a transaction-pool.
///
/// This is intended to be used by API-consumers such as RPC that need inject new incoming,
/// unverified transactions. And by block production that needs to get transactions to execute in a
/// new block.
///
/// Note: This requires `Clone` for convenience, since it is assumed that this will be implemented
/// for a wrapped `Arc` type, see also [`Pool`](crate::Pool).
#[auto_impl::auto_impl(&, Arc)]
pub trait TransactionPool: Clone + Debug + Send + Sync {
    /// The transaction type of the pool
    type Transaction: EthPoolTransaction;

    /// Returns stats about the pool and all sub-pools.
    fn pool_size(&self) -> PoolSize;

    /// Returns the block the pool is currently tracking.
    ///
    /// This tracks the block that the pool has last seen.
    fn block_info(&self) -> BlockInfo;

    /// Imports an _external_ transaction.
    ///
    /// This is intended to be used by the network to insert incoming transactions received over the
    /// p2p network.
    ///
    /// Consumer: P2P
    fn add_external_transaction(
        &self,
        transaction: Self::Transaction,
    ) -> impl Future<Output = PoolResult<AddedTransactionOutcome>> + Send {
        self.add_transaction(TransactionOrigin::External, transaction)
    }

    /// Imports all _external_ transactions
    ///
    /// Consumer: Utility
    fn add_external_transactions(
        &self,
        transactions: Vec<Self::Transaction>,
    ) -> impl Future<Output = Vec<PoolResult<AddedTransactionOutcome>>> + Send {
        self.add_transactions(TransactionOrigin::External, transactions)
    }

    /// Adds an _unvalidated_ transaction into the pool and subscribe to state changes.
    ///
    /// This is the same as [`TransactionPool::add_transaction`] but returns an event stream for the
    /// given transaction.
    ///
    /// Consumer: Custom
    fn add_transaction_and_subscribe(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> impl Future<Output = PoolResult<TransactionEvents>> + Send;

    /// Adds an _unvalidated_ transaction into the pool.
    ///
    /// Consumer: RPC
    fn add_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> impl Future<Output = PoolResult<AddedTransactionOutcome>> + Send;

    /// Admits a transaction only if its sender and nonce are unoccupied at insertion.
    ///
    /// Implementations must check active and withdrawn transactions atomically with insertion.
    /// The default rejects the request because a separate lookup cannot prevent replacement.
    fn add_transaction_without_replacement(
        &self,
        _origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> impl Future<Output = PoolResult<AddedTransactionOutcome>> + Send {
        async move {
            Err(PoolError::other(
                *transaction.hash(),
                "transaction pool does not support admission without replacement",
            ))
        }
    }

    /// Adds the given _unvalidated_ transactions into the pool.
    ///
    /// All transactions will use the same `origin`.
    ///
    /// Returns a list of results.
    ///
    /// Consumer: RPC
    fn add_transactions(
        &self,
        origin: TransactionOrigin,
        transactions: Vec<Self::Transaction>,
    ) -> impl Future<Output = Vec<PoolResult<AddedTransactionOutcome>>> + Send;

    /// Adds the given _unvalidated_ transactions into the pool.
    ///
    /// Each transaction is paired with its own [`TransactionOrigin`].
    ///
    /// Returns a list of results.
    ///
    /// Consumer: RPC
    fn add_transactions_with_origins(
        &self,
        transactions: Vec<(TransactionOrigin, Self::Transaction)>,
    ) -> impl Future<Output = Vec<PoolResult<AddedTransactionOutcome>>> + Send;

    /// Submit a consensus transaction directly to the pool
    fn add_consensus_transaction(
        &self,
        tx: Recovered<<Self::Transaction as PoolTransaction>::Consensus>,
        origin: TransactionOrigin,
    ) -> impl Future<Output = PoolResult<AddedTransactionOutcome>> + Send {
        async move {
            let tx_hash = *tx.tx_hash();

            let pool_transaction = match Self::Transaction::try_from_consensus(tx) {
                Ok(tx) => tx,
                Err(e) => return Err(PoolError::other(tx_hash, e.to_string())),
            };

            self.add_transaction(origin, pool_transaction).await
        }
    }

    /// Submit a consensus transaction and subscribe to event stream
    fn add_consensus_transaction_and_subscribe(
        &self,
        tx: Recovered<<Self::Transaction as PoolTransaction>::Consensus>,
        origin: TransactionOrigin,
    ) -> impl Future<Output = PoolResult<TransactionEvents>> + Send {
        async move {
            let tx_hash = *tx.tx_hash();

            let pool_transaction = match Self::Transaction::try_from_consensus(tx) {
                Ok(tx) => tx,
                Err(e) => return Err(PoolError::other(tx_hash, e.to_string())),
            };

            self.add_transaction_and_subscribe(origin, pool_transaction).await
        }
    }

    /// Returns a new transaction change event stream for the given transaction.
    ///
    /// Returns `None` if the transaction is not in the pool.
    fn transaction_event_listener(&self, tx_hash: TxHash) -> Option<TransactionEvents>;

    /// Returns a new transaction change event stream for _all_ transactions in the pool.
    fn all_transactions_event_listener(&self) -> AllTransactionsEvents<Self::Transaction>;

    /// Returns a new Stream that yields transactions hashes for new __pending__ transactions
    /// inserted into the pool that are allowed to be propagated.
    ///
    /// Note: This is intended for networking and will __only__ yield transactions that are allowed
    /// to be propagated over the network, see also [`TransactionListenerKind`].
    ///
    /// Consumer: RPC/P2P
    fn pending_transactions_listener(&self) -> Receiver<TxHash> {
        self.pending_transactions_listener_for(TransactionListenerKind::PropagateOnly)
    }

    /// Returns a new [Receiver] that yields transactions hashes for new __pending__ transactions
    /// inserted into the pending pool depending on the given [`TransactionListenerKind`] argument.
    fn pending_transactions_listener_for(&self, kind: TransactionListenerKind) -> Receiver<TxHash>;

    /// Returns a new stream that yields new valid transactions added to the pool.
    fn new_transactions_listener(&self) -> Receiver<NewTransactionEvent<Self::Transaction>> {
        self.new_transactions_listener_for(TransactionListenerKind::PropagateOnly)
    }

    /// Returns a new [Receiver] that yields blob "sidecars" (blobs w/ assoc. kzg
    /// commitments/proofs) for eip-4844 transactions inserted into the pool
    fn blob_transaction_sidecars_listener(&self) -> Receiver<NewBlobSidecar>;

    /// Returns a new stream that yields new valid transactions added to the pool
    /// depending on the given [`TransactionListenerKind`] argument.
    fn new_transactions_listener_for(
        &self,
        kind: TransactionListenerKind,
    ) -> Receiver<NewTransactionEvent<Self::Transaction>>;

    /// Returns a new Stream that yields new transactions added to the pending sub-pool.
    ///
    /// This is a convenience wrapper around [`Self::new_transactions_listener`] that filters for
    /// [`SubPool::Pending`](crate::SubPool).
    fn new_pending_pool_transactions_listener(
        &self,
    ) -> NewSubpoolTransactionStream<Self::Transaction> {
        NewSubpoolTransactionStream::new(
            self.new_transactions_listener_for(TransactionListenerKind::PropagateOnly),
            SubPool::Pending,
        )
    }

    /// Returns a new Stream that yields new transactions added to the basefee sub-pool.
    ///
    /// This is a convenience wrapper around [`Self::new_transactions_listener`] that filters for
    /// [`SubPool::BaseFee`](crate::SubPool).
    fn new_basefee_pool_transactions_listener(
        &self,
    ) -> NewSubpoolTransactionStream<Self::Transaction> {
        NewSubpoolTransactionStream::new(self.new_transactions_listener(), SubPool::BaseFee)
    }

    /// Returns a new Stream that yields new transactions added to the queued-pool.
    ///
    /// This is a convenience wrapper around [`Self::new_transactions_listener`] that filters for
    /// [`SubPool::Queued`](crate::SubPool).
    fn new_queued_transactions_listener(&self) -> NewSubpoolTransactionStream<Self::Transaction> {
        NewSubpoolTransactionStream::new(self.new_transactions_listener(), SubPool::Queued)
    }

    /// Returns a new Stream that yields new transactions added to the blob sub-pool.
    ///
    /// This is a convenience wrapper around [`Self::new_transactions_listener`] that filters for
    /// [`SubPool::Blob`](crate::SubPool).
    fn new_blob_pool_transactions_listener(
        &self,
    ) -> NewSubpoolTransactionStream<Self::Transaction> {
        NewSubpoolTransactionStream::new(self.new_transactions_listener(), SubPool::Blob)
    }

    /// Returns the _hashes_ of all transactions in the pool that are allowed to be propagated.
    ///
    /// This excludes hashes that aren't allowed to be propagated.
    ///
    /// Note: This returns a `Vec` but should guarantee that all hashes are unique.
    ///
    /// Consumer: P2P
    fn pooled_transaction_hashes(&self) -> Vec<TxHash>;

    /// Returns only the first `max` hashes of transactions in the pool.
    ///
    /// Consumer: P2P
    fn pooled_transaction_hashes_max(&self, max: usize) -> Vec<TxHash>;

    /// Returns the _full_ transaction objects all transactions in the pool that are allowed to be
    /// propagated.
    ///
    /// This is intended to be used by the network for the initial exchange of pooled transaction
    /// _hashes_
    ///
    /// Note: This returns a `Vec` but should guarantee that all transactions are unique.
    ///
    /// Caution: In case of blob transactions, this does not include the sidecar.
    ///
    /// Consumer: P2P
    fn pooled_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns only the first `max` transactions in the pool.
    ///
    /// Consumer: P2P
    fn pooled_transactions_max(
        &self,
        max: usize,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns converted [`PooledTransactionVariant`] for the given transaction hashes that are
    /// allowed to be propagated.
    ///
    /// This adheres to the expected behavior of
    /// [`GetPooledTransactions`](https://github.com/ethereum/devp2p/blob/master/caps/eth.md#getpooledtransactions-0x09):
    ///
    /// The transactions must be in same order as in the request, but it is OK to skip transactions
    /// which are not available.
    ///
    /// If the transaction is a blob transaction, the sidecar will be included.
    ///
    /// Consumer: P2P
    fn get_pooled_transaction_elements(
        &self,
        tx_hashes: Vec<TxHash>,
        limit: GetPooledTransactionLimit,
    ) -> Vec<<Self::Transaction as PoolTransaction>::Pooled>;

    /// Extends the given vector with pooled transactions for the given hashes that are allowed to
    /// be propagated.
    ///
    /// This adheres to the expected behavior of [`Self::get_pooled_transaction_elements`].
    ///
    /// Consumer: P2P
    fn append_pooled_transaction_elements(
        &self,
        tx_hashes: &[TxHash],
        limit: GetPooledTransactionLimit,
        out: &mut Vec<<Self::Transaction as PoolTransaction>::Pooled>,
    ) {
        out.extend(self.get_pooled_transaction_elements(tx_hashes.to_vec(), limit));
    }

    /// Returns pooled transactions for eth/72 peers, converted with
    /// [`PoolTransaction::pooled_without_blobs`]. The default counts blobs against the size limit.
    ///
    /// Consumer: P2P
    fn get_pooled_transaction_elements_without_blobs(
        &self,
        tx_hashes: Vec<TxHash>,
        limit: GetPooledTransactionLimit,
    ) -> Vec<<Self::Transaction as PoolTransaction>::Pooled> {
        self.get_pooled_transaction_elements(tx_hashes, limit)
            .into_iter()
            .filter_map(Self::Transaction::pooled_without_blobs)
            .collect()
    }

    /// Returns the pooled transaction variant for the given transaction hash.
    ///
    /// This adheres to the expected behavior of
    /// [`GetPooledTransactions`](https://github.com/ethereum/devp2p/blob/master/caps/eth.md#getpooledtransactions-0x09):
    ///
    /// If the transaction is a blob transaction, the sidecar will be included.
    ///
    /// It is expected that this variant represents the valid p2p format for full transactions.
    /// E.g. for EIP-4844 transactions this is the consensus transaction format with the blob
    /// sidecar.
    ///
    /// Consumer: P2P
    fn get_pooled_transaction_element(
        &self,
        tx_hash: TxHash,
    ) -> Option<Recovered<<Self::Transaction as PoolTransaction>::Pooled>>;

    /// Returns an iterator that yields transactions that are ready for block production.
    ///
    /// Consumer: Block production
    fn best_transactions(
        &self,
    ) -> Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<Self::Transaction>>>>;

    /// Returns an iterator that yields transactions that are ready for block production with the
    /// given base fee and optional blob fee attributes.
    ///
    /// Consumer: Block production
    fn best_transactions_with_attributes(
        &self,
        best_transactions_attributes: BestTransactionsAttributes,
    ) -> Box<dyn BestTransactions<Item = Arc<ValidPoolTransaction<Self::Transaction>>>>;

    /// Returns all transactions that can be included in the next block.
    ///
    /// This is primarily used for the `txpool_` RPC namespace:
    /// <https://geth.ethereum.org/docs/interacting-with-geth/rpc/ns-txpool> which distinguishes
    /// between `pending` and `queued` transactions, where `pending` are transactions ready for
    /// inclusion in the next block and `queued` are transactions that are ready for inclusion in
    /// future blocks.
    ///
    /// Consumer: RPC
    fn pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns a pending transaction if it exists and is ready for immediate execution
    /// (i.e., has the lowest nonce among the sender's pending transactions).
    fn get_pending_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.best_transactions().find(|tx| tx.sender() == sender && tx.nonce() == nonce)
    }

    /// Returns first `max` transactions that can be included in the next block.
    /// See <https://github.com/paradigmxyz/reth/issues/12767#issuecomment-2493223579>
    ///
    /// Consumer: Block production
    fn pending_transactions_max(
        &self,
        max: usize,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all transactions that can be included in _future_ blocks.
    ///
    /// This and [`Self::pending_transactions`] are mutually exclusive.
    ///
    /// Consumer: RPC
    fn queued_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns the number of transactions that are ready for inclusion in the next block and the
    /// number of transactions that are ready for inclusion in future blocks: `(pending, queued)`.
    fn pending_and_queued_txn_count(&self) -> (usize, usize);

    /// Returns all transactions that are currently in the pool grouped by whether they are ready
    /// for inclusion in the next block or not.
    ///
    /// This is primarily used for the `txpool_` namespace: <https://geth.ethereum.org/docs/interacting-with-geth/rpc/ns-txpool>
    ///
    /// Consumer: RPC
    fn all_transactions(&self) -> AllPoolTransactions<Self::Transaction>;

    /// Returns all transactions of the given sender that are currently in the pool, grouped by
    /// whether they are ready for inclusion in the next block or not.
    ///
    /// Both groups are collected from one snapshot of the pool, so a transaction that is moved
    /// between sub-pools concurrently shows up in exactly one of them.
    ///
    /// Consumer: RPC
    fn all_transactions_by_sender(&self, sender: Address)
        -> AllPoolTransactions<Self::Transaction>;

    /// Returns the _hashes_ of all transactions regardless of whether they can be propagated or
    /// not.
    ///
    /// Unlike [`Self::pooled_transaction_hashes`] this doesn't consider whether the transaction can
    /// be propagated or not.
    ///
    /// Note: This returns a `Vec` but should guarantee that all hashes are unique.
    ///
    /// Consumer: Utility
    fn all_transaction_hashes(&self) -> Vec<TxHash>;

    /// Removes a single transaction corresponding to the given hash.
    ///
    /// Note: This removes the transaction as if it got discarded (_not_ mined).
    ///
    /// Returns the removed transaction if it was found in the pool.
    ///
    /// Consumer: Utility
    fn remove_transaction(
        &self,
        hash: TxHash,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.remove_transactions(vec![hash]).pop()
    }

    /// Removes all transactions corresponding to the given hashes.
    ///
    /// Note: This removes the transactions as if they got discarded (_not_ mined).
    ///
    /// Consumer: Utility
    fn remove_transactions(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Removes all transactions corresponding to the given hashes.
    ///
    /// Also removes all _dependent_ transactions.
    ///
    /// Consumer: Utility
    fn remove_transactions_and_descendants(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Removes all transactions from the given sender
    ///
    /// Consumer: Utility
    fn remove_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Prunes a single transaction from the pool.
    ///
    /// This is similar to [`Self::remove_transaction`] but treats the transaction as _mined_
    /// rather than discarded. The key difference is that pruning does **not** park descendant
    /// transactions: their nonce requirements are considered satisfied, so they remain in whatever
    /// sub-pool they currently occupy and can be included in the next block.
    ///
    /// In contrast, [`Self::remove_transaction`] treats the removal as a discard, which
    /// introduces a nonce gap and moves all descendant transactions to the queued (parked)
    /// sub-pool.
    ///
    /// Returns the pruned transaction if it existed in the pool.
    ///
    /// Consumer: Utility
    fn prune_transaction(
        &self,
        hash: TxHash,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.prune_transactions(vec![hash]).pop()
    }

    /// Prunes all transactions corresponding to the given hashes from the pool.
    ///
    /// This behaves like [`Self::prune_transaction`] but for multiple transactions at once.
    /// Each transaction is removed as if it was mined: descendant transactions are **not** parked
    /// and their nonce requirements are considered satisfied.
    ///
    /// This is useful for scenarios like Flashblocks where transactions are committed across
    /// multiple partial blocks without a canonical state update: previously committed transactions
    /// can be pruned so that the best-transactions iterator yields their descendants in the
    /// correct priority order.
    ///
    /// Consumer: Utility
    fn prune_transactions(
        &self,
        hashes: Vec<TxHash>,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Retains only those hashes that are unknown to the pool.
    ///
    /// In other words, removes all transactions from the given set that are currently present in
    /// the pool.
    ///
    /// Consumer: P2P
    fn retain_unknown<A>(&self, announcement: &mut A)
    where
        A: HandleMempoolData;

    /// Retains only those hashes that are known to the pool.
    ///
    /// In other words, removes all transactions from the given set that are not currently present
    /// in the pool.
    ///
    /// Consumer: P2P
    fn retain_contains<A>(&self, announcement: &mut A)
    where
        A: HandleMempoolData;

    /// Returns if the transaction for the given hash is already included in this pool.
    fn contains(&self, tx_hash: &TxHash) -> bool {
        self.get(tx_hash).is_some()
    }

    /// Returns the transaction for the given hash.
    fn get(&self, tx_hash: &TxHash) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all transaction objects for the given hashes.
    ///
    /// Caution: In case of blob transactions, this does not include the sidecar.
    fn get_all(&self, txs: Vec<TxHash>) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Notify the pool about transactions that are propagated to peers.
    ///
    /// Consumer: P2P
    fn on_propagated(&self, txs: PropagatedTransactions);

    /// Returns all transactions sent by a given user
    fn get_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all pending transactions filtered by predicate
    fn get_pending_transactions_with_predicate(
        &self,
        predicate: impl FnMut(&ValidPoolTransaction<Self::Transaction>) -> bool,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all pending transactions sent by a given user
    fn get_pending_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all queued transactions sent by a given user
    fn get_queued_transactions_by_sender(
        &self,
        sender: Address,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns the highest transaction sent by a given user
    fn get_highest_transaction_by_sender(
        &self,
        sender: Address,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns the transaction with the highest nonce that is executable given the on chain nonce.
    /// In other words the highest non nonce gapped transaction.
    ///
    /// Note: The next pending pooled transaction must have the on chain nonce.
    ///
    /// For example, for a given on chain nonce of `5`, the next transaction must have that nonce.
    /// If the pool contains txs `[5,6,7]` this returns tx `7`.
    /// If the pool contains txs `[6,7]` this returns `None` because the next valid nonce (5) is
    /// missing, which means txs `[6,7]` are nonce gapped.
    fn get_highest_consecutive_transaction_by_sender(
        &self,
        sender: Address,
        on_chain_nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns a transaction sent by a given user and a nonce
    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
    ) -> Option<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all transactions that where submitted with the given [`TransactionOrigin`]
    fn get_transactions_by_origin(
        &self,
        origin: TransactionOrigin,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all pending transactions filtered by [`TransactionOrigin`]
    fn get_pending_transactions_by_origin(
        &self,
        origin: TransactionOrigin,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>>;

    /// Returns all transactions that where submitted as [`TransactionOrigin::Local`]
    fn get_local_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.get_transactions_by_origin(TransactionOrigin::Local)
    }

    /// Returns all transactions that where submitted as [`TransactionOrigin::Private`]
    fn get_private_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.get_transactions_by_origin(TransactionOrigin::Private)
    }

    /// Returns all transactions that where submitted as [`TransactionOrigin::External`]
    fn get_external_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.get_transactions_by_origin(TransactionOrigin::External)
    }

    /// Returns all pending transactions that where submitted as [`TransactionOrigin::Local`]
    fn get_local_pending_transactions(&self) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.get_pending_transactions_by_origin(TransactionOrigin::Local)
    }

    /// Returns all pending transactions that where submitted as [`TransactionOrigin::Private`]
    fn get_private_pending_transactions(
        &self,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.get_pending_transactions_by_origin(TransactionOrigin::Private)
    }

    /// Returns all pending transactions that where submitted as [`TransactionOrigin::External`]
    fn get_external_pending_transactions(
        &self,
    ) -> Vec<Arc<ValidPoolTransaction<Self::Transaction>>> {
        self.get_pending_transactions_by_origin(TransactionOrigin::External)
    }

    /// Returns a set of all senders of transactions in the pool
    fn unique_senders(&self) -> AddressSet;

    /// Returns the [`BlobTransactionSidecarVariant`] for the given transaction hash if it exists in
    /// the blob store.
    fn get_blob(
        &self,
        tx_hash: TxHash,
    ) -> Result<Option<Arc<BlobTransactionSidecarVariant>>, BlobStoreError>;

    /// Returns all [`BlobTransactionSidecarVariant`] for the given transaction hashes if they
    /// exists in the blob store.
    ///
    /// This only returns the blobs that were found in the store.
    /// If there's no blob it will not be returned.
    fn get_all_blobs(
        &self,
        tx_hashes: Vec<TxHash>,
    ) -> Result<Vec<(TxHash, Arc<BlobTransactionSidecarVariant>)>, BlobStoreError>;

    /// Returns the exact [`BlobTransactionSidecarVariant`] for the given transaction hashes in the
    /// order they were requested.
    ///
    /// Returns an error if any of the blobs are not found in the blob store.
    fn get_all_blobs_exact(
        &self,
        tx_hashes: Vec<TxHash>,
    ) -> Result<Vec<Arc<BlobTransactionSidecarVariant>>, BlobStoreError>;

    /// Return the [`BlobAndProofV1`]s for a list of blob versioned hashes.
    fn get_blobs_for_versioned_hashes_v1(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV1>>, BlobStoreError>;

    /// Return the [`BlobAndProofV2`]s for a list of blob versioned hashes.
    /// Blobs and proofs are returned only if they are present for _all_ of the requested versioned
    /// hashes.
    fn get_blobs_for_versioned_hashes_v2(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Option<Vec<BlobAndProofV2>>, BlobStoreError>;

    /// Return the [`BlobAndProofV2`]s for a list of blob versioned hashes.
    ///
    /// The response is always the same length as the request. Missing or older-version blobs are
    /// returned as `None` elements.
    fn get_blobs_for_versioned_hashes_v3(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<Option<BlobAndProofV2>>, BlobStoreError>;

    /// Return the [`BlobCellsAndProofsV1`]s for a list of blob versioned hashes and requested cell
    /// indices.
    ///
    /// The response is always the same length as the request. Missing or older-version blobs are
    /// returned as `None` elements.
    fn get_blobs_for_versioned_hashes_v4(
        &self,
        versioned_hashes: &[B256],
        cell_mask: BlobCellMask,
    ) -> Result<Vec<Option<BlobCellsAndProofsV1>>, BlobStoreError>;

    /// Return whether each requested blob versioned hash is available.
    ///
    /// The response is always the same length and order as the request.
    fn has_blobs_for_versioned_hashes(
        &self,
        versioned_hashes: &[B256],
    ) -> Result<Vec<bool>, BlobStoreError>;

    /// Returns the blob store used by the pool.
    fn blob_store(&self) -> Box<dyn BlobStore>;

    /// Returns the largest transaction data, in bytes, the pool accepts, see
    /// [`TransactionValidator::max_tx_input_bytes`].
    fn max_tx_input_bytes(&self) -> usize {
        DEFAULT_MAX_TX_INPUT_BYTES
    }

    /// Returns the KZG settings the pool checks blob proofs with, see
    /// [`TransactionValidator::kzg_settings`].
    fn kzg_settings(&self) -> EnvKzgSettings {
        EnvKzgSettings::Default
    }

    /// Adds the `cells` of a sampled blob transaction to the cells stored for it, and marks them
    /// available. The cells must already be checked against the stored proofs.
    ///
    /// Returns the columns the transaction holds afterwards, unchanged if it isn't pooled with the
    /// stored cells it advertises. Returns `None` if it isn't pooled, and by default for pools that
    /// don't store samples. Calls for one transaction must not overlap.
    fn add_sample_cells(
        &self,
        _hash: TxHash,
        _cells: BlobTransactionCellSidecar,
    ) -> Option<BlobCellMask> {
        None
    }
}

/// Extension for [`TransactionPool`] trait that allows to set the current block info.
#[auto_impl::auto_impl(&, Arc)]
pub trait TransactionPoolExt: TransactionPool {
    /// The block type used for chain tip updates.
    type Block: Block;

    /// Sets the current block info for the pool.
    fn set_block_info(&self, info: BlockInfo);

    /// Event listener for when the pool needs to be updated.
    ///
    /// Implementers need to update the pool accordingly:
    ///
    /// ## Fee changes
    ///
    /// The [`CanonicalStateUpdate`] includes the base and blob fee of the pending block, which
    /// affects the dynamic fee requirement of pending transactions in the pool.
    ///
    /// ## EIP-4844 Blob transactions
    ///
    /// Mined blob transactions need to be removed from the pool, but from the pool only. The blob
    /// sidecar must not be removed from the blob store. Only after a blob transaction is
    /// finalized, its sidecar is removed from the blob store. This ensures that in case of a reorg,
    /// the sidecar is still available.
    fn on_canonical_state_change(&self, update: CanonicalStateUpdate<'_, Self::Block>);

    /// Applies a canonical update with the executed account changes when available.
    fn on_canonical_state_change_with_execution(
        &self,
        update: CanonicalStateUpdate<'_, Self::Block>,
        _state: &evm2::block::BundleState,
    ) {
        self.on_canonical_state_change(update);
    }

    /// Revalidates frames withdrawn by canonical state updates.
    /// Also call this after changing the head through [`Self::set_block_info`].
    fn revalidate_frame_transactions(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Updates the accounts in the pool
    fn update_accounts(&self, accounts: Vec<ChangedAccount>);

    /// Deletes the blob sidecar for the given transaction from the blob store
    fn delete_blob(&self, tx: B256);

    /// Deletes multiple blob sidecars from the blob store
    fn delete_blobs(&self, txs: Vec<B256>);

    /// Maintenance function to cleanup blobs that are no longer needed.
    fn cleanup_blobs(&self);
}

/// Extension for [`TransactionPool`] that exposes the pool's underlying [`TransactionValidator`].
///
/// This is implemented by pools that validate transactions through a single validator before
/// insertion (e.g. [`Pool`](crate::Pool)). It lets consumers and wrapper pools reach the validator
/// directly, for example to validate a transaction without inserting it into the pool.
pub trait ValidatingPool: TransactionPool {
    /// The validator used to validate transactions before they are inserted into the pool.
    type Validator: TransactionValidator<Transaction = Self::Transaction>;

    /// Returns a reference to the pool's transaction validator.
    fn validator(&self) -> &Self::Validator;

    /// Validates the given transaction without inserting it into the pool.
    ///
    /// This is a convenience wrapper around [`TransactionValidator::validate_transaction`].
    fn validate(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> impl Future<Output = TransactionValidationOutcome<Self::Transaction>> + Send {
        self.validator().validate_transaction(origin, transaction)
    }
}

/// A Helper type that bundles all transactions in the pool.
#[derive(Debug, Clone)]
pub struct AllPoolTransactions<T: PoolTransaction> {
    /// Transactions that are ready for inclusion in the next block.
    pub pending: Vec<Arc<ValidPoolTransaction<T>>>,
    /// Transactions that are ready for inclusion in _future_ blocks, but are currently parked,
    /// because they depend on other transactions that are not yet included in the pool (nonce gap)
    /// or otherwise blocked.
    pub queued: Vec<Arc<ValidPoolTransaction<T>>>,
}

// === impl AllPoolTransactions ===

impl<T: PoolTransaction> AllPoolTransactions<T> {
    /// Returns the combined number of all transactions.
    pub const fn count(&self) -> usize {
        self.pending.len() + self.queued.len()
    }

    /// Returns an iterator over all pending and queued transactions.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<ValidPoolTransaction<T>>> + '_ {
        self.pending.iter().chain(self.queued.iter())
    }

    /// Returns an iterator over all pending [`Recovered`] transactions.
    pub fn pending_recovered(&self) -> impl Iterator<Item = Recovered<T::Consensus>> + '_ {
        self.pending.iter().map(|tx| tx.to_consensus())
    }

    /// Returns an iterator over all queued [`Recovered`] transactions.
    pub fn queued_recovered(&self) -> impl Iterator<Item = Recovered<T::Consensus>> + '_ {
        self.queued.iter().map(|tx| tx.to_consensus())
    }

    /// Returns an iterator over all transactions, both pending and queued.
    pub fn all(&self) -> impl Iterator<Item = Recovered<T::Consensus>> + '_ {
        self.pending.iter().chain(self.queued.iter()).map(|tx| tx.to_consensus())
    }
}

impl<T: PoolTransaction> Default for AllPoolTransactions<T> {
    fn default() -> Self {
        Self { pending: Default::default(), queued: Default::default() }
    }
}

impl<T: PoolTransaction> IntoIterator for AllPoolTransactions<T> {
    type Item = Arc<ValidPoolTransaction<T>>;
    type IntoIter = std::iter::Chain<
        std::vec::IntoIter<Arc<ValidPoolTransaction<T>>>,
        std::vec::IntoIter<Arc<ValidPoolTransaction<T>>>,
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.pending.into_iter().chain(self.queued)
    }
}

/// Represents transactions that were propagated over the network.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct PropagatedTransactions(pub B256Map<Vec<PropagateKind>>);

impl PropagatedTransactions {
    /// Records a propagation of a transaction to a peer.
    pub fn record(&mut self, hash: TxHash, kind: PropagateKind) {
        self.0.entry(hash).or_default().push(kind);
    }

    /// Returns the number of distinct transactions that were propagated.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns true if no transactions were propagated.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the propagation info for a specific transaction.
    pub fn get(&self, hash: &TxHash) -> Option<&[PropagateKind]> {
        self.0.get(hash).map(Vec::as_slice)
    }
}

impl IntoIterator for PropagatedTransactions {
    type Item = (TxHash, Vec<PropagateKind>);
    type IntoIter = alloy_primitives::map::hash_map::IntoIter<TxHash, Vec<PropagateKind>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// Represents how a transaction was propagated over the network.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum PropagateKind {
    /// The full transaction object was sent to the peer.
    ///
    /// This is equivalent to the `Transaction` message
    Full(PeerId),
    /// Only the Hash was propagated to the peer.
    Hash(PeerId),
}

// === impl PropagateKind ===

impl PropagateKind {
    /// Returns the peer the transaction was sent to
    pub const fn peer(&self) -> &PeerId {
        match self {
            Self::Full(peer) | Self::Hash(peer) => peer,
        }
    }

    /// Returns true if the transaction was sent as a full transaction
    pub const fn is_full(&self) -> bool {
        matches!(self, Self::Full(_))
    }

    /// Returns true if the transaction was sent as a hash
    pub const fn is_hash(&self) -> bool {
        matches!(self, Self::Hash(_))
    }
}

impl From<PropagateKind> for PeerId {
    fn from(value: PropagateKind) -> Self {
        match value {
            PropagateKind::Full(peer) | PropagateKind::Hash(peer) => peer,
        }
    }
}

/// This type represents a new blob sidecar that has been stored in the transaction pool's
/// blobstore; it includes the `TransactionHash` of the blob transaction along with the assoc.
/// sidecar (blobs, commitments, proofs)
#[derive(Debug, Clone)]
pub struct NewBlobSidecar {
    /// hash of the EIP-4844 transaction.
    pub tx_hash: TxHash,
    /// the blob transaction sidecar.
    pub sidecar: Arc<BlobTransactionSidecarVariant>,
}

/// Where the transaction originates from.
///
/// Depending on where the transaction was picked up, it affects how the transaction is handled
/// internally, e.g. limits for simultaneous transaction of one sender.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum TransactionOrigin {
    /// Transaction is coming from a local source.
    #[default]
    Local,
    /// Transaction has been received externally.
    ///
    /// This is usually considered an "untrusted" source, for example received from another in the
    /// network.
    External,
    /// Transaction is originated locally and is intended to remain private.
    ///
    /// This type of transaction should not be propagated to the network. It's meant for
    /// private usage within the local node only.
    Private,
}

// === impl TransactionOrigin ===

impl TransactionOrigin {
    /// Whether the transaction originates from a local source.
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    /// Whether the transaction originates from an external source.
    pub const fn is_external(&self) -> bool {
        matches!(self, Self::External)
    }
    /// Whether the transaction originates from a private source.
    pub const fn is_private(&self) -> bool {
        matches!(self, Self::Private)
    }
}

/// Represents the kind of update to the canonical state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolUpdateKind {
    /// The update was due to a block commit.
    Commit,
    /// The update was due to a reorganization.
    Reorg,
}

/// Represents changes after a new canonical block or range of canonical blocks was added to the
/// chain.
///
/// It is expected that this is only used if the added blocks are canonical to the pool's last known
/// block hash. In other words, the first added block of the range must be the child of the last
/// known block hash.
///
/// This is used to update the pool state accordingly.
#[derive(Clone, Debug)]
pub struct CanonicalStateUpdate<'a, B: Block> {
    /// Hash of the tip block.
    pub new_tip: &'a SealedBlock<B>,
    /// EIP-1559 Base fee of the _next_ (pending) block
    ///
    /// The base fee of a block depends on the utilization of the last block and its base fee.
    pub pending_block_base_fee: u64,
    /// EIP-4844 blob fee of the _next_ (pending) block
    ///
    /// Only after Cancun
    pub pending_block_blob_fee: Option<u128>,
    /// A set of changed accounts across a range of blocks.
    pub changed_accounts: Vec<ChangedAccount>,
    /// All mined transactions in the block range.
    pub mined_transactions: Vec<B256>,
    /// The kind of update to the canonical state.
    pub update_kind: PoolUpdateKind,
}

impl<B> CanonicalStateUpdate<'_, B>
where
    B: Block,
{
    /// Returns the number of the tip block.
    pub fn number(&self) -> u64 {
        self.new_tip.number()
    }

    /// Returns the hash of the tip block.
    pub fn hash(&self) -> B256 {
        self.new_tip.hash()
    }

    /// Timestamp of the latest chain update
    pub fn timestamp(&self) -> u64 {
        self.new_tip.timestamp()
    }

    /// Returns the block info for the tip block.
    pub fn block_info(&self) -> BlockInfo {
        BlockInfo {
            block_gas_limit: self.new_tip.gas_limit(),
            last_seen_block_hash: self.hash(),
            last_seen_block_number: self.number(),
            pending_basefee: self.pending_block_base_fee,
            pending_blob_fee: self.pending_block_blob_fee,
        }
    }
}

impl<B> fmt::Display for CanonicalStateUpdate<'_, B>
where
    B: Block,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanonicalStateUpdate")
            .field("hash", &self.hash())
            .field("number", &self.number())
            .field("pending_block_base_fee", &self.pending_block_base_fee)
            .field("pending_block_blob_fee", &self.pending_block_blob_fee)
            .field("changed_accounts", &self.changed_accounts.len())
            .field("mined_transactions", &self.mined_transactions.len())
            .finish()
    }
}

/// Alias to restrict the [`BestTransactions`] items to the pool's transaction type.
pub type BestTransactionsFor<Pool> = Box<
    dyn BestTransactions<Item = Arc<ValidPoolTransaction<<Pool as TransactionPool>::Transaction>>>,
>;

/// An `Iterator` that only returns transactions that are ready to be executed.
///
/// This makes no assumptions about the order of the transactions, but expects that _all_
/// transactions are valid (no nonce gaps.) for the tracked state of the pool.
///
/// Note: this iterator will always return the best transaction that it currently knows.
/// There is no guarantee transactions will be returned sequentially in decreasing
/// priority order.
pub trait BestTransactions: Iterator + Send {
    /// Mark the transaction as invalid.
    ///
    /// Implementers must ensure all subsequent transaction _don't_ depend on this transaction.
    /// In other words, this must remove the given transaction _and_ drain all transaction that
    /// depend on it.
    fn mark_invalid(&mut self, transaction: &Self::Item, kind: InvalidPoolTransactionError);

    /// An iterator may be able to receive additional pending transactions that weren't present it
    /// the pool when it was created.
    ///
    /// This ensures that iterator will return the best transaction that it currently knows and not
    /// listen to pool updates.
    fn no_updates(&mut self);

    /// Allows newly received transactions to be yielded even if their priority is higher than a
    /// transaction that was already yielded.
    ///
    /// This is useful for long-lived consumers that prefer seeing every update over preserving
    /// decreasing priority order. The default implementation leaves the iterator's ordering
    /// behavior unchanged. Implementations must still preserve transaction dependency ordering.
    fn allow_updates_out_of_order(&mut self) {}

    /// Convenience function for [`Self::no_updates`] that returns the iterator again.
    fn without_updates(mut self) -> Self
    where
        Self: Sized,
    {
        self.no_updates();
        self
    }

    /// Skip all blob transactions.
    ///
    /// There's only limited blob space available in a block, once exhausted, EIP-4844 transactions
    /// can no longer be included.
    ///
    /// If called then the iterator will no longer yield blob transactions.
    ///
    /// Note: this will also exclude any transactions that depend on blob transactions.
    fn skip_blobs(&mut self) {
        self.set_skip_blobs(true);
    }

    /// Controls whether the iterator skips blob transactions or not.
    ///
    /// If set to true, no blob transactions will be returned.
    fn set_skip_blobs(&mut self, skip_blobs: bool);

    /// Convenience function for [`Self::skip_blobs`] that returns the iterator again.
    fn without_blobs(mut self) -> Self
    where
        Self: Sized,
    {
        self.skip_blobs();
        self
    }

    /// Creates an iterator which uses a closure to determine whether a transaction should be
    /// returned by the iterator.
    ///
    /// All items the closure returns false for are marked as invalid via [`Self::mark_invalid`] and
    /// descendant transactions will be skipped.
    fn filter_transactions<P>(self, predicate: P) -> BestTransactionFilter<Self, P>
    where
        P: FnMut(&Self::Item) -> bool,
        Self: Sized,
    {
        BestTransactionFilter::new(self, predicate)
    }
}

impl<T> BestTransactions for Box<T>
where
    T: BestTransactions + ?Sized,
{
    fn mark_invalid(&mut self, transaction: &Self::Item, kind: InvalidPoolTransactionError) {
        (**self).mark_invalid(transaction, kind)
    }

    fn no_updates(&mut self) {
        (**self).no_updates();
    }

    fn allow_updates_out_of_order(&mut self) {
        (**self).allow_updates_out_of_order();
    }

    fn skip_blobs(&mut self) {
        (**self).skip_blobs();
    }

    fn set_skip_blobs(&mut self, skip_blobs: bool) {
        (**self).set_skip_blobs(skip_blobs);
    }
}

/// A no-op implementation that yields no transactions.
impl<T> BestTransactions for std::iter::Empty<T> {
    fn mark_invalid(&mut self, _tx: &T, _kind: InvalidPoolTransactionError) {}

    fn no_updates(&mut self) {}

    fn skip_blobs(&mut self) {}

    fn set_skip_blobs(&mut self, _skip_blobs: bool) {}
}

/// A filter that allows to check if a transaction satisfies a set of conditions
pub trait TransactionFilter {
    /// The type of the transaction to check.
    type Transaction;

    /// Returns true if the transaction satisfies the conditions.
    fn is_valid(&self, transaction: &Self::Transaction) -> bool;
}

/// A no-op implementation of [`TransactionFilter`] which
/// marks all transactions as valid.
#[derive(Debug, Clone)]
pub struct NoopTransactionFilter<T>(std::marker::PhantomData<T>);

// We can't derive Default because this forces T to be
// Default as well, which isn't necessary.
impl<T> Default for NoopTransactionFilter<T> {
    fn default() -> Self {
        Self(std::marker::PhantomData)
    }
}

impl<T> TransactionFilter for NoopTransactionFilter<T> {
    type Transaction = T;

    fn is_valid(&self, _transaction: &Self::Transaction) -> bool {
        true
    }
}

/// A Helper type that bundles the best transactions attributes together.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct BestTransactionsAttributes {
    /// The base fee attribute for best transactions.
    pub basefee: u64,
    /// The blob fee attribute for best transactions.
    pub blob_fee: Option<u64>,
}

// === impl BestTransactionsAttributes ===

impl BestTransactionsAttributes {
    /// Creates a new `BestTransactionsAttributes` with the given basefee and blob fee.
    pub const fn new(basefee: u64, blob_fee: Option<u64>) -> Self {
        Self { basefee, blob_fee }
    }

    /// Creates a new `BestTransactionsAttributes` with the given basefee.
    pub const fn base_fee(basefee: u64) -> Self {
        Self::new(basefee, None)
    }

    /// Sets the given blob fee.
    pub const fn with_blob_fee(mut self, blob_fee: u64) -> Self {
        self.blob_fee = Some(blob_fee);
        self
    }
}

/// Trait for transaction types stored in the transaction pool.
///
/// This trait represents the actual transaction object stored in the mempool, which includes not
/// only the transaction data itself but also additional metadata needed for efficient pool
/// operations. Implementations typically cache values that are frequently accessed during
/// transaction ordering, validation, and eviction.
///
/// ## Key Responsibilities
///
/// 1. **Metadata Caching**: Store computed values like address, cost and encoded size
/// 2. **Representation Conversion**: Handle conversions between consensus and pooled
///    representations
/// 3. **Validation Support**: Provide methods for pool-specific validation rules
///
/// ## Cached Metadata
///
/// Implementations should cache frequently accessed values to avoid recomputation:
/// - **Address**: Recovered sender address of the transaction
/// - **Cost**: Max amount spendable (gas × price + value + blob costs)
/// - **Size**: RLP encoded length for mempool size limits
///
/// See [`EthPooledTransaction`] for a reference implementation.
///
/// ## Transaction Representations
///
/// This trait abstracts over the different representations a transaction can have:
///
/// 1. **Consensus representation** (`Consensus` associated type): The canonical form included in
///    blocks
///    - Compact representation without networking metadata
///    - For EIP-4844: includes only blob hashes, not the actual blobs
///    - Used for block execution and state transitions
///
/// 2. **Pooled representation** (`Pooled` associated type): The form used for network propagation
///    - May include additional data for validation
///    - For EIP-4844: includes full blob sidecars (blobs, commitments, proofs)
///    - Used for mempool validation and p2p gossiping
///
/// ## Why Two Representations?
///
/// This distinction is necessary because:
///
/// - **EIP-4844 blob transactions**: Require large blob sidecars for validation that would bloat
///   blocks if included. Only blob hashes are stored on-chain.
///
/// - **Network efficiency**: Blob transactions are not broadcast to all peers automatically but
///   must be explicitly requested to reduce bandwidth usage.
///
/// - **Special transactions**: Some transactions (like OP deposit transactions) exist only in
///   consensus format and are never in the mempool.
///
/// ## Conversion Rules
///
/// - `Consensus` → `Pooled`: May fail for transactions that cannot be pooled (e.g., OP deposit
///   transactions, blob transactions without sidecars)
/// - `Pooled` → `Consensus`: Always succeeds (pooled is a superset)
pub trait PoolTransaction:
    alloy_consensus::Transaction + InMemorySize + Debug + Send + Sync + Clone
{
    /// Associated error type for the `try_from_consensus` method.
    type TryFromConsensusError: fmt::Display;

    /// Associated type representing the raw consensus variant of the transaction.
    type Consensus: SignedTransaction;

    /// Associated type representing the recovered pooled variant of the transaction.
    type Pooled: TryFrom<Self::Consensus, Error = Self::TryFromConsensusError> + SignedTransaction;

    /// Returns whether the transaction references blobs and therefore requires a sidecar in its
    /// pooled representation.
    fn is_blob_transaction(&self) -> bool {
        self.is_eip4844() || self.blob_versioned_hashes().is_some_and(|hashes| !hashes.is_empty())
    }

    /// Gas required in each block dimension for admission under the pool's gas schedule.
    fn gas_reservations(&self) -> (u64, u64) {
        let gas = self.gas_limit();
        match self.frame_transaction() {
            Some(tx) => {
                let state = tx.total_frame_state_gas_limit();
                (gas.checked_sub(state).unwrap_or(u64::MAX), state)
            }
            None => (gas, gas),
        }
    }

    /// Define a method to convert from the `Consensus` type to `Self`
    ///
    /// This conversion may fail for transactions that are valid for inclusion in blocks
    /// but cannot exist in the transaction pool. Examples include:
    ///
    /// - **OP Deposit transactions**: These are special system transactions that are directly
    ///   included in blocks by the sequencer/validator and never enter the mempool
    /// - **Blob transactions without sidecars**: After being included in a block, the sidecar data
    ///   is pruned, making the consensus transaction unpoolable
    fn try_from_consensus(
        tx: Recovered<Self::Consensus>,
    ) -> Result<Self, Self::TryFromConsensusError> {
        Ok(Self::from_pooled(tx.try_convert()?))
    }

    /// Clone the transaction into a consensus variant.
    ///
    /// This method is preferred when the [`PoolTransaction`] already wraps the consensus variant.
    fn clone_into_consensus(&self) -> Recovered<Self::Consensus> {
        self.clone().into_consensus()
    }

    /// Returns the EIP-2718 encoded consensus transaction.
    ///
    /// Implementations that synthesize the consensus representation should override this method.
    fn encoded_2718_consensus(&self) -> Bytes {
        self.consensus_ref().encoded_2718().into()
    }

    /// Returns a reference to the consensus transaction with the recovered sender.
    fn consensus_ref(&self) -> Recovered<&Self::Consensus>;

    /// Define a method to convert from the `Self` type to `Consensus`
    fn into_consensus(self) -> Recovered<Self::Consensus>;

    /// Converts the transaction into consensus format while preserving the EIP-2718 encoded bytes.
    /// This is used to optimize transaction execution by reusing cached encoded bytes instead of
    /// re-encoding the transaction. The cached bytes are particularly useful in payload building
    /// where the same transaction may be executed multiple times.
    fn into_consensus_with2718(self) -> WithEncoded<Recovered<Self::Consensus>> {
        self.into_consensus().into_encoded()
    }

    /// Define a method to convert from the `Pooled` type to `Self`
    fn from_pooled(pooled: Recovered<Self::Pooled>) -> Self;

    /// Recovers and converts a pooled transaction into this pool transaction type.
    ///
    /// Implementations can override this to combine signature recovery with construction of
    /// transaction-specific cached metadata.
    fn try_recover(pooled: Self::Pooled) -> Result<Self, Self::Pooled> {
        pooled.try_into_recovered().map(Self::from_pooled)
    }

    /// Recovers and converts a pooled transaction using the provided sender recovery cache.
    fn try_recover_with_cache(
        pooled: Self::Pooled,
        cache: &reth_evm::SenderRecoveryCache,
    ) -> Result<Self, Self::Pooled> {
        match cache.recover(&pooled) {
            Ok(signer) => Ok(Self::from_pooled(Recovered::new_unchecked(pooled, signer))),
            Err(_) => Err(pooled),
        }
    }

    /// Recovers and converts a pooled transaction, using the sender recovery cache if provided.
    ///
    /// Delegates to [`Self::try_recover`] when no cache is configured.
    fn try_recover_with_cache_opt(
        pooled: Self::Pooled,
        cache: Option<&reth_evm::SenderRecoveryCache>,
    ) -> Result<Self, Self::Pooled> {
        match cache {
            Some(cache) => Self::try_recover_with_cache(pooled, cache),
            None => Self::try_recover(pooled),
        }
    }

    /// Decodes and recovers a raw transaction into this pool transaction type.
    ///
    /// Implementations can override this to avoid constructing the pooled transaction as an
    /// intermediate value when the raw representation can be converted directly into `Self`.
    /// RPC uses this hook when no sender recovery cache is configured. Override
    /// [`Self::recover_raw_transaction_with_cache`] to specialize the cached path as well.
    fn recover_raw_transaction(data: &[u8]) -> Result<Self, RawPoolTransactionError> {
        Self::try_recover(Self::decode_raw_transaction(data)?)
            .map_err(|_| RawPoolTransactionError::InvalidTransactionSignature)
    }

    /// Decodes and recovers a raw pool transaction using the provided sender recovery cache.
    ///
    /// RPC uses this hook when a sender recovery cache is configured. Implementations can override
    /// it to reuse the raw bytes or encoded length during recovery and construction. The default
    /// implementation decodes and recovers separately; it does not call
    /// [`Self::recover_raw_transaction`].
    fn recover_raw_transaction_with_cache(
        data: &[u8],
        cache: &reth_evm::SenderRecoveryCache,
    ) -> Result<Self, RawPoolTransactionError> {
        Self::try_recover_with_cache(Self::decode_raw_transaction(data)?, cache)
            .map_err(|_| RawPoolTransactionError::InvalidTransactionSignature)
    }

    /// Decodes a raw pooled transaction without recovering its sender.
    ///
    /// The entire input must be consumed; trailing bytes are rejected. Implementations can override
    /// this to customize raw decoding independently of sender recovery.
    fn decode_raw_transaction(data: &[u8]) -> Result<Self::Pooled, RawPoolTransactionError> {
        if data.is_empty() {
            return Err(RawPoolTransactionError::EmptyRawTransactionData)
        }

        Self::Pooled::decode_2718_exact(data)
            .map_err(|_| RawPoolTransactionError::FailedToDecodeSignedTransaction)
    }

    /// Tries to convert the `Consensus` type into the `Pooled` type.
    fn try_into_pooled(self) -> Result<Recovered<Self::Pooled>, Self::TryFromConsensusError> {
        self.into_consensus().try_convert()
    }

    /// Clones the consensus transactions and tries to convert the `Consensus` type into the
    /// `Pooled` type.
    fn clone_into_pooled(&self) -> Result<Recovered<Self::Pooled>, Self::TryFromConsensusError> {
        self.clone_into_consensus().try_convert()
    }

    /// Converts pooled network data into consensus data, discarding sidecars.
    fn pooled_into_consensus(tx: Self::Pooled) -> Self::Consensus;

    /// Hash used for peer announcements, requests and pool deduplication.
    fn hash(&self) -> &TxHash;

    /// Transaction identifier exposed to RPC clients.
    fn rpc_hash(&self) -> &TxHash {
        self.hash()
    }

    /// The Sender of the transaction.
    fn sender(&self) -> Address;

    /// Returns frame validation metadata when attached.
    fn frame_validation(&self) -> Option<&Arc<FrameValidation>> {
        None
    }

    /// Attaches frame validation metadata.
    fn set_frame_validation(
        &mut self,
        _metadata: Arc<FrameValidation>,
    ) -> Result<(), &'static str> {
        Err("frame validation metadata is unsupported")
    }

    /// Reference to the Sender of the transaction.
    fn sender_ref(&self) -> &Address;

    /// Returns the cost that this transaction is allowed to consume:
    ///
    /// For EIP-1559 transactions: `max_fee_per_gas * gas_limit + tx_value`.
    /// For legacy transactions: `gas_price * gas_limit + tx_value`.
    /// For EIP-4844 blob transactions: `max_fee_per_gas * gas_limit + tx_value +
    /// max_blob_fee_per_gas * blob_gas_used`.
    /// Frame transactions reserve their total `max_fee` budget, including blob fees.
    fn cost(&self) -> &U256;

    /// Returns the length of the rlp encoded transaction object
    ///
    /// Note: Implementations should cache this value.
    fn encoded_length(&self) -> usize;

    /// Returns the EIP-2718 size to announce to eth/72 peers, or `None` if the pool cannot
    /// serve the transaction in that version. Blob pools can cache this before detaching the
    /// sidecar.
    fn encoded_length_eth72(&self) -> Option<usize> {
        (!self.is_eip4844()).then(|| self.encoded_length())
    }

    /// Returns the transaction as served to eth/72 peers, without its blobs, or `None` if it can't
    /// be served. Must return `Some` whenever [`Self::encoded_length_eth72`] does.
    fn pooled_without_blobs(pooled: Self::Pooled) -> Option<Self::Pooled> {
        (!pooled.is_eip4844()).then_some(pooled)
    }

    /// Returns the shared blob cell availability, if this is a blob transaction.
    ///
    /// For blob transactions, `None` tells the network to assume it can serve full blobs to
    /// eth/66–71 peers and to advertise all cells to eth/72 and newer peers when
    /// [`Self::encoded_length_eth72`] returns `Some`. Pools that store only a subset of a
    /// transaction's cells must return `Some` with the actual availability.
    fn blob_cell_availability(&self) -> Option<&BlobCellAvailability> {
        None
    }

    /// Returns the attached blob sidecar, if any.
    fn blob_sidecar(&self) -> Option<&PooledBlobSidecar> {
        None
    }

    /// Attaches `sidecar` to a blob transaction, for example one fetched as cells.
    ///
    /// Returns `false` if this transaction can't carry a sidecar.
    fn set_blob_sidecar(&mut self, _sidecar: PooledBlobSidecar) -> bool {
        false
    }

    /// Ensures that the transaction's code size does not exceed the provided `max_init_code_size`.
    ///
    /// This is specifically relevant for contract creation transactions ([`TxKind::Create`]),
    /// where the input data contains the initialization code. If the input code size exceeds
    /// the configured limit, an [`InvalidPoolTransactionError::ExceedsMaxInitCodeSize`] error is
    /// returned.
    fn ensure_max_init_code_size(
        &self,
        max_init_code_size: usize,
    ) -> Result<(), InvalidPoolTransactionError> {
        let input_len = self.input().len();
        if self.is_create() && input_len > max_init_code_size {
            Err(InvalidPoolTransactionError::ExceedsMaxInitCodeSize(input_len, max_init_code_size))
        } else {
            Ok(())
        }
    }

    /// Returns whether `replacement` is underpriced relative to this transaction.
    ///
    /// Called on the existing transaction when another transaction would replace it.
    /// By default, delegates to [`PriceBumpConfig::is_replacement_underpriced`].
    /// Implementations may override this to define transaction-specific replacement semantics.
    fn is_replacement_underpriced(
        &self,
        replacement: &Self,
        price_bumps: &PriceBumpConfig,
    ) -> bool {
        if self.frame_transaction().is_some() || replacement.frame_transaction().is_some() {
            return crate::ordering::frame_replacement_underpriced(
                self,
                replacement,
                if self.is_blob_transaction() {
                    price_bumps.replace_blob_tx_price_bump
                } else {
                    price_bumps.default_price_bump
                },
            )
        }
        price_bumps.is_replacement_underpriced(self, replacement)
    }

    /// Whether the transaction's nonce must be below [`u64::MAX`] according to EIP-2681.
    ///
    /// Defaults to `true`. Transactions with alternative nonce semantics can override this
    /// independently of the sender nonce check in [`Self::requires_nonce_check`].
    fn requires_nonce_bound_check(&self) -> bool {
        true
    }

    /// Allows to communicate to the pool that the transaction doesn't require a nonce check.
    fn requires_nonce_check(&self) -> bool {
        true
    }

    /// Returns the memory retained while this transaction waits for validation, including
    /// attached payloads. Implementations whose [`InMemorySize::size`] excludes such payloads
    /// must include them here. Network size estimates may count data that is not present.
    fn admission_size(&self) -> usize {
        self.size()
    }
}

/// Super trait for transactions that can be converted to and from Eth transactions intended for the
/// ethereum style pool.
///
/// This extends the [`PoolTransaction`] trait with additional methods that are specific to the
/// Ethereum pool.
pub trait EthPoolTransaction: PoolTransaction {
    /// Extracts the blob sidecar from the transaction.
    fn take_blob(&mut self) -> EthBlobTransactionSidecar;

    /// A specialization for the EIP-4844 transaction type.
    /// Tries to reattach the blob sidecar to the transaction.
    ///
    /// This returns an option, but callers should ensure that the transaction is an EIP-4844
    /// transaction: [`Typed2718::is_eip4844`].
    fn try_into_pooled_eip4844(
        self,
        sidecar: Arc<BlobTransactionSidecarVariant>,
    ) -> Option<Recovered<Self::Pooled>>;

    /// Tries to reattach a blob sidecar to any transaction type that carries blobs.
    fn try_into_pooled_blob(
        self,
        sidecar: Arc<BlobTransactionSidecarVariant>,
    ) -> Option<Recovered<Self::Pooled>> {
        self.try_into_pooled_eip4844(sidecar)
    }

    /// Tries to convert the `Consensus` type with a blob sidecar into the `Pooled` type.
    ///
    /// Returns `None` if passed transaction is not a blob transaction.
    fn try_from_eip4844(
        tx: Recovered<Self::Consensus>,
        sidecar: BlobTransactionSidecarVariant,
    ) -> Option<Self>;

    /// Tries to convert a consensus transaction with its blob sidecar into the pooled type.
    fn try_from_blob(
        tx: Recovered<Self::Consensus>,
        sidecar: BlobTransactionSidecarVariant,
    ) -> Option<Self> {
        Self::try_from_eip4844(tx, sidecar)
    }

    /// Validates the blob sidecar of the transaction with the given settings.
    fn validate_blob(
        &self,
        blob: &BlobTransactionSidecarVariant,
        settings: &KzgSettings,
    ) -> Result<(), BlobTransactionValidationError>;

    /// Validates EIP-8141 constraints that do not require frame execution.
    fn validate_eip8141_structure(&self) -> Result<(), TxEip8141ValidationError> {
        Ok(())
    }
}

/// The default [`PoolTransaction`] for the [Pool](crate::Pool) for Ethereum.
///
/// This type wraps a consensus transaction with additional cached data that's
/// frequently accessed by the pool for transaction ordering and validation:
///
/// - `cost`: Pre-calculated max cost (gas * price + value + blob costs)
/// - `encoded_length`: Cached RLP encoding length for size limits
/// - `in_memory_size`: Cached transaction size for subpool memory accounting
/// - `blob_sidecar`: Blob data state (None/Missing/Present)
/// - `blob_cell_availability`: Cached blob cell availability for eth/72 announcements
///
/// This avoids recalculating these values repeatedly during pool operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EthPooledTransaction<T = TransactionSigned> {
    /// `EcRecovered` transaction, the consensus format.
    pub transaction: Recovered<T>,

    /// For EIP-1559 transactions: `max_fee_per_gas * gas_limit + tx_value`.
    /// For legacy transactions: `gas_price * gas_limit + tx_value`.
    /// For EIP-4844 blob transactions: `max_fee_per_gas * gas_limit + tx_value +
    /// max_blob_fee_per_gas * blob_gas_used`.
    /// Frame transactions reserve their total `max_fee` budget, including blob fees.
    pub cost: U256,

    /// This is the RLP length of the transaction, computed when the transaction is added to the
    /// pool.
    pub encoded_length: usize,

    /// EIP-2718 size with blobs elided, retained after detaching an EIP-7594 sidecar.
    /// Transactions without a known EIP-7594 sidecar have no cached blobless size.
    pub blobless_encoded_length: Option<NonZeroUsize>,

    /// Cached in-memory size of `transaction`, excluding the blob sidecar.
    ///
    /// Must be updated if `transaction` is modified or replaced.
    pub in_memory_size: usize,

    /// The blob side car for this transaction
    pub blob_sidecar: EthBlobTransactionSidecar,

    /// Cached blob cell availability for this transaction.
    ///
    /// This is shared with the blob sidecar so that availability updates are reflected here.
    pub blob_cell_availability: Option<BlobCellAvailability>,

    /// Optional validation metadata for an EIP-8141 frame transaction.
    pub frame_validation: Option<Arc<FrameValidation>>,
    /// Full typed hash of a frame transaction, including proof bytes but excluding sidecars.
    frame_network_hash: Option<Box<TxHash>>,
}

impl<T: SignedTransaction> EthPooledTransaction<T> {
    /// Create new instance of [Self].
    ///
    /// Caution: In case of blob transactions, this marks the blob sidecar as
    /// [`EthBlobTransactionSidecar::Missing`]
    pub fn new(transaction: Recovered<T>, encoded_length: usize) -> Self {
        let network_hash = transaction.frame_transaction().map(|frame| Box::new(frame.trie_hash()));
        Self::with_network_hash(transaction, encoded_length, network_hash)
    }

    fn with_network_hash(
        transaction: Recovered<T>,
        encoded_length: usize,
        frame_network_hash: Option<Box<TxHash>>,
    ) -> Self {
        let mut blob_cell_availability = None;
        let mut blob_sidecar = EthBlobTransactionSidecar::None;

        let frame_budget = transaction.frame_transaction().map(|frame| frame.fees.max_fee);
        let mut cost = frame_budget.unwrap_or_else(|| {
            transaction
                .max_fee_per_gas_u256()
                .saturating_mul(U256::from(transaction.gas_limit()))
                .saturating_add(transaction.value())
        });

        if let (Some(blob_gas_used), Some(max_fee_per_blob_gas)) =
            (transaction.blob_gas_used(), transaction.max_fee_per_blob_gas_u256()) &&
            transaction.blob_versioned_hashes().is_some_and(|hashes| !hashes.is_empty())
        {
            // Add max blob cost using saturating math to avoid overflow
            if frame_budget.is_none() {
                cost = cost
                    .saturating_add(max_fee_per_blob_gas.saturating_mul(U256::from(blob_gas_used)));
            }

            // because the blob sidecar is not included in this transaction variant, mark it as
            // missing
            blob_sidecar = EthBlobTransactionSidecar::Missing;
            // TODO: Initialize this with the actual mask once sparse sidecars are supported.
            blob_cell_availability = Some(BlobCellAvailability::full());
        }

        let in_memory_size =
            transaction.size() + frame_network_hash.as_deref().map_or(0, std::mem::size_of_val);
        Self {
            transaction,
            cost,
            encoded_length,
            blobless_encoded_length: None,
            in_memory_size,
            blob_sidecar,
            blob_cell_availability,
            frame_validation: None,
            frame_network_hash,
        }
    }

    /// Return the reference to the underlying transaction.
    pub const fn transaction(&self) -> &Recovered<T> {
        &self.transaction
    }

    /// Returns the shared blob cell availability, if this is a blob transaction.
    pub const fn blob_cell_availability(&self) -> Option<&BlobCellAvailability> {
        self.blob_cell_availability.as_ref()
    }

    // Attaches the sidecar of this blob transaction and caches the sizes it implies.
    fn attach_blob_sidecar(&mut self, sidecar: PooledBlobSidecar) {
        match sidecar.sidecar() {
            BlobTransactionSidecarVariant::Eip7594(sidecar) => self.cache_eip7594_lengths(sidecar),
            // Legacy sidecars have no cell proofs, so eth/72 can't carry them.
            BlobTransactionSidecarVariant::Eip4844(sidecar) => {
                let payload_length =
                    self.transaction.encode_2718_len() - 1 + sidecar.rlp_encoded_fields_length();
                self.encoded_length =
                    1 + Header { list: true, payload_length }.length_with_payload();
                self.blobless_encoded_length = None;
            }
        }
        self.blob_cell_availability = Some(sidecar.availability().clone());
        self.blob_sidecar = EthBlobTransactionSidecar::Present(sidecar);
    }

    // Caches the sizes with and without blobs, since eth/72 serves the body without them while
    // eth/68 to eth/71 and pool limits count them.
    fn cache_eip7594_lengths(&mut self, sidecar: &BlobTransactionSidecarEip7594) {
        // The consensus encoding without its type byte is the body of the network encoding.
        let without_blobs = self.transaction.encode_2718_len() - 1 +
            sidecar.encode_7594_len_with(BlobSidecarEncoding::WithoutBlobs);
        let blob = BYTES_PER_BLOB + length_of_length(BYTES_PER_BLOB);
        // An eth/72 body counts the blobs its cells rebuild, a malformed one at least those it has.
        let count = sidecar.blobs.len().max(sidecar.commitments.len());
        let blobs = Header { list: true, payload_length: count * blob };
        let encoded =
            |payload_length| 1 + Header { list: true, payload_length }.length_with_payload();
        self.encoded_length = encoded(without_blobs - 1 + blobs.length_with_payload());
        self.blobless_encoded_length = NonZeroUsize::new(encoded(without_blobs));
    }
}

impl PoolTransaction for EthPooledTransaction {
    type TryFromConsensusError = ValueError<TransactionSigned>;

    type Consensus = TransactionSigned;

    type Pooled = PooledTransactionVariant;

    fn clone_into_consensus(&self) -> Recovered<Self::Consensus> {
        self.transaction().clone()
    }

    fn consensus_ref(&self) -> Recovered<&Self::Consensus> {
        self.transaction.as_recovered_ref()
    }

    fn into_consensus(self) -> Recovered<Self::Consensus> {
        self.transaction
    }

    fn from_pooled(tx: Recovered<Self::Pooled>) -> Self {
        let encoded_length = tx.encode_2718_len();
        let network_hash = tx.frame_transaction().map(|_| Box::new(*tx.tx_hash()));
        let (tx, signer) = tx.into_parts();
        let (tx, sidecar) = split_pooled_transaction(tx);
        let mut pooled = Self::with_network_hash(
            Recovered::new_unchecked(tx, signer),
            encoded_length,
            network_hash,
        );
        if let Some(sidecar) = sidecar {
            let availability =
                if sidecar.as_eip7594().is_some_and(|sidecar| sidecar.blobs.is_empty()) {
                    BlobCellAvailability::new(BlobCellMask::default())
                } else {
                    BlobCellAvailability::full()
                };
            pooled.attach_blob_sidecar(PooledBlobSidecar::new(sidecar, availability));
        }
        pooled
    }

    fn pooled_into_consensus(tx: Self::Pooled) -> Self::Consensus {
        split_pooled_transaction(tx).0
    }

    /// Returns hash of the transaction.
    fn hash(&self) -> &TxHash {
        self.frame_network_hash.as_deref().unwrap_or_else(|| self.transaction.tx_hash())
    }

    fn rpc_hash(&self) -> &TxHash {
        self.transaction.tx_hash()
    }

    /// Returns the Sender of the transaction.
    fn sender(&self) -> Address {
        self.transaction.signer()
    }

    /// Returns a reference to the Sender of the transaction.
    fn sender_ref(&self) -> &Address {
        self.transaction.signer_ref()
    }

    fn frame_validation(&self) -> Option<&Arc<FrameValidation>> {
        self.frame_validation.as_ref()
    }

    fn set_frame_validation(&mut self, metadata: Arc<FrameValidation>) -> Result<(), &'static str> {
        if !self.is_eip8141() {
            return Err("frame validation metadata requires an EIP-8141 transaction");
        }
        if metadata.sender != self.sender() || metadata.sender_nonce != self.nonce() {
            return Err("frame validation metadata sender or nonce mismatch");
        }
        self.cost = metadata.max_cost;
        self.frame_validation = Some(metadata);
        Ok(())
    }

    /// Returns the cost that this transaction is allowed to consume:
    ///
    /// For EIP-1559 transactions: `max_fee_per_gas * gas_limit + tx_value`.
    /// For legacy transactions: `gas_price * gas_limit + tx_value`.
    /// For EIP-4844 blob transactions: `max_fee_per_gas * gas_limit + tx_value +
    /// max_blob_fee_per_gas * blob_gas_used`.
    fn cost(&self) -> &U256 {
        self.frame_validation.as_ref().map_or(&self.cost, |metadata| &metadata.max_cost)
    }

    /// Returns the length of the rlp encoded object
    fn encoded_length(&self) -> usize {
        self.encoded_length
    }

    fn encoded_length_eth72(&self) -> Option<usize> {
        if self.is_blob_transaction() {
            self.blobless_encoded_length
                .filter(|_| {
                    self.blob_cell_availability().is_some_and(|cells| cells.get().bits() != 0)
                })
                .map(NonZeroUsize::get)
        } else {
            Some(self.encoded_length)
        }
    }

    fn pooled_without_blobs(mut pooled: Self::Pooled) -> Option<Self::Pooled> {
        // Legacy sidecars have no cell proofs, so eth/72 can't carry them.
        if pooled.as_eip4844().is_some_and(|tx| !tx.tx().sidecar.is_eip7594()) {
            return None
        }
        pooled.clear_eip7594_blobs();
        Some(pooled)
    }

    fn blob_cell_availability(&self) -> Option<&BlobCellAvailability> {
        Self::blob_cell_availability(self)
    }

    fn blob_sidecar(&self) -> Option<&PooledBlobSidecar> {
        match &self.blob_sidecar {
            EthBlobTransactionSidecar::Present(sidecar) => Some(sidecar),
            _ => None,
        }
    }

    fn set_blob_sidecar(&mut self, sidecar: PooledBlobSidecar) -> bool {
        if !self.is_blob_transaction() || (self.is_eip8141() && !sidecar.sidecar().is_eip7594()) {
            return false
        }
        self.attach_blob_sidecar(sidecar);
        true
    }
}

impl<T: Typed2718> Typed2718 for EthPooledTransaction<T> {
    fn ty(&self) -> u8 {
        self.transaction.ty()
    }
}

impl<T: InMemorySize> InMemorySize for EthPooledTransaction<T> {
    #[inline]
    fn size(&self) -> usize {
        let size = self.in_memory_size +
            self.frame_validation.as_ref().map_or(0, |metadata| {
                // Admission metadata can exceed the wire payload for code/storage-heavy prefixes.
                // Include its allocation in pool pressure accounting without changing encoded
                // length.
                std::mem::size_of::<FrameValidation>() +
                    2 * std::mem::size_of::<usize>() +
                    metadata.dependencies.accounts.capacity() * std::mem::size_of::<Address>() +
                    metadata.dependencies.code.capacity() * std::mem::size_of::<Address>() +
                    metadata.dependencies.storage.capacity() *
                        std::mem::size_of::<(Address, U256)>()
            });

        match &self.blob_sidecar {
            EthBlobTransactionSidecar::Present(sidecar) => size
                .saturating_add(sidecar.sidecar().size())
                .saturating_add(sidecar.cells().map_or(0, |cells| cells.size())),
            _ => size,
        }
    }
}

impl<T: alloy_consensus::Transaction> alloy_consensus::Transaction for EthPooledTransaction<T> {
    fn chain_id(&self) -> Option<alloy_primitives::ChainId> {
        self.transaction.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.transaction.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.transaction.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        self.transaction.gas_price()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.transaction.max_fee_per_gas()
    }

    fn frame_transaction(&self) -> Option<&alloy_consensus::TxEip8141> {
        self.transaction.frame_transaction()
    }

    fn max_fee_per_gas_u256(&self) -> U256 {
        self.transaction.max_fee_per_gas_u256()
    }

    fn max_priority_fee_per_gas_u256(&self) -> Option<U256> {
        self.transaction.max_priority_fee_per_gas_u256()
    }

    fn max_fee_per_blob_gas_u256(&self) -> Option<U256> {
        self.transaction.max_fee_per_blob_gas_u256()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.transaction.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.transaction.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.transaction.priority_fee_or_price()
    }

    fn priority_fee_or_price_u256(&self) -> U256 {
        self.transaction.priority_fee_or_price_u256()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.transaction.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.transaction.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.transaction.kind()
    }

    fn is_create(&self) -> bool {
        self.transaction.is_create()
    }

    fn value(&self) -> U256 {
        self.transaction.value()
    }

    fn input(&self) -> &Bytes {
        self.transaction.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.transaction.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.transaction.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.transaction.authorization_list()
    }
}

impl EthPoolTransaction for EthPooledTransaction {
    fn take_blob(&mut self) -> EthBlobTransactionSidecar {
        if self.blob_versioned_hashes().is_some_and(|hashes| !hashes.is_empty()) {
            std::mem::replace(&mut self.blob_sidecar, EthBlobTransactionSidecar::Missing)
        } else {
            EthBlobTransactionSidecar::None
        }
    }

    fn try_into_pooled_eip4844(
        self,
        sidecar: Arc<BlobTransactionSidecarVariant>,
    ) -> Option<Recovered<Self::Pooled>> {
        let (tx, signer) = self.into_consensus().into_parts();
        let tx = tx.try_into_pooled_eip4844(Arc::unwrap_or_clone(sidecar)).ok()?;
        let tx = PooledTransactionVariant::try_from(tx).ok()?;
        Some(Recovered::new_unchecked(tx, signer))
    }

    fn try_into_pooled_blob(
        self,
        sidecar: Arc<BlobTransactionSidecarVariant>,
    ) -> Option<Recovered<Self::Pooled>> {
        let (tx, signer) = self.into_consensus().into_parts();
        let tx = attach_blob_sidecar(tx, Arc::unwrap_or_clone(sidecar))?;
        Some(Recovered::new_unchecked(tx, signer))
    }

    fn try_from_eip4844(
        tx: Recovered<Self::Consensus>,
        sidecar: BlobTransactionSidecarVariant,
    ) -> Option<Self> {
        let (tx, signer) = tx.into_parts();
        let tx = tx.try_into_pooled_eip4844(sidecar).ok()?;
        let tx = PooledTransactionVariant::try_from(tx).ok()?;
        Some(Self::from_pooled(Recovered::new_unchecked(tx, signer)))
    }

    fn try_from_blob(
        tx: Recovered<Self::Consensus>,
        sidecar: BlobTransactionSidecarVariant,
    ) -> Option<Self> {
        let (tx, signer) = tx.into_parts();
        let tx = attach_blob_sidecar(tx, sidecar)?;
        Some(Self::from_pooled(Recovered::new_unchecked(tx, signer)))
    }

    fn validate_blob(
        &self,
        sidecar: &BlobTransactionSidecarVariant,
        settings: &KzgSettings,
    ) -> Result<(), BlobTransactionValidationError> {
        match self.transaction.inner().as_eip4844() {
            Some(tx) => tx.tx().validate_blob(sidecar, settings),
            None => match self.transaction.inner().as_eip8141() {
                Some(tx) => {
                    let BlobTransactionSidecarVariant::Eip7594(sidecar) = sidecar else {
                        return Err(BlobTransactionValidationError::NotBlobTransaction(self.ty()))
                    };
                    sidecar.validate(&tx.blob_versioned_hashes, settings)
                }
                None => Err(BlobTransactionValidationError::NotBlobTransaction(self.ty())),
            },
        }
    }

    fn validate_eip8141_structure(&self) -> Result<(), TxEip8141ValidationError> {
        match self.transaction.inner().as_eip8141() {
            Some(tx) => tx.validate(),
            None => Ok(()),
        }
    }
}

/// Represents the blob sidecar of the [`EthPooledTransaction`].
///
/// EIP-4844 blob transactions require additional data (blobs, commitments, proofs)
/// for validation that is not included in the consensus format. This enum tracks
/// the sidecar state throughout the transaction's lifecycle in the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EthBlobTransactionSidecar {
    /// This transaction does not have a blob sidecar
    /// (applies to all non-EIP-4844 transaction types)
    None,
    /// This transaction has a blob sidecar (EIP-4844) but it is missing.
    ///
    /// This can happen when:
    /// - The sidecar was extracted after the transaction was added to the pool
    /// - The transaction was re-injected after a reorg without its sidecar
    /// - The transaction was recovered from the consensus format (e.g., from a block)
    Missing,
    /// The EIP-4844 transaction was received from the network with its complete sidecar.
    ///
    /// This sidecar contains:
    /// - The actual blob data (large data per blob)
    /// - KZG commitments for each blob
    /// - KZG proofs for validation
    ///
    /// The sidecar is required for validating the transaction but is not included
    /// in blocks (only the blob hashes are included in the consensus format).
    Present(PooledBlobSidecar),
}

impl EthBlobTransactionSidecar {
    /// Returns the blob sidecar if it is present
    pub const fn maybe_sidecar(&self) -> Option<&BlobTransactionSidecarVariant> {
        match self {
            Self::Present(sidecar) => Some(sidecar.sidecar()),
            _ => None,
        }
    }
}

/// Represents the current status of the pool.
#[derive(Debug, Clone, Copy, Default)]
pub struct PoolSize {
    /// Number of transactions in the _pending_ sub-pool.
    pub pending: usize,
    /// Reported size of transactions in the _pending_ sub-pool.
    pub pending_size: usize,
    /// Number of transactions in the _blob_ pool.
    pub blob: usize,
    /// Reported size of transactions in the _blob_ pool.
    pub blob_size: usize,
    /// Number of transactions in the _basefee_ pool.
    pub basefee: usize,
    /// Reported size of transactions in the _basefee_ sub-pool.
    pub basefee_size: usize,
    /// Number of transactions in the _queued_ sub-pool.
    pub queued: usize,
    /// Reported size of transactions in the _queued_ sub-pool.
    pub queued_size: usize,
    /// Number of all transactions of all sub-pools
    ///
    /// Note: this is the sum of ```pending + basefee + queued + blob```
    pub total: usize,
}

// === impl PoolSize ===

impl PoolSize {
    /// Asserts that the invariants of the pool size are met.
    #[cfg(test)]
    pub(crate) fn assert_invariants(&self) {
        assert_eq!(self.total, self.pending + self.basefee + self.queued + self.blob);
    }
}

/// Represents the current status of the pool.
#[derive(Default, Debug, Clone, Copy, Eq, PartialEq)]
pub struct BlockInfo {
    /// Hash for the currently tracked block.
    pub last_seen_block_hash: B256,
    /// Currently tracked block.
    pub last_seen_block_number: u64,
    /// Current block gas limit for the latest block.
    pub block_gas_limit: u64,
    /// Currently enforced base fee: the threshold for the basefee sub-pool.
    ///
    /// Note: this is the derived base fee of the _next_ block that builds on the block the pool is
    /// currently tracking.
    pub pending_basefee: u64,
    /// Currently enforced blob fee: the threshold for eip-4844 blob transactions.
    ///
    /// Note: this is the derived blob fee of the _next_ block that builds on the block the pool is
    /// currently tracking
    pub pending_blob_fee: Option<u128>,
}

/// The limit to enforce for [`TransactionPool::get_pooled_transaction_elements`].
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum GetPooledTransactionLimit {
    /// No limit, return all transactions.
    None,
    /// Enforce a size limit on the returned transactions, for example 2MB
    ResponseSizeSoftLimit(usize),
}

impl GetPooledTransactionLimit {
    /// Returns true if the given size exceeds the limit.
    #[inline]
    pub const fn exceeds(&self, size: usize) -> bool {
        match self {
            Self::None => false,
            Self::ResponseSizeSoftLimit(limit) => size > *limit,
        }
    }
}

/// A Stream that yields full transactions the subpool
#[must_use = "streams do nothing unless polled"]
#[derive(Debug)]
pub struct NewSubpoolTransactionStream<Tx: PoolTransaction> {
    st: Receiver<NewTransactionEvent<Tx>>,
    subpool: SubPool,
}

// === impl NewSubpoolTransactionStream ===

impl<Tx: PoolTransaction> NewSubpoolTransactionStream<Tx> {
    /// Create a new stream that yields full transactions from the subpool
    pub const fn new(st: Receiver<NewTransactionEvent<Tx>>, subpool: SubPool) -> Self {
        Self { st, subpool }
    }

    /// Tries to receive the next value for this stream.
    pub fn try_recv(
        &mut self,
    ) -> Result<NewTransactionEvent<Tx>, tokio::sync::mpsc::error::TryRecvError> {
        loop {
            let event = self.st.try_recv()?;
            if event.subpool == self.subpool {
                return Ok(event)
            }
        }
    }

    /// Returns the capacity of the channel behind this stream.
    pub fn max_capacity(&self) -> usize {
        self.st.max_capacity()
    }
}

impl<Tx: PoolTransaction> Stream for NewSubpoolTransactionStream<Tx> {
    type Item = NewTransactionEvent<Tx>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match ready!(self.st.poll_recv(cx)) {
                Some(event) => {
                    if event.subpool == self.subpool {
                        return Poll::Ready(Some(event))
                    }
                }
                None => return Poll::Ready(None),
            }
        }
    }
}

/// Attaches a supported sidecar, returning `None` when its format cannot pool the transaction.
fn attach_blob_sidecar(
    tx: TransactionSigned,
    sidecar: BlobTransactionSidecarVariant,
) -> Option<PooledTransactionVariant> {
    match tx {
        TransactionSigned::Eip8141(tx) => {
            let BlobTransactionSidecarVariant::Eip7594(sidecar) = sidecar else { return None };
            Some(TxEip8141WithSidecar::new(tx.into_inner(), sidecar).into())
        }
        tx => {
            let tx = tx.try_into_pooled_eip4844(sidecar).ok()?;
            PooledTransactionVariant::try_from(tx).ok()
        }
    }
}

/// Separates the sidecar and restores the user-facing hash for frame transactions.
fn split_pooled_transaction(
    tx: PooledTransactionVariant,
) -> (TransactionSigned, Option<BlobTransactionSidecarVariant>) {
    match tx {
        PooledTransactionVariant::Legacy(tx) => (tx.into(), None),
        PooledTransactionVariant::Eip2930(tx) => (tx.into(), None),
        PooledTransactionVariant::Eip1559(tx) => (tx.into(), None),
        PooledTransactionVariant::Eip7702(tx) => (tx.into(), None),
        PooledTransactionVariant::Eip4844(tx) => {
            let (tx, signature, hash) = tx.into_parts();
            let (tx, sidecar) = tx.into_parts();
            (Signed::new_unchecked(tx, signature, hash).into(), Some(sidecar))
        }
        PooledTransactionVariant::Eip8141(tx) => {
            let (tx, sidecar) = match tx.into_inner().into_inner() {
                TxEip8141Variant::TxEip8141(tx) => (tx, None),
                TxEip8141Variant::TxEip8141WithSidecar(tx) => {
                    let (tx, sidecar) = tx.into_parts();
                    (tx, Some(sidecar.into()))
                }
            };
            (TransactionSigned::Eip8141(tx.seal_slow()), sidecar)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blobstore::{BlobCellAvailability, BlobTransactionCellSidecar};
    use alloy_consensus::{
        EthereumTxEnvelope, SignableTransaction, TxEip1559, TxEip2930, TxEip4844,
        TxEip4844WithSidecar, TxEip7702, TxEip8141, TxEnvelope, TxLegacy,
    };
    use alloy_eips::{
        eip4844::{
            env_settings::EnvKzgSettings, Blob, BlobTransactionSidecar, Bytes48, DATA_GAS_PER_BLOB,
        },
        eip7594::{BlobTransactionSidecarEip7594, CELLS_PER_EXT_BLOB},
        eip8141::{Frame, FrameLimits, FrameMode},
    };
    use alloy_primitives::{Sealable, Signature};

    #[test]
    fn test_pool_size_invariants() {
        let pool_size = PoolSize {
            pending: 10,
            pending_size: 1000,
            blob: 5,
            blob_size: 500,
            basefee: 8,
            basefee_size: 800,
            queued: 7,
            queued_size: 700,
            total: 10 + 5 + 8 + 7, // Correct total
        };

        // Call the assert_invariants method to check if the invariants are correct
        pool_size.assert_invariants();
    }

    #[test]
    #[should_panic]
    fn test_pool_size_invariants_fail() {
        let pool_size = PoolSize {
            pending: 10,
            pending_size: 1000,
            blob: 5,
            blob_size: 500,
            basefee: 8,
            basefee_size: 800,
            queued: 7,
            queued_size: 700,
            total: 10 + 5 + 8, // Incorrect total
        };

        // Call the assert_invariants method, which should panic
        pool_size.assert_invariants();
    }

    #[test]
    fn test_eth_pooled_transaction_new_legacy() {
        // Create a legacy transaction with specific parameters
        let tx = EthereumTxEnvelope::<TxEip4844>::Legacy(
            TxLegacy {
                gas_price: 10,
                gas_limit: 1000,
                value: U256::from(100),
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let transaction = Recovered::new_unchecked(tx, Default::default());
        let pooled_tx = EthPooledTransaction::new(transaction.clone(), 200);

        // Check that the pooled transaction is created correctly
        assert_eq!(pooled_tx.transaction, transaction);
        assert_eq!(pooled_tx.encoded_length, 200);
        assert_eq!(pooled_tx.blob_sidecar, EthBlobTransactionSidecar::None);
        assert!(pooled_tx.blob_cell_availability.is_none());
        assert_eq!(pooled_tx.blob_cell_availability().map(BlobCellAvailability::get), None);
        assert_eq!(pooled_tx.cost, U256::from(100) + U256::from(10 * 1000));
        assert_eq!(pooled_tx.encoded_2718_consensus(), transaction.encoded_2718());
    }

    #[test]
    fn test_eth_pooled_transaction_new_eip2930() {
        // Create an EIP-2930 transaction with specific parameters
        let tx = TxEnvelope::Eip2930(
            TxEip2930 {
                gas_price: 10,
                gas_limit: 1000,
                value: U256::from(100),
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let transaction = Recovered::new_unchecked(tx, Default::default());
        let pooled_tx = EthPooledTransaction::new(transaction.clone(), 200);
        let expected_cost = U256::from(100) + (U256::from(10 * 1000));

        assert_eq!(pooled_tx.transaction, transaction);
        assert_eq!(pooled_tx.encoded_length, 200);
        assert_eq!(pooled_tx.blob_sidecar, EthBlobTransactionSidecar::None);
        assert!(pooled_tx.blob_cell_availability.is_none());
        assert_eq!(pooled_tx.blob_cell_availability().map(BlobCellAvailability::get), None);
        assert_eq!(pooled_tx.cost, expected_cost);
    }

    #[test]
    fn test_eth_pooled_transaction_new_eip1559() {
        // Create an EIP-1559 transaction with specific parameters
        let tx = TxEnvelope::Eip1559(
            TxEip1559 {
                max_fee_per_gas: 10,
                gas_limit: 1000,
                value: U256::from(100),
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let transaction = Recovered::new_unchecked(tx, Default::default());
        let pooled_tx = EthPooledTransaction::new(transaction.clone(), 200);

        // Check that the pooled transaction is created correctly
        assert_eq!(pooled_tx.transaction, transaction);
        assert_eq!(pooled_tx.encoded_length, 200);
        assert_eq!(pooled_tx.blob_sidecar, EthBlobTransactionSidecar::None);
        assert!(pooled_tx.blob_cell_availability.is_none());
        assert_eq!(pooled_tx.blob_cell_availability().map(BlobCellAvailability::get), None);
        assert_eq!(pooled_tx.cost, U256::from(100) + U256::from(10 * 1000));
    }

    #[reth_concurrency::test]
    fn test_eth_pooled_transaction_new_eip4844() {
        // Create an EIP-4844 transaction with specific parameters
        let tx = EthereumTxEnvelope::Eip4844(
            TxEip4844 {
                max_fee_per_gas: 10,
                gas_limit: 1000,
                value: U256::from(100),
                max_fee_per_blob_gas: 5,
                blob_versioned_hashes: vec![B256::default()],
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let transaction = Recovered::new_unchecked(tx, Default::default());
        let pooled_tx = EthPooledTransaction::new(transaction.clone(), 300);

        // Check that the pooled transaction is created correctly
        assert_eq!(pooled_tx.transaction, transaction);
        assert_eq!(pooled_tx.encoded_length, 300);
        assert_eq!(pooled_tx.blob_sidecar, EthBlobTransactionSidecar::Missing);
        assert!(pooled_tx.blob_cell_availability.is_some());
        assert_eq!(
            pooled_tx.blob_cell_availability().map(BlobCellAvailability::get),
            Some(BlobCellMask::ALL)
        );
        let expected_cost =
            U256::from(100) + U256::from(10 * 1000) + U256::from(5 * DATA_GAS_PER_BLOB);
        assert_eq!(pooled_tx.cost, expected_cost);

        for sidecar in [
            BlobTransactionSidecarVariant::Eip4844(Default::default()),
            BlobTransactionSidecarVariant::Eip7594(Default::default()),
        ] {
            let pooled =
                pooled_tx.clone().try_into_pooled_eip4844(Arc::new(sidecar.clone())).unwrap();
            let (envelope, signer) = pooled.into_parts();
            assert_eq!(signer, transaction.signer());
            assert_eq!(envelope.tx_hash(), transaction.tx_hash());
            assert_eq!(envelope.as_eip4844().unwrap().tx().sidecar(), &sidecar);
            let pooled = EthPooledTransaction::from_pooled(Recovered::new_unchecked(
                envelope.clone(),
                signer,
            ));
            assert_eq!(pooled.blob_sidecar.maybe_sidecar(), Some(&sidecar));
            assert_eq!(pooled.into_consensus(), transaction);
            let generic =
                pooled_tx.clone().try_into_pooled_blob(Arc::new(sidecar.clone())).unwrap();
            assert_eq!(generic.inner(), &envelope);
            let attached =
                EthPooledTransaction::try_from_blob(transaction.clone(), sidecar).unwrap();
            assert_eq!(attached.into_consensus(), transaction);
            assert_eq!(EthPooledTransaction::pooled_into_consensus(envelope), *transaction.inner());
        }
    }

    #[test]
    fn test_eth_pooled_transaction_new_eip7702() {
        // Init an EIP-7702 transaction with specific parameters
        let tx = EthereumTxEnvelope::<TxEip4844>::Eip7702(
            TxEip7702 {
                max_fee_per_gas: 10,
                gas_limit: 1000,
                value: U256::from(100),
                ..Default::default()
            }
            .into_signed(Signature::test_signature()),
        );
        let transaction = Recovered::new_unchecked(tx, Default::default());
        let pooled_tx = EthPooledTransaction::new(transaction.clone(), 200);

        // Check that the pooled transaction is created correctly
        assert_eq!(pooled_tx.transaction, transaction);
        assert_eq!(pooled_tx.encoded_length, 200);
        assert_eq!(pooled_tx.blob_sidecar, EthBlobTransactionSidecar::None);
        assert!(pooled_tx.blob_cell_availability.is_none());
        assert_eq!(pooled_tx.blob_cell_availability().map(BlobCellAvailability::get), None);
        assert_eq!(pooled_tx.cost, U256::from(100) + U256::from(10 * 1000));
    }

    #[test]
    fn test_pooled_transaction_limit() {
        // No limit should never exceed
        let limit_none = GetPooledTransactionLimit::None;
        // Any size should return false
        assert!(!limit_none.exceeds(1000));

        // Size limit of 2MB (2 * 1024 * 1024 bytes)
        let size_limit_2mb = GetPooledTransactionLimit::ResponseSizeSoftLimit(2 * 1024 * 1024);

        // Test with size below the limit
        // 1MB is below 2MB, should return false
        assert!(!size_limit_2mb.exceeds(1024 * 1024));

        // Test with size exactly at the limit
        // 2MB equals the limit, should return false
        assert!(!size_limit_2mb.exceeds(2 * 1024 * 1024));

        // Test with size exceeding the limit
        // 3MB is above the 2MB limit, should return true
        assert!(size_limit_2mb.exceeds(3 * 1024 * 1024));
    }

    #[reth_concurrency::test]
    fn pooled_consensus_conversion_preserves_transactions_and_sidecars() {
        let sender = Address::repeat_byte(0x41);
        let frame = TxEip8141 {
            sender,
            nonce: 7,
            nonce_keys: None,
            frames: vec![Frame {
                mode: FrameMode::Verify,
                flags: 3,
                limits: FrameLimits { execution: 20_000, state: 0 },
                ..Default::default()
            }],
            ..Default::default()
        };
        for tx in [
            TransactionSigned::Legacy(TxLegacy::default().into_signed(Signature::test_signature())),
            TransactionSigned::Eip2930(
                TxEip2930::default().into_signed(Signature::test_signature()),
            ),
            TransactionSigned::Eip1559(
                TxEip1559::default().into_signed(Signature::test_signature()),
            ),
            TransactionSigned::Eip7702(
                TxEip7702::default().into_signed(Signature::test_signature()),
            ),
            TransactionSigned::Eip8141(frame.clone().seal_slow()),
        ] {
            let pooled = PooledTransactionVariant::try_from(tx.clone()).unwrap();
            assert_eq!(EthPooledTransaction::pooled_into_consensus(pooled.clone()), tx);
            let pooled =
                EthPooledTransaction::from_pooled(Recovered::new_unchecked(pooled, sender));
            assert_eq!(pooled.into_consensus(), Recovered::new_unchecked(tx, sender));
        }

        let sidecar = BlobTransactionSidecarEip7594::new(
            vec![Blob::default()],
            vec![Bytes48::default()],
            vec![Bytes48::default(); CELLS_PER_EXT_BLOB],
        );
        let tx = TxEip8141 { blob_versioned_hashes: sidecar.versioned_hashes().collect(), ..frame };
        let consensus = TransactionSigned::Eip8141(tx.clone().seal_slow());
        let pooled = PooledTransactionVariant::from(TxEip8141WithSidecar::new(tx, sidecar.clone()));
        assert_eq!(EthPooledTransaction::pooled_into_consensus(pooled.clone()), consensus);
        let pooled = EthPooledTransaction::from_pooled(Recovered::new_unchecked(pooled, sender));
        assert_eq!(pooled.rpc_hash(), consensus.tx_hash());
        assert_eq!(*pooled.hash(), consensus.trie_hash());
        assert_eq!(
            pooled.blob_sidecar.maybe_sidecar(),
            Some(&BlobTransactionSidecarVariant::Eip7594(sidecar)),
        );
        assert_eq!(
            pooled.clone().into_consensus(),
            Recovered::new_unchecked(consensus.clone(), sender)
        );
        let sidecar = pooled.blob_sidecar.maybe_sidecar().unwrap().clone();
        let envelope = pooled.clone().try_into_pooled_blob(Arc::new(sidecar.clone())).unwrap();
        assert_eq!(envelope.signer(), sender);
        assert_eq!(EthPooledTransaction::pooled_into_consensus(envelope.into_inner()), consensus);
        let attached = EthPooledTransaction::try_from_blob(
            Recovered::new_unchecked(consensus.clone(), sender),
            sidecar,
        )
        .unwrap();
        assert_eq!(attached.into_consensus(), Recovered::new_unchecked(consensus, sender));
        let wrong = BlobTransactionSidecarVariant::Eip4844(Default::default());
        assert!(pooled.clone().try_into_pooled_blob(Arc::new(wrong.clone())).is_none());
        assert!(EthPooledTransaction::try_from_blob(pooled.into_consensus(), wrong).is_none());
    }

    #[reth_concurrency::test]
    fn eth72_announced_transactions_are_served() {
        let blob_tx = |sidecar: BlobTransactionSidecarVariant| {
            PooledTransactionVariant::Eip4844(
                TxEip4844WithSidecar {
                    tx: TxEip4844 { blob_versioned_hashes: vec![B256::ZERO], ..Default::default() },
                    sidecar,
                }
                .into_signed(Signature::test_signature()),
            )
        };
        let eip7594 = blob_tx(
            BlobTransactionSidecarEip7594::new(
                vec![Blob::repeat_byte(1)],
                vec![Bytes48::repeat_byte(2)],
                vec![Bytes48::repeat_byte(3); CELLS_PER_EXT_BLOB],
            )
            .into(),
        );
        let eip4844 = blob_tx(
            BlobTransactionSidecar::new(
                vec![Blob::repeat_byte(1)],
                vec![Bytes48::repeat_byte(2)],
                vec![Bytes48::repeat_byte(3)],
            )
            .into(),
        );
        let eip1559 = PooledTransactionVariant::Eip1559(
            TxEip1559::default().into_signed(Signature::test_signature()),
        );
        let sidecar = eip7594.as_eip4844().unwrap().tx().sidecar.as_eip7594().unwrap().clone();
        let frame = PooledTransactionVariant::from(TxEip8141WithSidecar::new(
            TxEip8141 {
                blob_versioned_hashes: sidecar.versioned_hashes().collect(),
                ..Default::default()
            },
            sidecar,
        ));
        let mut frame_without_blobs = frame.clone();
        frame_without_blobs.clear_eip7594_blobs();
        let mut without_blobs = eip7594.clone();
        without_blobs.clear_eip7594_blobs();

        for (tx, served) in [
            (eip1559.clone(), Some(eip1559)),
            (eip7594, Some(without_blobs)),
            (eip4844, None),
            (frame, Some(frame_without_blobs)),
        ] {
            let pooled = EthPooledTransaction::from_pooled(Recovered::new_unchecked(
                tx.clone(),
                Default::default(),
            ));
            // The default eth/72 response uses this, so it serves what the pool announces.
            assert_eq!(EthPooledTransaction::pooled_without_blobs(tx), served);
            assert_eq!(
                pooled.encoded_length_eth72(),
                served.as_ref().map(Encodable2718::encode_2718_len)
            );
        }
    }

    #[reth_concurrency::test]
    fn blob_transaction_fetched_as_cells_keeps_the_size_with_blobs() {
        let full = BlobTransactionSidecarEip7594::try_from_blobs(vec![Blob::default(); 2]).unwrap();
        let cells =
            BlobTransactionCellSidecar::try_from_sidecar(&full, EnvKzgSettings::Default.get())
                .unwrap();
        let blob_tx = |sidecar: BlobTransactionSidecarVariant| {
            PooledTransactionVariant::Eip4844(
                TxEip4844WithSidecar {
                    tx: TxEip4844 {
                        blob_versioned_hashes: cells.versioned_hashes().collect(),
                        ..Default::default()
                    },
                    sidecar,
                }
                .into_signed(Signature::test_signature()),
            )
        };
        let with_blobs = blob_tx(full.clone().into());
        let without_blobs = blob_tx(cells.without_blobs().into());

        // An eth/72 body has no blobs, so none of its cells are available yet.
        let mut pooled = EthPooledTransaction::from_pooled(Recovered::new_unchecked(
            without_blobs.clone(),
            Default::default(),
        ));
        assert_eq!(pooled.blob_cell_availability().unwrap().get(), BlobCellMask::from_bits(0));
        assert_eq!(pooled.encoded_length(), with_blobs.encode_2718_len());
        assert_eq!(pooled.size(), pooled.in_memory_size + cells.without_blobs().size());

        assert!(pooled.set_blob_sidecar(PooledBlobSidecar::from_cells(cells.clone())));
        assert_eq!(pooled.blob_cell_availability().unwrap().get(), cells.mask());
        assert_eq!(pooled.blob_sidecar().and_then(PooledBlobSidecar::cells), Some(&cells));
        assert_eq!(
            pooled.size(),
            pooled.in_memory_size + cells.without_blobs().size() + cells.size()
        );

        // Both sizes follow the attached sidecar, however the transaction was built.
        let full = BlobTransactionSidecarVariant::Eip7594(full);
        for (sidecar, retained) in [
            (
                PooledBlobSidecar::from_cells(cells.clone()),
                cells.without_blobs().size() + cells.size(),
            ),
            (full.clone().into(), full.size()),
        ] {
            let built = EthPooledTransaction::new(
                Recovered::new_unchecked(
                    EthPooledTransaction::pooled_into_consensus(with_blobs.clone()),
                    Default::default(),
                ),
                0,
            );
            for mut pooled in [pooled.clone(), built] {
                assert!(pooled.set_blob_sidecar(sidecar.clone()));
                assert_eq!(pooled.encoded_length(), with_blobs.encode_2718_len());
                assert_eq!(pooled.encoded_length_eth72(), Some(without_blobs.encode_2718_len()));
                assert_eq!(pooled.size(), pooled.in_memory_size + retained);
            }
        }

        // A legacy sidecar replacing it can't be served to eth/72 peers.
        let legacy = BlobTransactionSidecarVariant::Eip4844(BlobTransactionSidecar::new(
            vec![Blob::default(); 2],
            vec![Bytes48::default(); 2],
            vec![Bytes48::default(); 2],
        ));
        assert!(pooled.set_blob_sidecar(legacy.clone().into()));
        assert_eq!(pooled.size(), pooled.in_memory_size + legacy.size());
        assert_eq!(pooled.encoded_length(), blob_tx(legacy).encode_2718_len());
        assert_eq!(pooled.encoded_length_eth72(), None);
        drop(pooled.take_blob());
        assert_eq!(pooled.size(), pooled.in_memory_size);

        // Blobs without commitments still count, so pending imports are charged for them.
        let malformed = blob_tx(
            BlobTransactionSidecarEip7594::new(vec![Blob::default(); 2], vec![], vec![]).into(),
        );
        let pooled = EthPooledTransaction::from_pooled(Recovered::new_unchecked(
            malformed.clone(),
            Default::default(),
        ));
        assert_eq!(pooled.encoded_length(), malformed.encode_2718_len());

        // Other transactions can't carry a sidecar.
        let mut plain = EthPooledTransaction::new(
            Recovered::new_unchecked(
                TransactionSigned::from(
                    TxEip1559::default().into_signed(Signature::test_signature()),
                ),
                Default::default(),
            ),
            0,
        );
        assert!(!plain.set_blob_sidecar(PooledBlobSidecar::from_cells(cells)));
        assert_eq!(plain.blob_sidecar(), None);
    }
}
