//! Transactions management for the p2p network.

use alloy_consensus::{
    constants::{EIP4844_TX_TYPE_ID, EIP8141_TX_TYPE_ID},
    transaction::TxHashRef,
    Transaction as _,
};
use reth_concurrency::sync::rayon::iter::{IntoParallelIterator, ParallelIterator};
use smallvec::SmallVec;

/// Normalized transaction announcements.
pub mod announcement;
mod blob;

/// Aggregation on configurable parameters for [`TransactionsManager`].
pub mod config;
/// Default and spec'd bounds.
pub mod constants;
/// Component responsible for fetching transactions from [`NewPooledTransactionHashes`].
pub mod fetcher;
/// Defines the traits for transaction-related policies.
pub mod policy;
#[cfg(test)]
mod test_harness;

pub use self::constants::{
    tx_fetcher::DEFAULT_SOFT_LIMIT_BYTE_SIZE_POOLED_TRANSACTIONS_RESP_ON_PACK_GET_POOLED_TRANSACTIONS_REQ,
    SOFT_LIMIT_BYTE_SIZE_POOLED_TRANSACTIONS_RESPONSE,
};
use announcement::TransactionAnnouncement;
use blob::{fetch_missing_columns, BlobFetcher, MAX_CUSTODY_PROVIDERS};
use config::AnnouncementAcceptance;
pub use config::{
    AnnouncementFilteringPolicy, TransactionFetcherConfig, TransactionIngressPolicy,
    TransactionPropagationMode, TransactionPropagationPolicy, TransactionsManagerConfig,
};
use policy::NetworkPolicies;

pub(crate) use fetcher::{FetchEvent, TransactionFetcher};

use self::constants::{
    tx_manager::*, DEFAULT_SOFT_LIMIT_BYTE_SIZE_TRANSACTIONS_BROADCAST_MESSAGE,
    SOFT_LIMIT_COUNT_HASHES_IN_GET_POOLED_TRANSACTIONS_REQUEST,
};
use crate::{
    budget::{
        DEFAULT_BUDGET_TRY_DRAIN_NETWORK_TRANSACTION_EVENTS,
        DEFAULT_BUDGET_TRY_DRAIN_PENDING_POOL_IMPORTS, DEFAULT_BUDGET_TRY_DRAIN_STREAM,
    },
    cache::{LruCache, LruMap},
    duration_metered_exec, metered_poll_nested_stream_with_budget,
    metrics::{AnnouncedTxTypesMetrics, TransactionsManagerMetrics},
    network::NetworkHandleMessage,
    transactions::config::{StrictEthAnnouncementFilter, TransactionPropagationKind},
    NetworkHandle, TxTypesCounter,
};
use alloy_eips::{eip2718::Typed2718, eip7594::BlobCellMask};
use alloy_primitives::{
    bytes::BufMut,
    map::{hash_map::Entry, B256Map, B256Set, FbBuildHasher, HashMap, HashSet},
    Address, TxHash, B128, B256,
};
use alloy_rlp::Encodable;
use constants::SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE;
use futures::{stream::FuturesUnordered, Future, StreamExt};
use parking_lot::RwLock;
use reth_concurrency::_async::time;
use reth_eth_wire::{
    BroadcastPoolTransactions, Cells, DisconnectReason, EthNetworkPrimitives, EthVersion, GetCells,
    GetPooledTransactions, LazyEncoded, LazyEncodedTransaction, NetworkPrimitives,
    NewPooledTransactionHashes, NewPooledTransactionHashes66, NewPooledTransactionHashes68,
    NewPooledTransactionHashes72, PooledTransactions, Transactions,
};
use reth_ethereum_primitives::TxType;
use reth_evm::SenderRecoveryCache;
use reth_metrics::common::mpsc::MemoryBoundedReceiver;
use reth_network_api::{
    events::{PeerEvent, SessionInfo},
    NetworkEvent, NetworkEventListenerProvider, PeerKind, PeerRequest, PeerRequestSender, Peers,
};
use reth_network_p2p::{
    error::{RequestError, RequestResult},
    sync::SyncStateProvider,
};
use reth_network_peers::PeerId;
use reth_network_types::ReputationChangeKind;
use reth_primitives_traits::{InMemorySize, SignedTransaction};
use reth_tokio_util::EventStream;
use reth_transaction_pool::{
    blobstore::BlobCellAvailability,
    error::{
        Eip4844PoolTransactionError, Eip8141PoolTransactionError, InvalidPoolTransactionError,
        PoolError, PoolErrorKind, PoolResult,
    },
    AddedTransactionOutcome, GetPooledTransactionLimit, PoolTransaction, PropagateKind,
    PropagatedTransactions, TransactionPool, ValidPoolTransaction,
};
use std::{
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, oneshot::error::RecvError};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{debug, trace};

/// Peers the propagation policy allows, shared with the eth request handler to serve cells.
pub(crate) type PropagatingPeers = Arc<RwLock<HashSet<PeerId>>>;

/// Delay added for a frame rejected after public validation.
const FRAME_VALIDATION_BACKOFF: Duration = Duration::from_millis(40);
/// Maximum delay accumulated by failures already being validated.
const MAX_FRAME_VALIDATION_BACKOFF: Duration = Duration::from_secs(2);

/// The future for importing transactions into the pool.
///
/// Resolves with the result of each transaction import.
pub type PoolImportFuture =
    Pin<Box<dyn Future<Output = Vec<PoolResult<AddedTransactionOutcome>>> + Send + 'static>>;

/// Api to interact with [`TransactionsManager`] task.
///
/// This can be obtained via [`TransactionsManager::handle`] and can be used to manually interact
/// with the [`TransactionsManager`] task once it is spawned.
///
/// For example [`TransactionsHandle::get_peer_transaction_hashes`] returns the transaction hashes
/// known by a specific peer.
#[derive(Debug, Clone)]
pub struct TransactionsHandle<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Command channel to the [`TransactionsManager`]
    manager_tx: mpsc::UnboundedSender<TransactionsCommand<N>>,
}

impl<N: NetworkPrimitives> TransactionsHandle<N> {
    fn send(&self, cmd: TransactionsCommand<N>) {
        let _ = self.manager_tx.send(cmd);
    }

    /// Fetch the [`PeerRequestSender`] for the given peer.
    async fn peer_handle(
        &self,
        peer_id: PeerId,
    ) -> Result<Option<PeerRequestSender<PeerRequest<N>>>, RecvError> {
        let (tx, rx) = oneshot::channel();
        self.send(TransactionsCommand::GetPeerSender { peer_id, peer_request_sender: tx });
        rx.await
    }

    /// Manually propagate the transaction that belongs to the hash.
    pub fn propagate(&self, hash: TxHash) {
        self.send(TransactionsCommand::PropagateHash(hash))
    }

    /// Manually propagate the transaction hash to a specific peer.
    ///
    /// Note: this only propagates if the pool contains the transaction.
    pub fn propagate_hash_to(&self, hash: TxHash, peer: PeerId) {
        self.propagate_hashes_to(Some(hash), peer)
    }

    /// Manually propagate the transaction hashes to a specific peer.
    ///
    /// Note: this only propagates the transactions that are known to the pool.
    pub fn propagate_hashes_to(&self, hash: impl IntoIterator<Item = TxHash>, peer: PeerId) {
        let hashes = hash.into_iter().collect::<Vec<_>>();
        if hashes.is_empty() {
            return
        }
        self.send(TransactionsCommand::PropagateHashesTo(hashes, peer))
    }

    /// Request the active peer IDs from the [`TransactionsManager`].
    pub async fn get_active_peers(&self) -> Result<HashSet<PeerId>, RecvError> {
        let (tx, rx) = oneshot::channel();
        self.send(TransactionsCommand::GetActivePeers(tx));
        rx.await
    }

    /// Manually propagate full transaction hashes to a specific peer.
    ///
    /// Do nothing if transactions are empty.
    pub fn propagate_transactions_to(&self, transactions: Vec<TxHash>, peer: PeerId) {
        if transactions.is_empty() {
            return
        }
        self.send(TransactionsCommand::PropagateTransactionsTo(transactions, peer))
    }

    /// Manually propagate the given transaction hashes to all peers.
    ///
    /// It's up to the [`TransactionsManager`] whether the transactions are sent as hashes or in
    /// full.
    pub fn propagate_transactions(&self, transactions: Vec<TxHash>) {
        if transactions.is_empty() {
            return
        }
        self.send(TransactionsCommand::PropagateTransactions(transactions))
    }

    /// Manually propagate the given transactions to all peers.
    ///
    /// It's up to the [`TransactionsManager`] whether the transactions are sent as hashes or in
    /// full. Blob announcements require a propagatable pool entry.
    pub fn broadcast_transactions(
        &self,
        transactions: impl IntoIterator<Item = N::BroadcastedTransaction>,
    ) {
        let transactions =
            transactions.into_iter().map(PropagateTransaction::new).collect::<Vec<_>>();
        if transactions.is_empty() {
            return
        }
        self.send(TransactionsCommand::BroadcastTransactions(transactions))
    }

    /// Request the transaction hashes known by specific peers.
    pub async fn get_transaction_hashes(
        &self,
        peers: Vec<PeerId>,
    ) -> Result<HashMap<PeerId, B256Set>, RecvError> {
        if peers.is_empty() {
            return Ok(Default::default())
        }
        let (tx, rx) = oneshot::channel();
        self.send(TransactionsCommand::GetTransactionHashes { peers, tx });
        rx.await
    }

    /// Request the transaction hashes known by a specific peer.
    pub async fn get_peer_transaction_hashes(&self, peer: PeerId) -> Result<B256Set, RecvError> {
        let res = self.get_transaction_hashes(vec![peer]).await?;
        Ok(res.into_values().next().unwrap_or_default())
    }

    /// Requests the transactions directly from the given peer.
    ///
    /// Returns `None` if the peer is not connected.
    ///
    /// **Note**: this returns the response from the peer as received.
    pub async fn get_pooled_transactions_from(
        &self,
        peer_id: PeerId,
        hashes: Vec<B256>,
    ) -> Result<Option<Vec<N::PooledTransaction>>, RequestError> {
        let Some(peer) = self.peer_handle(peer_id).await? else { return Ok(None) };

        let (tx, rx) = oneshot::channel();
        let request = PeerRequest::GetPooledTransactions { request: hashes.into(), response: tx };
        peer.try_send(request).ok();

        rx.await?.map(|res| Some(res.0))
    }

    /// Requests cells from a specific eth/72 peer.
    ///
    /// This is the transport-level client primitive for EIP-8070. The caller supplies the
    /// transaction hashes and the common cell mask for the request. Announcement-driven batching,
    /// retries, cell verification, and blob reconstruction are layered above this method.
    ///
    /// Returns `None` if the peer is no longer connected.
    pub async fn get_cells_from(
        &self,
        peer_id: PeerId,
        hashes: Vec<B256>,
        cell_mask: B128,
    ) -> Result<Option<Cells>, RequestError> {
        if hashes.is_empty() {
            return Ok(Some(Cells { cell_mask: cell_mask.into(), ..Default::default() }))
        }

        self.request_cells_from(peer_id, GetCells { hashes, cell_mask: cell_mask.into() }).await
    }

    /// Requests cells with one little-endian mask per transaction hash.
    /// Uniform batches use shared encoding; heterogeneous batches require an eth/73 peer and
    /// contain at most 64 unique hashes. Invalid batches return `InvalidRequest` without sending.
    /// Returns `None` if the peer disconnected. Callers must verify returned cells against the
    /// transaction commitments and proofs before using them, as with `get_cells_from`.
    pub async fn get_cells_with_masks_from(
        &self,
        peer_id: PeerId,
        hashes: Vec<B256>,
        masks: Vec<B128>,
    ) -> Result<Option<Cells>, RequestError> {
        let request =
            GetCells::from_masks(hashes, masks).map_err(|_| RequestError::InvalidRequest)?;
        self.request_cells_from(peer_id, request).await
    }

    async fn request_cells_from(
        &self,
        peer_id: PeerId,
        request: GetCells,
    ) -> Result<Option<Cells>, RequestError> {
        let Some(peer) = self.peer_handle(peer_id).await? else { return Ok(None) };
        let (tx, rx) = oneshot::channel();
        peer.try_send(PeerRequest::GetCells { request, response: tx })
            .map_err(|_| RequestError::ChannelClosed)?;
        rx.await?.map(Some)
    }
}

/// Manages transactions on top of the p2p network.
///
/// This can be spawned to another task and is supposed to be run as background service.
/// [`TransactionsHandle`] can be used as frontend to programmatically send commands to it and
/// interact with it.
///
/// The [`TransactionsManager`] is responsible for:
///    - handling incoming eth messages for transactions.
///    - serving transaction requests.
///    - propagate transactions
///
/// This type communicates with the [`NetworkManager`](crate::NetworkManager) in both directions.
///   - receives incoming network messages.
///   - sends messages to dispatch (responses, propagate tx)
///
/// It is directly connected to the [`TransactionPool`] to retrieve requested transactions and
/// propagate new transactions over the network.
///
/// It can be configured with different policies for transaction propagation and announcement
/// filtering. See [`NetworkPolicies`] for more details.
///
/// ## Network Transaction Processing
///
/// ### Message Types
///
/// - **`Transactions`**: Full transaction broadcasts (rejects blob transactions)
/// - **`NewPooledTransactionHashes`**: Hash announcements
/// - **`GetCells` / `Cells`** (eth/72): Blob cells for transactions whose bodies eth/72 peers send
///   without blobs
///
/// ### Peer Tracking
///
/// - Maintains per-peer transaction cache (default: 10,240 entries)
/// - Prevents duplicate imports and enables efficient propagation
///
/// ### Bad Transaction Handling
///
/// Caches and rejects transactions with consensus violations (gas, signature, chain ID).
/// Penalizes peers sending invalid transactions.
///
/// ### Import Management
///
/// Limits concurrent pool imports and backs off when approaching capacity.
///
/// ### Transaction Fetching
///
/// For announced transactions: filters known → queues unknown → fetches → imports
///
/// On eth/72, blob transactions are imported once their cells are fetched and checked.
///
/// ### Propagation Rules
///
/// Based on: origin (Local/External/Private), peer capabilities, and network state.
/// Disabled during initial sync.
///
/// ### Security
///
/// Rate limiting via reputation, bad transaction isolation, peer scoring.
#[derive(Debug)]
#[must_use = "Manager does nothing unless polled."]
pub struct TransactionsManager<Pool: TransactionPool, N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Access to the transaction pool.
    pool: Pool,
    /// Cache of recovered transaction senders shared with payload execution, if enabled.
    sender_recovery_cache: Option<SenderRecoveryCache>,
    /// Network access.
    network: NetworkHandle<N>,
    /// Subscriptions to all network related events.
    ///
    /// From which we get all new incoming transaction related messages.
    network_events: EventStream<NetworkEvent<PeerRequest<N>>>,
    /// Transaction fetcher to handle inflight and missing transaction requests.
    transaction_fetcher: TransactionFetcher<N>,
    /// Fetches the cells of blob transactions whose bodies eth/72 peers send without blobs.
    blob_fetcher: BlobFetcher<Pool::Transaction>,
    /// Custody set the pooled samples were last asked to fetch.
    sampled_custody: BlobCellMask,
    /// Fetches the custody columns pooled samples lack, one at a time so two merges into a stored
    /// sample can't overwrite each other.
    custody_fetches: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send>>>,
    /// Samples being imported, checked against the custody once the pool holds them, since the
    /// backfill only sees pooled samples.
    importing_samples: B256Set,
    /// Imported samples the next backfill checks, without scanning the pool.
    imported_samples: B256Set,
    /// All currently pending transactions grouped by peers.
    ///
    /// Keep the actual supplying channels so a late validation result cannot disconnect a
    /// new session under the same peer ID.
    transactions_by_peers: B256Map<SmallVec<[PeerRequestSender<PeerRequest<N>>; 1]>>,
    /// Scratch hashes reused when deduplicating announcements.
    announcement_hashes: B256Set,
    /// Transactions that are currently imported into the `Pool`.
    ///
    /// The import process includes:
    ///  - validation of the transactions, e.g. transaction is well formed: valid tx type, fees are
    ///    valid, or for 4844 transaction the blobs are valid. See also
    ///    [`EthTransactionValidator`](reth_transaction_pool::validate::EthTransactionValidator)
    /// - if the transaction is valid, it is added into the pool.
    ///
    /// Once the new transaction reaches the __pending__ state it will be emitted by the pool via
    /// [`TransactionPool::pending_transactions_listener`] and arrive at the `pending_transactions`
    /// receiver.
    pool_imports: FuturesUnordered<PoolImportFuture>,
    /// Stats on pending pool imports that help the node self-monitor.
    pending_pool_imports_info: PendingPoolImportsInfo,
    /// Rejected payload hashes. True marks a proven frame violation on repeat delivery.
    bad_imports: LruMap<TxHash, bool, FbBuildHasher<32>>,
    /// Blob transactions whose sender's previous nonce wasn't pooled, kept while their import runs
    /// so a nonce gap can be retried. Boxed because pool transactions needn't be `Unpin`.
    importing_blob_txs: B256Map<Box<Pool::Transaction>>,
    /// Blob transactions turned away for a nonce gap, by sender and nonce, imported again once the
    /// previous nonce is, since cell checks finish in any order.
    nonce_gapped_blob_txs: LruMap<(Address, u64), Box<Pool::Transaction>>,
    /// All the connected peers.
    peers: HashMap<PeerId, PeerMetadata<N>, FbBuildHasher<64>>,
    /// Send half for the command channel.
    ///
    /// This is kept so that a new [`TransactionsHandle`] can be created at any time.
    command_tx: mpsc::UnboundedSender<TransactionsCommand<N>>,
    /// Incoming commands from [`TransactionsHandle`].
    ///
    /// This will only receive commands if a user manually sends a command to the manager through
    /// the [`TransactionsHandle`] to interact with this type directly.
    command_rx: UnboundedReceiverStream<TransactionsCommand<N>>,
    /// A stream that yields new __pending__ transactions.
    ///
    /// A transaction is considered __pending__ if it is executable on the current state of the
    /// chain. In other words, this only yields transactions that satisfy all consensus
    /// requirements, these include:
    ///   - no nonce gaps
    ///   - all dynamic fee requirements are (currently) met
    ///   - account has enough balance to cover the transaction's gas
    pending_transactions: mpsc::Receiver<TxHash>,
    /// Incoming events from the [`NetworkManager`](crate::NetworkManager).
    transaction_events: MemoryBoundedReceiver<NetworkTransactionEvent<N>>,
    /// How the `TransactionsManager` is configured.
    config: TransactionsManagerConfig,
    /// Network Policies
    policies: NetworkPolicies<N>,
    /// Connected peers the propagation policy allows, as of their session start.
    propagating_peers: PropagatingPeers,
    /// `TransactionsManager` metrics
    metrics: TransactionsManagerMetrics,
    /// `AnnouncedTxTypes` metrics
    announced_tx_types_metrics: AnnouncedTxTypesMetrics,
}

impl<Pool: TransactionPool, N: NetworkPrimitives> TransactionsManager<Pool, N> {
    /// Sets up a new instance.
    ///
    /// Note: This expects an existing [`NetworkManager`](crate::NetworkManager) instance.
    pub fn new(
        network: NetworkHandle<N>,
        pool: Pool,
        from_network: MemoryBoundedReceiver<NetworkTransactionEvent<N>>,
        transactions_manager_config: TransactionsManagerConfig,
    ) -> Self {
        Self::with_policy(
            network,
            pool,
            from_network,
            transactions_manager_config,
            NetworkPolicies::new(
                TransactionPropagationKind::default(),
                StrictEthAnnouncementFilter::default(),
            ),
        )
    }
}

impl<Pool: TransactionPool, N: NetworkPrimitives> TransactionsManager<Pool, N> {
    /// Sets up a new instance with given the settings.
    ///
    /// Note: This expects an existing [`NetworkManager`](crate::NetworkManager) instance.
    pub fn with_policy(
        network: NetworkHandle<N>,
        pool: Pool,
        from_network: MemoryBoundedReceiver<NetworkTransactionEvent<N>>,
        transactions_manager_config: TransactionsManagerConfig,
        policies: NetworkPolicies<N>,
    ) -> Self {
        let network_events = network.event_listener();

        let (command_tx, command_rx) = mpsc::unbounded_channel();

        let transaction_fetcher =
            TransactionFetcher::new(transactions_manager_config.transaction_fetcher_config.clone());

        // install a listener for new __pending__ transactions that are allowed to be propagated
        // over the network
        let pending = pool.pending_transactions_listener();
        let pending_pool_imports_info = PendingPoolImportsInfo::new(
            transactions_manager_config.max_pending_pool_imports,
            transactions_manager_config.max_pending_pool_imports_bytes,
        );
        let metrics = TransactionsManagerMetrics::default();
        metrics
            .capacity_pending_pool_imports
            .increment(pending_pool_imports_info.max_pending_pool_imports as u64);
        metrics
            .capacity_pending_pool_imports_bytes
            .increment(pending_pool_imports_info.max_pending_pool_imports_bytes as u64);

        // Called by path: importing `NetworkInfo` would make `is_syncing` ambiguous with
        // `SyncStateProvider`'s.
        let custody = reth_network_api::NetworkInfo::cell_custody(&network).clone();
        let sampled_custody = custody.get();
        let blob_fetcher =
            BlobFetcher::new(custody, transactions_manager_config.blob_fetch_probability)
                .with_max_input_bytes(pool.max_tx_input_bytes())
                .with_kzg_settings(pool.kzg_settings());

        Self {
            pool,
            sender_recovery_cache: None,
            network,
            network_events,
            transaction_fetcher,
            blob_fetcher,
            sampled_custody,
            custody_fetches: Default::default(),
            importing_samples: Default::default(),
            imported_samples: Default::default(),
            transactions_by_peers: Default::default(),
            announcement_hashes: B256Set::default(),
            pool_imports: Default::default(),
            pending_pool_imports_info,
            bad_imports: LruMap::with_hasher(DEFAULT_MAX_COUNT_BAD_IMPORTS, Default::default()),
            importing_blob_txs: Default::default(),
            nonce_gapped_blob_txs: LruMap::new(MAX_NONCE_GAPPED_BLOB_TXS),
            peers: Default::default(),
            command_tx,
            command_rx: UnboundedReceiverStream::new(command_rx),
            pending_transactions: pending,
            transaction_events: from_network,
            config: transactions_manager_config,
            policies,
            propagating_peers: Default::default(),
            metrics,
            announced_tx_types_metrics: AnnouncedTxTypesMetrics::default(),
        }
    }

    /// Returns a new handle that can send commands to this type.
    pub fn handle(&self) -> TransactionsHandle<N> {
        TransactionsHandle { manager_tx: self.command_tx.clone() }
    }

    /// Uses the provided sender recovery cache.
    pub fn with_sender_recovery_cache(mut self, cache: SenderRecoveryCache) -> Self {
        self.sender_recovery_cache = Some(cache);
        self
    }

    /// Returns the peers the propagation policy allows, updated as sessions start and close.
    pub(crate) fn propagating_peers(&self) -> PropagatingPeers {
        Arc::clone(&self.propagating_peers)
    }

    /// Returns whether pending pool imports are below the soft limit.
    ///
    /// Fetch responses are admitted in full when capacity remains, so one response can exceed
    /// the limit by at most 255 transactions (the 256-hash request cap minus one free slot), or
    /// the byte limit by one response message. Further responses and requests wait until imports
    /// fall below both limits again.
    fn has_capacity_for_pending_pool_imports(&self) -> bool {
        self.remaining_pool_import_capacity() > 0
    }

    /// Returns the remaining capacity below the soft limit for pending pool imports.
    ///
    /// Outstanding requests do not reserve capacity. A fetched response is admitted in full
    /// if any capacity remains; while imports exceed the count or byte limit, this returns zero.
    fn remaining_pool_import_capacity(&self) -> usize {
        let info = &self.pending_pool_imports_info;
        if info.pending_pool_imports_bytes.load(Ordering::Relaxed) >=
            info.max_pending_pool_imports_bytes
        {
            return 0
        }
        info.max_pending_pool_imports
            .saturating_sub(info.pending_pool_imports.load(Ordering::Relaxed))
    }

    /// Returns the transaction count and in-memory byte size available to broadcasts, after
    /// reserving space for fetched hashes.
    fn remaining_broadcast_import_capacity(&self) -> (usize, usize) {
        let capacity = self.remaining_pool_import_capacity();
        let info = &self.pending_pool_imports_info;
        let bytes = info
            .max_pending_pool_imports_bytes
            .saturating_sub(info.pending_pool_imports_bytes.load(Ordering::Relaxed));
        if self.transaction_fetcher.num_hashes() == 0 {
            return (capacity, bytes)
        }
        // Reserve one batch (or half a small import budget) for fetched transactions.
        // Broadcasts are processed first and must not consume every newly freed slot.
        let reserved = info
            .max_pending_pool_imports
            .div_ceil(2)
            .min(SOFT_LIMIT_COUNT_HASHES_IN_GET_POOLED_TRANSACTIONS_REQUEST);
        // Likewise reserve one response worth of bytes, so broadcasts can't fill the byte limit
        // that pauses fetching.
        let reserved_bytes = info
            .max_pending_pool_imports_bytes
            .div_ceil(2)
            .min(SOFT_LIMIT_BYTE_SIZE_POOLED_TRANSACTIONS_RESPONSE);
        (capacity.saturating_sub(reserved), bytes.saturating_sub(reserved_bytes))
    }

    fn report_peer_bad_transactions(&self, peer_id: PeerId) {
        self.report_peer(peer_id, ReputationChangeKind::BadTransactions);
        self.metrics.reported_bad_transactions.increment(1);
    }

    fn report_session_bad_transactions(&self, sender: &PeerRequestSender<PeerRequest<N>>) {
        self.network.send_message(NetworkHandleMessage::SessionReputationChange(
            sender.clone(),
            ReputationChangeKind::BadTransactions,
        ));
        self.metrics.reported_bad_transactions.increment(1);
    }

    fn report_invalid_frame(&self, sender: PeerRequestSender<PeerRequest<N>>) {
        self.network.send_message(NetworkHandleMessage::InvalidFrame(sender));
        self.metrics.reported_bad_transactions.increment(1);
    }

    fn report_peer(&self, peer_id: PeerId, kind: ReputationChangeKind) {
        trace!(target: "net::tx", ?peer_id, ?kind, "reporting reputation change");
        self.network.reputation_change(peer_id, kind);
    }

    fn report_already_seen(&self, peer_id: PeerId) {
        trace!(target: "net::tx", ?peer_id, "Penalizing peer for already seen transaction");
        self.network.reputation_change(peer_id, ReputationChangeKind::AlreadySeenTransaction);
    }

    /// Handles a closed peer session, removing the peer from transaction-local tracking state.
    fn on_peer_session_closed(&mut self, peer_id: &PeerId) {
        self.propagating_peers.write().remove(peer_id);
        if let Some(mut peer) = self.peers.remove(peer_id) {
            self.policies.propagation_policy_mut().on_session_closed(&mut peer);
        }
        self.transaction_fetcher.on_peer_disconnected(peer_id);
        self.blob_fetcher.drop_peer(peer_id);
    }

    /// Clear the transaction
    fn on_good_import(&mut self, hash: TxHash) {
        self.transactions_by_peers.remove(&hash);
        self.transaction_fetcher.on_sidecar_result(hash, false);
        // A custody change while a sample was imported missed it, so the next backfill checks it.
        if self.importing_samples.remove(&hash) {
            self.imported_samples.insert(hash);
        }
        // An imported blob transaction no longer needs the cells eth/72 peers announced.
        self.blob_fetcher.remove(&hash);
    }

    /// Retry bad sidecars with other suppliers. Cache only failures of the payload itself.
    fn on_bad_import(&mut self, err: PoolError) {
        let peers = self.transactions_by_peers.remove(&err.hash);
        self.importing_samples.remove(&err.hash);
        if !self.network.is_syncing() &&
            matches!(
                &err.kind,
                PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip8141(
                    Eip8141PoolTransactionError::PublicMempoolPolicy(_)
                ))
            ) &&
            let Some(sender) = peers.as_ref().and_then(|peers| peers.first())
        {
            let now = time::Instant::now();
            let backoff = &mut self.transaction_fetcher.frame_validation_backoff;
            let until = backoff.peek(&sender.peer_id).copied().unwrap_or(now);
            backoff.insert(
                sender.peer_id,
                (until.max(now) + FRAME_VALIDATION_BACKOFF).min(now + MAX_FRAME_VALIDATION_BACKOFF),
            );
        }
        let bad_sidecar = err.is_bad_blob_sidecar();
        self.transaction_fetcher.on_sidecar_result(err.hash, bad_sidecar);

        if bad_sidecar {
            // Only the imported copy was checked. A local KZG failure proves nothing about it.
            if let PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip4844(
                Eip4844PoolTransactionError::InvalidEip4844Blob(error),
            )) = err.kind &&
                blob::is_peer_fault(Err(error)) &&
                let Some(sender) = peers.as_ref().and_then(|peers| peers.first())
            {
                self.report_session_bad_transactions(sender);
            }
            return
        }

        // if we're _currently_ syncing, we ignore a bad transaction
        if !err.is_bad_transaction() || self.network.is_syncing() {
            return
        }
        let invalid_frame = matches!(
            err.kind,
            PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip8141(
                Eip8141PoolTransactionError::InvalidTransaction(_) |
                    Eip8141PoolTransactionError::ChainIdMismatch |
                    Eip8141PoolTransactionError::ProofFailed
            ))
        );
        if let Some(peers) = peers {
            for sender in peers {
                if invalid_frame {
                    self.report_invalid_frame(sender);
                } else {
                    self.report_session_bad_transactions(&sender);
                }
            }
        }
        self.metrics.bad_imports.increment(1);
        self.bad_imports.insert(err.hash, invalid_frame);
    }

    fn on_request_error(&self, peer_id: PeerId, req_err: RequestError) {
        let kind = match req_err {
            RequestError::UnsupportedCapability => ReputationChangeKind::BadProtocol,
            RequestError::Timeout => ReputationChangeKind::Timeout,
            RequestError::ChannelClosed | RequestError::ConnectionDropped => {
                // peer is already disconnected
                return
            }
            RequestError::BadResponse => return self.report_peer_bad_transactions(peer_id),
            RequestError::InvalidRequest => return,
        };
        self.report_peer(peer_id, kind);
    }

    #[inline]
    fn update_poll_metrics(&self, start: Instant, poll_durations: TxManagerPollDurations) {
        let metrics = &self.metrics;

        let TxManagerPollDurations {
            acc_network_events,
            acc_pending_imports,
            acc_tx_events,
            acc_imported_txns,
            acc_fetch_events,
            acc_pending_fetch,
            acc_cmds,
        } = poll_durations;

        // update metrics for whole poll function
        metrics.duration_poll_tx_manager.set(start.elapsed().as_secs_f64());
        // update metrics for nested expressions
        metrics.acc_duration_poll_network_events.set(acc_network_events.as_secs_f64());
        metrics.acc_duration_poll_pending_pool_imports.set(acc_pending_imports.as_secs_f64());
        metrics.acc_duration_poll_transaction_events.set(acc_tx_events.as_secs_f64());
        metrics.acc_duration_poll_imported_transactions.set(acc_imported_txns.as_secs_f64());
        metrics.acc_duration_poll_fetch_events.set(acc_fetch_events.as_secs_f64());
        metrics.acc_duration_fetch_pending_hashes.set(acc_pending_fetch.as_secs_f64());
        metrics.acc_duration_poll_commands.set(acc_cmds.as_secs_f64());
    }
}

impl<Pool: TransactionPool, N: NetworkPrimitives> TransactionsManager<Pool, N> {
    /// Request handler for an incoming `NewPooledTransactionHashes`
    fn on_new_pooled_transaction_hashes(
        &mut self,
        peer_id: PeerId,
        msg: NewPooledTransactionHashes,
    ) {
        // If the node is initially syncing, ignore transactions
        if self.network.is_initially_syncing() {
            return
        }
        if self.network.tx_gossip_disabled() {
            return
        }

        // get handle to peer's session, if the session is still active
        let Some(peer) = self.peers.get_mut(&peer_id) else {
            trace!(
                peer_id = format!("{peer_id:#}"),
                ?msg,
                "discarding announcement from inactive peer"
            );

            return
        };
        // A session only decodes announcements of its own version, so another format was queued
        // by an earlier session of the peer and must not be checked against this one.
        if !msg.is_valid_for_version(peer.version) {
            trace!(
                peer_id = format!("{peer_id:#}"),
                msg_version = ?msg.version(),
                version = ?peer.version,
                "discarding announcement from an earlier session"
            );
            return
        }
        let client = peer.client_version.clone();

        if msg.is_empty() {
            self.report_peer(peer_id, ReputationChangeKind::BadAnnouncement);
            return
        }

        let Ok(mut announcement) =
            TransactionAnnouncement::from_message(&msg, &mut self.announcement_hashes)
        else {
            self.report_peer(peer_id, ReputationChangeKind::BadAnnouncement);
            return
        };
        let has_duplicates = announcement.len() != msg.len();

        // keep track of the transactions the peer knows
        let count_txns_already_seen_by_peer =
            msg.iter_hashes().filter(|hash| !peer.seen_transactions.insert(**hash)).count();
        drop(msg);
        if count_txns_already_seen_by_peer > 0 {
            // this may occur if transactions are sent or announced to a peer, at the same time as
            // the peer sends/announces those hashes to us. this is because, marking
            // txns as seen by a peer is done optimistically upon sending them to the
            // peer.
            self.metrics.messages_with_hashes_already_seen_by_peer.increment(1);
            self.metrics
                .occurrences_hash_already_seen_by_peer
                .increment(count_txns_already_seen_by_peer as u64);

            trace!(target: "net::tx",
                %count_txns_already_seen_by_peer,
                peer_id=format!("{peer_id:#}"),
                ?client,
                "Peer sent hashes that have already been marked as seen by peer"
            );

            self.report_already_seen(peer_id);
        }

        if has_duplicates {
            self.report_peer(peer_id, ReputationChangeKind::BadAnnouncement);
        }

        // Exclude pending imports and known bad transactions before counting types and applying
        // policy. These cheap checks shrink the batch before acquiring the pool lock.
        let mut should_report_peer = false;
        let mut tx_types_counter = TxTypesCounter::default();
        let has_eth68_metadata = announcement.version().has_eth68_metadata();
        let throttle_frames = self.transaction_fetcher.frame_import_throttled(&peer_id);

        announcement.retain(|tx| {
            if throttle_frames &&
                tx.metadata.is_some_and(|metadata| metadata.tx_type == EIP8141_TX_TYPE_ID)
            {
                self.transaction_fetcher.metrics.throttled_frame_transactions.increment(1);
                return false
            }
            if self.bad_imports.contains(&tx.hash) ||
                (self.transactions_by_peers.contains_key(&tx.hash) &&
                    !self.transaction_fetcher.is_awaiting_sidecar(&tx.hash))
            {
                return false
            }
            let (ty_byte, size_val) = tx.metadata.map_or((0, 0), |metadata| {
                match TxType::try_from(metadata.tx_type) {
                    Ok(tx_type) => tx_types_counter.increase_by_tx_type(tx_type),
                    Err(_) => tx_types_counter.increase_other(),
                }
                (metadata.tx_type, metadata.size)
            });

            let decision = self
                .policies
                .announcement_filter()
                .decide_on_announcement(ty_byte, &tx.hash, size_val);

            match decision {
                AnnouncementAcceptance::Accept => true,
                AnnouncementAcceptance::Ignore => false,
                AnnouncementAcceptance::Reject { penalize_peer } => {
                    if penalize_peer {
                        should_report_peer = true;
                    }
                    false
                }
            }
        });

        if has_eth68_metadata {
            self.announced_tx_types_metrics.update_eth68_announcement_metrics(tx_types_counter);
        }

        if should_report_peer {
            self.report_peer(peer_id, ReputationChangeKind::BadAnnouncement);
        }

        // Filter out hashes already in the pool.
        //
        // known txns have already been successfully fetched or received over gossip.
        //
        // most hashes will be filtered out here since the mempool protocol is a gossip
        // protocol, healthy peers will send many of the same hashes.
        //
        let hashes_count_pre_pool_filter = announcement.len();
        self.pool.retain_unknown(&mut announcement);
        if hashes_count_pre_pool_filter > announcement.len() {
            let already_known_hashes_count = hashes_count_pre_pool_filter - announcement.len();
            self.metrics
                .occurrences_hashes_already_in_pool
                .increment(already_known_hashes_count as u64);
        }

        if announcement.is_empty() {
            // nothing to request
            return
        }

        // eth/72 peers announce the cells they keep of each blob transaction.
        self.blob_fetcher.on_announcement(peer_id, &mut announcement);

        trace!(target: "net::tx::propagation",
            peer_id=format!("{peer_id:#}"),
            hashes_len=announcement.len(),
            msg_version=%announcement.version(),
            client_version=%client,
            "received unknown hashes in announcement from peer"
        );

        // Queue hashes for fetching; requests are sent when the manager is polled.
        self.transaction_fetcher.on_announcement(peer_id, announcement);
    }
}

impl<Pool, N> TransactionsManager<Pool, N>
where
    Pool: TransactionPool + Unpin + 'static,
    N: NetworkPrimitives<
        BroadcastedTransaction: SignedTransaction,
        PooledTransaction: SignedTransaction,
    >,
    Pool::Transaction:
        PoolTransaction<Consensus = N::BroadcastedTransaction, Pooled = N::PooledTransaction>,
{
    /// Invoked when transactions in the local mempool are considered __pending__.
    ///
    /// When a transaction in the local mempool is moved to the pending pool, we propagate them to
    /// connected peers over network using the `Transactions` and `NewPooledTransactionHashes`
    /// messages. The Transactions message relays complete transaction objects and is typically
    /// sent to a small, random fraction of connected peers.
    ///
    /// All other peers receive a notification of the transaction hash and can request the
    /// complete transaction object if it is unknown to them. The dissemination of complete
    /// transactions to a fraction of peers usually ensures that all nodes receive the transaction
    /// and won't need to request it.
    fn on_new_pending_transactions(&mut self, hashes: Vec<TxHash>) {
        // We intentionally do not gate this on initial sync.
        // During initial sync we skip importing tx announcements from peers in
        // `on_new_pooled_transaction_hashes`, so transactions reaching this path are local.
        if self.network.tx_gossip_disabled() {
            return
        }

        trace!(target: "net::tx", num_hashes=?hashes.len(), "Start propagating transactions");

        self.propagate_all(hashes);
    }

    /// Propagate the full transactions to a specific peer.
    ///
    /// Returns the propagated transactions.
    fn propagate_full_transactions_to_peer(
        &mut self,
        txs: Vec<TxHash>,
        peer_id: PeerId,
        propagation_mode: PropagationMode,
    ) -> Option<PropagatedTransactions> {
        let peer = self.peers.get_mut(&peer_id)?;
        trace!(target: "net::tx", ?peer_id, "Propagating transactions to peer");
        let mut propagated = PropagatedTransactions::default();

        // filter all transactions unknown to the peer
        let mut full_transactions = FullTransactionsBuilder::new(peer.version);

        let to_propagate = self.pool.get_all(txs).into_iter().map(PropagateTransaction::pool_tx);

        if propagation_mode.is_forced() {
            // skip cache check if forced
            full_transactions.extend(to_propagate);
        } else {
            // Iterate through the transactions to propagate and fill the hashes and full
            // transaction
            for tx in to_propagate {
                if !peer.seen_transactions.contains(tx.tx_hash()) {
                    // Only include if the peer hasn't seen the transaction
                    full_transactions.push(&tx);
                }
            }
        }

        if full_transactions.is_empty() {
            // nothing to propagate
            return None
        }

        let PropagateTransactions { pooled, full } = full_transactions.build();

        // send hashes if any
        for new_pooled_hashes in pooled {
            for hash in new_pooled_hashes.iter_hashes().copied() {
                propagated.record(hash, PropagateKind::Hash(peer_id));
                // mark transaction as seen by peer
                peer.seen_transactions.insert(hash);
            }

            // send hashes of transactions
            self.network.send_transactions_hashes(peer_id, new_pooled_hashes);
        }

        // send full transactions, if any
        if let Some(new_full_transactions) = full {
            for hash in new_full_transactions.iter_hashes() {
                propagated.record(*hash, PropagateKind::Full(peer_id));
                // mark transaction as seen by peer
                peer.seen_transactions.insert(*hash);
            }

            // send full transactions
            self.network.send_broadcast_pool_transactions(peer_id, new_full_transactions);
        }

        // Update propagated transactions metrics
        self.metrics.propagated_transactions.increment(propagated.len() as u64);

        Some(propagated)
    }

    /// Propagate the transaction hashes to the given peer
    ///
    /// Note: This will only send the hashes for transactions that exist in the pool.
    fn propagate_hashes_to(
        &mut self,
        hashes: Vec<TxHash>,
        peer_id: PeerId,
        propagation_mode: PropagationMode,
    ) {
        trace!(target: "net::tx", "Start propagating transactions as hashes");

        // This fetches a transactions from the pool, including the blob transactions, which are
        // only ever sent as hashes.
        let propagated = {
            let Some(peer) = self.peers.get_mut(&peer_id) else {
                // no such peer
                return
            };

            let to_propagate =
                self.pool.get_all(hashes).into_iter().map(PropagateTransaction::pool_tx);

            let mut propagated = PropagatedTransactions::default();

            // check if transaction is known to peer
            let mut hashes = PooledTransactionsHashesBuilder::new(peer.version);

            if propagation_mode.is_forced() {
                hashes.extend(to_propagate)
            } else {
                for tx in to_propagate {
                    if !peer.seen_transactions.contains(tx.tx_hash()) {
                        // Include if the peer hasn't seen it
                        hashes.push(&tx);
                    }
                }
            }

            let messages = hashes.build();

            if messages.is_empty() {
                // nothing to propagate
                return
            }

            for new_pooled_hashes in messages {
                for hash in new_pooled_hashes.iter_hashes().copied() {
                    propagated.record(hash, PropagateKind::Hash(peer_id));
                    peer.seen_transactions.insert(hash);
                }

                trace!(target: "net::tx::propagation", ?peer_id, ?new_pooled_hashes, "Propagating transactions to peer");

                // send hashes of transactions
                self.network.send_transactions_hashes(peer_id, new_pooled_hashes);
            }

            // Update propagated transactions metrics
            self.metrics.propagated_transactions.increment(propagated.len() as u64);

            propagated
        };

        // notify pool so events get fired
        self.pool.on_propagated(propagated);
    }

    /// Propagate the transactions to all connected peers either as full objects or hashes.
    ///
    /// The message for new pooled hashes depends on the negotiated version of the stream.
    /// See [`NewPooledTransactionHashes`]
    ///
    /// Note: EIP-4844 are disallowed from being broadcast in full and are only ever sent as hashes, see also <https://eips.ethereum.org/EIPS/eip-4844#networking>.
    fn propagate_transactions(
        &mut self,
        mut to_propagate: Vec<PropagateTransaction>,
        propagation_mode: PropagationMode,
    ) -> PropagatedTransactions {
        let mut propagated = PropagatedTransactions::default();
        if self.network.tx_gossip_disabled() {
            return propagated
        }

        // Inserting a new hash can evict a known one later in the batch. Deduplicate once
        // across peers and defer new entries until each peer's messages are built.
        if !propagation_mode.is_forced() && to_propagate.len() > 1 {
            let mut unique =
                B256Set::with_capacity_and_hasher(to_propagate.len(), Default::default());
            to_propagate.retain(|tx| unique.insert(*tx.tx_hash()));
        }

        // send full transactions to a set of the connected peers based on the configured mode
        let max_num_full = self.config.propagation_mode.full_peer_count(self.peers.len());

        // Note: Assuming ~random~ order due to random state of the peers map hasher
        let mut num_full_peers = 0;
        for (peer_id, peer) in &mut self.peers {
            if !self.policies.propagation_policy().can_propagate(peer) {
                // skip peers we should not propagate to
                continue
            }

            // determine whether to send full tx objects or hashes.
            let mut builder = if num_full_peers < max_num_full {
                num_full_peers += 1;
                PropagateTransactionsBuilder::full(peer.version, to_propagate.len())
            } else {
                PropagateTransactionsBuilder::pooled(peer.version, to_propagate.len())
            };

            for tx in to_propagate.iter().filter(|tx| tx.can_announce_to(peer.version)) {
                if propagation_mode.is_forced() ||
                    peer.seen_transactions.get(tx.tx_hash()).is_none()
                {
                    builder.push(tx);
                }
            }

            if builder.is_empty() {
                trace!(target: "net::tx", ?peer_id, "Nothing to propagate to peer; has seen all transactions");
                continue
            }

            let PropagateTransactions { pooled, full } = builder.build();

            // send hashes if any
            for mut new_pooled_hashes in pooled {
                // Manual broadcasts can exceed the limit. Only mark hashes that will be sent.
                new_pooled_hashes
                    .truncate(SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE);

                for hash in new_pooled_hashes.iter_hashes().copied() {
                    peer.seen_transactions.insert(hash);
                    propagated.record(hash, PropagateKind::Hash(*peer_id));
                }

                trace!(target: "net::tx", ?peer_id, num_txs=?new_pooled_hashes.len(), "Propagating tx hashes to peer");

                // send hashes of transactions
                self.network.send_transactions_hashes(*peer_id, new_pooled_hashes);
            }

            // send full transactions, if any
            if let Some(new_full_transactions) = full {
                for hash in new_full_transactions.iter_hashes() {
                    peer.seen_transactions.insert(*hash);
                    propagated.record(*hash, PropagateKind::Full(*peer_id));
                }

                trace!(target: "net::tx", ?peer_id, num_txs=?new_full_transactions.len(), "Propagating full transactions to peer");

                // send full transactions
                self.network.send_broadcast_pool_transactions(*peer_id, new_full_transactions);
            }
        }

        // Update propagated transactions metrics
        self.metrics.propagated_transactions.increment(propagated.len() as u64);

        propagated
    }

    /// Propagates the given transactions to the peers
    ///
    /// This fetches all transaction from the pool, including the 4844 blob transactions but
    /// __without__ their sidecar, because 4844 transactions are only ever announced as hashes.
    fn propagate_all(&mut self, hashes: Vec<TxHash>) {
        if self.peers.is_empty() {
            // nothing to propagate
            return
        }
        let propagated = self.propagate_transactions(
            self.pool.get_all(hashes).into_iter().map(PropagateTransaction::pool_tx).collect(),
            PropagationMode::Basic,
        );

        // notify pool so events get fired
        self.pool.on_propagated(propagated);
    }

    /// Request handler for an incoming request for transactions
    fn on_get_pooled_transactions(
        &mut self,
        peer_id: PeerId,
        mut request: GetPooledTransactions,
        response: oneshot::Sender<RequestResult<PooledTransactions<N::PooledTransaction>>>,
    ) {
        // fast exit if gossip is disabled
        if self.network.tx_gossip_disabled() {
            let _ = response.send(Ok(PooledTransactions::default()));
            return
        }
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            // don't serve pending transactions to peers the policy doesn't propagate to
            if !self.policies.propagation_policy().can_propagate(peer) {
                let _ = response.send(Ok(PooledTransactions::default()));
                return
            }

            let limit = GetPooledTransactionLimit::ResponseSizeSoftLimit(
                self.config
                    .transaction_fetcher_config
                    .soft_limit_byte_size_pooled_transactions_response,
            );
            // serve at most the soft limit of hashes, partial responses are allowed
            request.0.truncate(SOFT_LIMIT_COUNT_HASHES_IN_GET_POOLED_TRANSACTIONS_REQUEST);
            // eth/72 peers fetch blobs with `GetCells`.
            let transactions = if peer.version.is_eth72_or_newer() {
                self.pool.get_pooled_transaction_elements_without_blobs(request.0, limit)
            } else {
                self.pool.get_pooled_transaction_elements(request.0, limit)
            };
            trace!(target: "net::tx::propagation", sent_txs=?transactions.iter().map(|tx| tx.tx_hash()), "Sending requested transactions to peer");

            // we sent a response at which point we assume that the peer is aware of the
            // transactions
            peer.seen_transactions.extend(transactions.iter().map(|tx| *tx.tx_hash()));

            let resp = PooledTransactions(transactions);
            let _ = response.send(Ok(resp));
        }
    }

    /// Handles a command received from a detached [`TransactionsHandle`]
    fn on_command(&mut self, cmd: TransactionsCommand<N>) {
        match cmd {
            TransactionsCommand::PropagateHash(hash) => {
                self.on_new_pending_transactions(vec![hash])
            }
            TransactionsCommand::PropagateHashesTo(hashes, peer) => {
                self.propagate_hashes_to(hashes, peer, PropagationMode::Forced)
            }
            TransactionsCommand::GetActivePeers(tx) => {
                let peers = self.peers.keys().copied().collect::<HashSet<_>>();
                tx.send(peers).ok();
            }
            TransactionsCommand::PropagateTransactionsTo(txs, peer) => {
                if let Some(propagated) =
                    self.propagate_full_transactions_to_peer(txs, peer, PropagationMode::Forced)
                {
                    self.pool.on_propagated(propagated);
                }
            }
            TransactionsCommand::PropagateTransactions(txs) => self.propagate_all(txs),
            TransactionsCommand::BroadcastTransactions(mut txs) => {
                // Use the pooled sizes and only announce blobs the pool allows peers to fetch.
                let blob_txs = txs
                    .extract_if(.., |tx| !tx.is_broadcastable_in_full())
                    .map(|tx| *tx.tx_hash())
                    .collect();
                txs.extend(
                    self.pool
                        .get_all(blob_txs)
                        .into_iter()
                        .filter(|tx| tx.propagate)
                        .map(PropagateTransaction::pool_tx),
                );
                let propagated = self.propagate_transactions(txs, PropagationMode::Forced);
                self.pool.on_propagated(propagated);
            }
            TransactionsCommand::GetTransactionHashes { peers, tx } => {
                let mut res = HashMap::with_capacity_and_hasher(peers.len(), Default::default());
                for peer_id in peers {
                    let hashes = self
                        .peers
                        .get(&peer_id)
                        .map(|peer| peer.seen_transactions.iter().copied().collect::<B256Set>())
                        .unwrap_or_default();
                    res.insert(peer_id, hashes);
                }
                tx.send(res).ok();
            }
            TransactionsCommand::GetPeerSender { peer_id, peer_request_sender } => {
                let sender = self.peers.get(&peer_id).map(|peer| peer.request_tx.clone());
                peer_request_sender.send(sender).ok();
            }
        }
    }

    /// Handles session establishment and peer transactions initialization.
    ///
    /// This is invoked when a new session is established.
    fn handle_peer_session(
        &mut self,
        info: SessionInfo,
        messages: PeerRequestSender<PeerRequest<N>>,
    ) {
        let SessionInfo { peer_id, client_version, version, .. } = info;

        // A missed close must not let a new session inherit the old one's requests.
        if let Some(old) = self.peers.get(&peer_id) &&
            !old.request_tx.to_session_tx.same_channel(&messages.to_session_tx)
        {
            self.on_peer_session_closed(&peer_id);
        }

        // Insert a new peer into the peerset.
        let peer = PeerMetadata::<N>::new(
            messages,
            version,
            client_version,
            self.config.max_transactions_seen_by_peer_history,
            info.peer_kind,
        );
        let peer = match self.peers.entry(peer_id) {
            Entry::Occupied(mut entry) => {
                entry.insert(peer);
                entry.into_mut()
            }
            Entry::Vacant(entry) => entry.insert(peer),
        };

        self.policies.propagation_policy_mut().on_session_established(peer);
        // A new session replaces the peer's grant, also one a missed close left behind.
        if self.policies.propagation_policy().can_propagate(peer) {
            self.propagating_peers.write().insert(peer_id);
        } else {
            self.propagating_peers.write().remove(&peer_id);
        }

        // Send a `NewPooledTransactionHashes` to the peer with up to
        // `SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE`
        // transactions in the pool.
        if self.network.is_initially_syncing() || self.network.tx_gossip_disabled() {
            trace!(target: "net::tx", ?peer_id, "Skipping transaction broadcast: node syncing or gossip disabled");
            return
        }

        // skip peers we should not propagate to
        if !self.policies.propagation_policy().can_propagate(peer) {
            return
        }

        // Get transactions to broadcast
        let pooled_txs = self.pool.pooled_transactions_max(
            SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE,
        );
        if pooled_txs.is_empty() {
            trace!(target: "net::tx", ?peer_id, "No transactions in the pool to broadcast");
            return;
        }

        // Build and send transaction hashes message
        let mut msg_builder = PooledTransactionsHashesBuilder::new(version);
        for pooled_tx in pooled_txs {
            msg_builder.push_pooled(pooled_tx);
        }

        for msg in msg_builder.build() {
            peer.seen_transactions.extend(msg.iter_hashes().copied());
            debug!(target: "net::tx", ?peer_id, tx_count = msg.len(), "Broadcasting transaction hashes");
            self.network.send_transactions_hashes(peer_id, msg);
        }
    }

    /// Handles a received event related to common network events.
    pub(crate) fn on_network_event(&mut self, event_result: NetworkEvent<PeerRequest<N>>) {
        match event_result {
            NetworkEvent::Peer(PeerEvent::SessionClosed { peer_id, .. }) => {
                self.on_peer_session_closed(&peer_id);
            }
            NetworkEvent::ActivePeerSession { info, messages } => {
                // process active peer session and broadcast available transaction from the pool
                self.handle_peer_session(info, messages);
            }
            NetworkEvent::Peer(PeerEvent::SessionEstablished(info)) => {
                let peer_id = info.peer_id;
                // get messages from existing peer
                let messages = match self.peers.get(&peer_id) {
                    Some(p) => p.request_tx.clone(),
                    None => {
                        debug!(target: "net::tx", ?peer_id, "No peer request sender found");
                        return;
                    }
                };
                self.handle_peer_session(info, messages);
            }
            _ => {}
        }
    }

    /// Returns true if the ingress policy allows processing messages from the given peer.
    fn accepts_incoming_from(&self, peer_id: &PeerId) -> bool {
        if self.config.ingress_policy.allows_all() {
            return true;
        }
        let Some(peer) = self.peers.get(peer_id) else {
            return false;
        };
        self.config.ingress_policy.allows(peer.peer_kind())
    }

    /// Handles dedicated transaction events related to the `eth` protocol.
    fn on_network_tx_event(&mut self, event: NetworkTransactionEvent<N>) {
        match event {
            NetworkTransactionEvent::IncomingTransactions { session, msg } => {
                let peer_id = session.peer_id;
                if !self.peers.get(&peer_id).is_some_and(|peer| {
                    peer.request_tx.to_session_tx.same_channel(&session.to_session_tx)
                }) {
                    return
                }
                if !self.accepts_incoming_from(&peer_id) {
                    trace!(target: "net::tx", peer_id=format!("{peer_id:#}"), policy=?self.config.ingress_policy, "Ignoring full transactions from peer blocked by ingress policy");
                    return;
                }

                // ensure we didn't receive any blob transactions as these are disallowed to be
                // broadcasted in full

                let has_blob_txs = msg.iter().any(|tx| !tx.is_broadcastable_in_full());

                let non_blob_txs = msg
                    .into_iter()
                    .map(N::PooledTransaction::try_from)
                    .filter_map(Result::ok)
                    .collect();

                self.import_transactions(peer_id, non_blob_txs, TransactionSource::Broadcast);

                if has_blob_txs {
                    debug!(target: "net::tx", ?peer_id, "received bad full blob transaction broadcast");
                    self.report_peer_bad_transactions(peer_id);
                }
            }
            NetworkTransactionEvent::IncomingPooledTransactionHashes { peer_id, msg } => {
                if !self.accepts_incoming_from(&peer_id) {
                    trace!(target: "net::tx", peer_id=format!("{peer_id:#}"), policy=?self.config.ingress_policy, "Ignoring transaction hashes from peer blocked by ingress policy");
                    return;
                }
                self.on_new_pooled_transaction_hashes(peer_id, msg)
            }
            NetworkTransactionEvent::GetPooledTransactions { peer_id, request, response } => {
                self.on_get_pooled_transactions(peer_id, request, response)
            }
            NetworkTransactionEvent::GetTransactionsHandle(response) => {
                let _ = response.send(Some(self.handle()));
            }
        }
    }

    /// Starts the import process for the given transactions.
    ///
    /// Callers must check import capacity before consuming a fetch response. Responses are
    /// admitted in full and may overshoot the soft limit by one bounded response; broadcasts
    /// are truncated to their available capacity.
    fn import_transactions(
        &mut self,
        peer_id: PeerId,
        transactions: PooledTransactions<N::PooledTransaction>,
        source: TransactionSource,
    ) {
        // If the node is pipeline syncing, ignore transactions
        if self.network.is_initially_syncing() {
            return
        }
        if self.network.tx_gossip_disabled() {
            return
        }

        let (version, client_version, current_session) = match &source {
            TransactionSource::Broadcast => {
                let Some(peer) = self.peers.get(&peer_id) else { return };
                (peer.version(), peer.client_version.clone(), true)
            }
            TransactionSource::Response { version, client_version, current_session } => {
                (*version, client_version.clone(), *current_session)
            }
        };
        let is_broadcast = source.is_broadcast();
        let mut transactions = transactions.0;

        // Fetched batches may exceed the soft limit: their request size is bounded, and the
        // caller stops consuming responses until capacity becomes available again.
        if is_broadcast {
            let (capacity, byte_capacity) = self.remaining_broadcast_import_capacity();
            let mut bytes = 0usize;
            let admitted = transactions
                .iter()
                .take(capacity)
                .take_while(|tx| {
                    bytes = bytes.saturating_add(tx.size());
                    bytes <= byte_capacity
                })
                .count();
            if transactions.len() > admitted {
                self.metrics
                    .skipped_transactions_pending_pool_imports_at_capacity
                    .increment((transactions.len() - admitted) as u64);
                transactions.truncate(admitted);
            }
        }

        if is_broadcast && self.transaction_fetcher.frame_import_throttled(&peer_id) {
            let before = transactions.len();
            transactions.retain(|tx| tx.ty() != EIP8141_TX_TYPE_ID);
            self.transaction_fetcher
                .metrics
                .throttled_frame_transactions
                .increment((before - transactions.len()) as u64);
        }

        if transactions.is_empty() {
            return
        }

        let start = Instant::now();

        // Responses are settled by the fetcher and, for full sidecars, the import result.
        if is_broadcast {
            self.transaction_fetcher
                .on_transactions_received(transactions.iter().map(|tx| tx.tx_hash()));
        }

        // track that the peer knows these transaction, but only if this is a new broadcast.
        // If we received the transactions as the response to our `GetPooledTransactions``
        // requests (based on received `NewPooledTransactionHashes`) then we already
        // recorded the hashes as seen by this peer in `Self::on_new_pooled_transaction_hashes`.
        let mut num_already_seen_by_peer = 0;
        if is_broadcast && let Some(peer) = self.peers.get_mut(&peer_id) {
            for tx in &transactions {
                if !peer.seen_transactions.insert(*tx.tx_hash()) {
                    num_already_seen_by_peer += 1;
                }
            }
        }

        // tracks the quality of the given transactions
        let mut has_bad_transactions = false;
        let mut has_invalid_frame = false;
        let sender =
            self.peers.get(&peer_id).filter(|_| current_session).map(PeerMetadata::request_tx);

        // 1. Remove known, already-tracked, and invalid transactions first since these are
        // cheap in-memory checks against local maps
        transactions.retain(|tx| {
            if let Entry::Occupied(mut entry) = self.transactions_by_peers.entry(*tx.tx_hash()) {
                let peers = entry.get_mut();
                // Only the first copy's sidecar is checked. Identical broadcasts, however,
                // are evidence against each session that actually delivered the payload.
                if tx.is_broadcastable_in_full() &&
                    let Some(sender) = sender
                {
                    if let Some(old) = peers.iter_mut().find(|peer| peer.peer_id == peer_id) {
                        old.clone_from(sender);
                    } else {
                        peers.push(sender.clone());
                    }
                }
                return false
            }
            if let Some(&invalid_frame) = self.bad_imports.peek(tx.tx_hash()) {
                trace!(target: "net::tx",
                    peer_id=format!("{peer_id:#}"),
                    hash=%tx.tx_hash(),
                    %client_version,
                    "received a known bad transaction from peer"
                );
                has_invalid_frame |= invalid_frame;
                has_bad_transactions |= !invalid_frame;
                return false;
            }
            true
        });

        // 2. filter out txns already inserted into pool
        let txns_count_pre_pool_filter = transactions.len();
        self.pool.retain_unknown(&mut transactions);
        if txns_count_pre_pool_filter > transactions.len() {
            let already_known_txns_count = txns_count_pre_pool_filter - transactions.len();
            self.metrics
                .occurrences_transactions_already_in_pool
                .increment(already_known_txns_count as u64);
        }

        let txs_len = transactions.len();

        let recover = |tx| {
            let recovered = Pool::Transaction::try_recover_with_cache_opt(
                tx,
                self.sender_recovery_cache.as_ref(),
            );
            match recovered {
                Ok(tx) => Some(tx),
                Err(badtx) => {
                    trace!(target: "net::tx",
                        peer_id=format!("{peer_id:#}"),
                        hash=%badtx.tx_hash(),
                        client_version=%client_version,
                        "failed ecrecovery for transaction"
                    );
                    None
                }
            }
        };

        let mut new_txs = transactions.into_par_iter().filter_map(recover).collect::<Vec<_>>();

        has_bad_transactions |= new_txs.len() != txs_len;

        // eth/72 peers send blob transactions without their blobs, per EIP-8070. Their bodies
        // wait in the blob fetcher for their cells, which then hands them back for the import.
        if version.is_eth72_or_newer() {
            for tx in new_txs.extract_if(.., |tx| tx.is_blob_transaction()) {
                has_bad_transactions |= !self.blob_fetcher.body(peer_id, tx);
            }
            // A frame announcement cannot reveal whether its optional blobs are present.
            for tx in new_txs.iter().filter(|tx| tx.is_eip8141()) {
                self.blob_fetcher.remove(tx.hash());
            }
        }

        // Report at most one cached breach per batch. A hash announcement alone isn't evidence.
        if has_invalid_frame &&
            !self.network.is_syncing() &&
            let Some(sender) = sender
        {
            self.report_invalid_frame(sender.clone());
        }

        // Record the transactions as seen by the peer
        for tx in &new_txs {
            self.transactions_by_peers.insert(*tx.hash(), sender.cloned().into_iter().collect());
        }

        // 3. import new transactions as a batch to minimize lock contention on the underlying
        // pool
        self.import_recovered_transactions(new_txs);

        if num_already_seen_by_peer > 0 {
            self.metrics.messages_with_transactions_already_seen_by_peer.increment(1);
            self.metrics
                .occurrences_of_transaction_already_seen_by_peer
                .increment(num_already_seen_by_peer);
            trace!(target: "net::tx", num_txs=%num_already_seen_by_peer, ?peer_id, client=%client_version, "Peer sent already seen transactions");
        }

        if has_bad_transactions && let Some(sender) = sender {
            // peer sent us invalid transactions
            self.report_session_bad_transactions(sender)
        }

        if num_already_seen_by_peer > 0 {
            self.report_already_seen(peer_id);
        }

        self.metrics.pool_import_prepare_duration.record(start.elapsed());
    }

    /// Queues recovered transactions for a batched pool import, counted against the import
    /// limits.
    fn import_recovered_transactions(&self, new_txs: Vec<Pool::Transaction>) {
        if !new_txs.is_empty() {
            let pool = self.pool.clone();
            // update metrics
            let metric_pending_pool_imports = self.metrics.pending_pool_imports.clone();
            metric_pending_pool_imports.increment(new_txs.len() as f64);
            // The import holds the decoded transactions, including blob sidecars, until it
            // completes. Decoded access and authorization lists take several times their encoded
            // size, so the encoded length would undercount them.
            let bytes = new_txs.iter().map(PoolTransaction::admission_size).sum::<usize>();
            let metric_pending_pool_imports_bytes = self.metrics.pending_pool_imports_bytes.clone();
            metric_pending_pool_imports_bytes.increment(bytes as f64);

            // update self-monitoring info
            self.pending_pool_imports_info
                .pending_pool_imports
                .fetch_add(new_txs.len(), Ordering::Relaxed);
            let tx_manager_info_pending_pool_imports =
                self.pending_pool_imports_info.pending_pool_imports.clone();
            self.pending_pool_imports_info
                .pending_pool_imports_bytes
                .fetch_add(bytes, Ordering::Relaxed);
            let tx_manager_info_pending_pool_imports_bytes =
                self.pending_pool_imports_info.pending_pool_imports_bytes.clone();

            trace!(target: "net::tx::propagation", new_txs_len=?new_txs.len(), "Importing new transactions");
            let import = Box::pin(async move {
                let added = new_txs.len();
                let res = pool.add_external_transactions(new_txs).await;

                // update metrics
                metric_pending_pool_imports.decrement(added as f64);
                metric_pending_pool_imports_bytes.decrement(bytes as f64);
                // update self-monitoring info
                tx_manager_info_pending_pool_imports.fetch_sub(added, Ordering::Relaxed);
                tx_manager_info_pending_pool_imports_bytes.fetch_sub(bytes, Ordering::Relaxed);

                res
            });

            self.pool_imports.push(import);
        }
    }

    /// Processes a batch import results.
    fn on_batch_import_result(&mut self, batch_results: Vec<PoolResult<AddedTransactionOutcome>>) {
        for res in batch_results {
            match res {
                Ok(AddedTransactionOutcome { hash, .. }) => {
                    let imported = self.importing_blob_txs.remove(&hash);
                    self.on_good_import(hash);
                    self.import_next_nonce_gapped(hash, imported);
                }
                Err(err) => {
                    let importing = self.importing_blob_txs.remove(&err.hash);
                    // A nonce too low has no previous nonce to wait for.
                    let nonce_gap = matches!(
                        &err.kind,
                        PoolErrorKind::InvalidTransaction(InvalidPoolTransactionError::Eip4844(
                            Eip4844PoolTransactionError::Eip4844NonceGap
                        ))
                    );
                    self.on_bad_import(err);
                    if nonce_gap && let Some(tx) = importing {
                        self.on_blob_nonce_gap(tx);
                    }
                }
            }
        }
    }

    /// Keeps a verified blob transaction the pool turned away for a nonce gap until the previous
    /// nonce of its sender is imported, or imports it again if that nonce arrived since.
    /// A local retry must never be attributed to a new connection under the same peer ID.
    fn on_blob_nonce_gap(&mut self, tx: Box<Pool::Transaction>) {
        let (sender, nonce) = (tx.sender(), tx.nonce());
        if nonce > 0 && self.pool.get_transaction_by_sender_and_nonce(sender, nonce - 1).is_some() {
            self.import_verified_blob_transactions(vec![(None, *tx)]);
        } else {
            self.nonce_gapped_blob_txs.insert((sender, nonce), tx);
        }
    }

    /// Imports the blob transaction waiting for the nonce after the imported transaction `hash`,
    /// if any. `imported` is the transaction if it came from the blob fetcher.
    fn import_next_nonce_gapped(&mut self, hash: TxHash, imported: Option<Box<Pool::Transaction>>) {
        if self.nonce_gapped_blob_txs.is_empty() {
            return
        }
        let Some((sender, nonce)) = imported
            .map(|tx| (tx.sender(), tx.nonce()))
            .or_else(|| self.pool.get(&hash).map(|tx| (tx.sender(), tx.nonce())))
        else {
            return
        };
        if let Some(tx) = self.nonce_gapped_blob_txs.remove(&(sender, nonce + 1)) {
            self.import_verified_blob_transactions(vec![(None, *tx)]);
        }
    }

    /// Queues the blob transactions whose cells passed their check, each with the peer that sent
    /// its body, skipping known bad transactions and imports already in flight.
    fn import_verified_blob_transactions(
        &mut self,
        verified: Vec<(Option<PeerId>, Pool::Transaction)>,
    ) {
        let mut txs = Vec::with_capacity(verified.len());
        for (peer_id, tx) in verified {
            // Backoff was checked before accepting the body. Its suppliers have since
            // been released, so only a known bad payload can rule it out here.
            if self.bad_imports.contains(tx.hash()) {
                continue
            }

            // An import of the same transaction already in flight decides it, as in
            // `import_transactions`, so each import keeps its own peer.
            if let Entry::Vacant(entry) = self.transactions_by_peers.entry(*tx.hash()) {
                let sender = peer_id.and_then(|id| self.peers.get(&id));
                entry.insert(sender.map(|peer| peer.request_tx.clone()).into_iter().collect());
                if tx.blob_cell_availability().is_some() {
                    self.importing_samples.insert(*tx.hash());
                }
                // Only a transaction whose previous nonce isn't pooled yet can hit a nonce gap.
                let (sender, nonce) = (tx.sender(), tx.nonce());
                if nonce > 0 &&
                    self.pool.get_transaction_by_sender_and_nonce(sender, nonce - 1).is_none()
                {
                    self.importing_blob_txs.insert(*tx.hash(), Box::new(tx.clone()));
                }
                txs.push(tx);
            }
        }
        // A sender's transactions checked together reach the pool in nonce order.
        txs.sort_unstable_by_key(|tx| (tx.sender(), tx.nonce()));
        self.import_recovered_transactions(txs);
    }

    /// Processes a [`FetchEvent`].
    fn on_fetch_event(&mut self, fetch_event: FetchEvent<N::PooledTransaction>) {
        match fetch_event {
            FetchEvent::TransactionsFetched {
                peer_id,
                transactions,
                sidecars,
                report_peer,
                current_session,
                version,
                client_version,
            } => {
                self.import_transactions(
                    peer_id,
                    transactions,
                    TransactionSource::Response { version, client_version, current_session },
                );
                // Filtered responses never produce an import result.
                for hash in sidecars {
                    if !self.transactions_by_peers.contains_key(&hash) {
                        self.transaction_fetcher.on_sidecar_result(hash, false);
                    }
                }
                if report_peer &&
                    current_session &&
                    let Some(peer) = self.peers.get(&peer_id)
                {
                    self.report_session_bad_transactions(&peer.request_tx);
                }
            }
            FetchEvent::FetchError { peer_id, error } => {
                trace!(target: "net::tx", ?peer_id, %error, "requesting transactions from peer failed");
                self.on_request_error(peer_id, error);
            }
            FetchEvent::EmptyResponse { peer_id } => {
                trace!(target: "net::tx", ?peer_id, "peer returned empty response");
            }
            FetchEvent::AnnouncementMismatch { peer_id } => {
                self.disconnect_for_breach(peer_id, ReputationChangeKind::BadAnnouncement);
            }
        }
    }

    // Reports `peer_id` with `kind` and disconnects it for a protocol breach.
    fn disconnect_for_breach(&mut self, peer_id: PeerId, kind: ReputationChangeKind) {
        let Some(peer) = self.peers.get(&peer_id) else { return };
        let requests = peer.request_tx().clone();
        // Remove the session from transaction tracking before the transport disconnects.
        self.on_peer_session_closed(&peer_id);
        self.report_peer(peer_id, kind);
        self.network.send_message(NetworkHandleMessage::DisconnectSession(
            requests,
            DisconnectReason::ProtocolBreach,
        ));
    }

    // Fetches the custody columns pooled samples lack when the custody set changes, and those of
    // samples imported since, one fetch at a time. A change during a fetch waits for it.
    fn poll_custody_backfill(&mut self, cx: &mut Context<'_>) {
        loop {
            if self.custody_fetches.is_empty() {
                let custody = reth_network_api::NetworkInfo::cell_custody(&self.network).get();
                // A change checks the whole pool, which holds the imported samples too.
                let fetch = if custody != self.sampled_custody {
                    self.sampled_custody = custody;
                    self.imported_samples.clear();
                    let all = self.pool.all_transactions();
                    self.sample_missing_columns(custody, all.pending.into_iter().chain(all.queued))
                } else if !self.imported_samples.is_empty() {
                    let imported = self.pool.get_all(self.imported_samples.drain().collect());
                    self.sample_missing_columns(custody, imported)
                } else {
                    None
                };
                self.custody_fetches.extend(fetch);
            }
            let Poll::Ready(Some(())) = self.custody_fetches.poll_next_unpin(cx) else { return };
        }
    }

    // Returns a fetch of the `custody` columns the `txs` samples lack, from a few eth/72 peers, or
    // `None` if every sample holds them. Samples are checked against what they hold rather than the
    // last custody, so the columns an earlier fetch missed are asked again.
    fn sample_missing_columns(
        &self,
        custody: BlobCellMask,
        txs: impl IntoIterator<Item = Arc<ValidPoolTransaction<Pool::Transaction>>>,
    ) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        let samples = txs
            .into_iter()
            .filter_map(|tx| {
                let missing = custody.difference(tx.transaction.blob_cell_availability()?.get());
                (missing.count() > 0).then(|| (*tx.hash(), missing))
            })
            .collect::<Vec<_>>();
        if samples.is_empty() {
            return None
        }
        // A peer's history also holds the hashes we announced to it, so it doesn't tell who holds a
        // sample, and any eth/72 peer is asked.
        let providers = self
            .peers
            .values()
            .filter(|peer| peer.version >= EthVersion::Eth72)
            .take(MAX_CUSTODY_PROVIDERS)
            .map(|peer| peer.request_tx.clone())
            .collect();
        Some(Box::pin(fetch_missing_columns(self.pool.clone(), samples, providers)))
    }
}

/// An endless future. Preemption ensure that future is non-blocking, nonetheless. See
/// [`crate::NetworkManager`] for more context on the design pattern.
///
/// This should be spawned or used as part of `reth_concurrency::_async::select!`.
//
// spawned in `NodeConfig::start_network`(reth_node_core::NodeConfig) and
// `NetworkConfig::start_network`(reth_network::NetworkConfig)
impl<
        Pool: TransactionPool + Unpin + 'static,
        N: NetworkPrimitives<
            BroadcastedTransaction: SignedTransaction,
            PooledTransaction: SignedTransaction,
        >,
    > Future for TransactionsManager<Pool, N>
where
    Pool::Transaction:
        PoolTransaction<Consensus = N::BroadcastedTransaction, Pooled = N::PooledTransaction>,
{
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let start = Instant::now();
        let mut poll_durations = TxManagerPollDurations::default();

        let this = self.get_mut();

        // All streams are polled until their corresponding budget is exhausted, then we manually
        // yield back control to tokio. See `NetworkManager` for more context on the design
        // pattern.

        // Advance network/peer related events (update peers map).
        let maybe_more_network_events = metered_poll_nested_stream_with_budget!(
            poll_durations.acc_network_events,
            "net::tx",
            "Network events stream",
            DEFAULT_BUDGET_TRY_DRAIN_STREAM,
            this.network_events.poll_next_unpin(cx),
            |event| this.on_network_event(event)
        );

        // Advance incoming transaction events (stream new txns/announcements from
        // network manager and queue for import to pool/fetch txns).
        //
        // Announcements are queued in the transaction fetcher, requests for them are sent
        // further below.
        //
        // Decoded broadcasts may exceed the available import capacity. Admission truncates
        // them before filtering and sender recovery, reserving capacity for fetched transactions.
        let maybe_more_tx_events = metered_poll_nested_stream_with_budget!(
            poll_durations.acc_tx_events,
            "net::tx",
            "Network transaction events stream",
            DEFAULT_BUDGET_TRY_DRAIN_NETWORK_TRANSACTION_EVENTS,
            this.transaction_events.poll_next_unpin(cx),
            |event: NetworkTransactionEvent<N>| this.on_network_tx_event(event),
        );

        // Advance inflight fetch requests (flush transaction fetcher and queue for
        // import to pool).
        //
        // Pace response consumption with the soft import limit. Dispatch checks capacity but
        // does not reserve it for outstanding requests, so concurrent responses can exceed it.
        // Admit one complete response while capacity remains (at most 256 transactions), then
        // pause here if it fills or overshoots the limit. Existing requests continue in flight;
        // completed responses wait in their channels until pool imports free capacity.
        let mut maybe_more_tx_fetch_events = metered_poll_nested_stream_with_budget!(
            poll_durations.acc_fetch_events,
            "net::tx",
            "Transaction fetch events stream",
            DEFAULT_BUDGET_TRY_DRAIN_STREAM,
            if this.has_capacity_for_pending_pool_imports() {
                this.transaction_fetcher.poll_next_unpin(cx)
            } else {
                Poll::Pending
            },
            |event| this.on_fetch_event(event),
        );

        // Import blob transactions whose cells passed their check.
        if this.has_capacity_for_pending_pool_imports() &&
            let Poll::Ready(checked) = this.blob_fetcher.poll(cx, &this.peers)
        {
            let mut verified = Vec::with_capacity(checked.len());
            for result in checked {
                match result {
                    Ok(tx) => verified.push(tx),
                    // Peers sending invalid cells must be disconnected, see
                    // <https://github.com/ethereum/devp2p/blob/master/caps/eth.md#cells-0x15>, but
                    // only a body's sender failing its own proofs is certainly at fault.
                    Err((peer_id, true)) => {
                        this.disconnect_for_breach(peer_id, ReputationChangeKind::BadTransactions)
                    }
                    // A session opened since didn't send them, so it stays.
                    Err((peer_id, false)) => {
                        this.report_peer(peer_id, ReputationChangeKind::BadTransactions)
                    }
                }
            }
            this.import_verified_blob_transactions(verified);
        }
        // Bodies that had no room in the cell fetcher are fetched again once they have.
        for (peer_id, tx) in this.blob_fetcher.poll_refetches(cx) {
            this.transaction_fetcher.on_announcement(peer_id, [tx]);
        }
        // Remember whether response polling stopped at capacity so imports completing below
        // can trigger another poll even if the waiting response has not registered a waker yet.
        let fetcher_paused_at_capacity = !this.has_capacity_for_pending_pool_imports();

        // Advance admitted batches and free capacity for more responses.
        let maybe_more_pool_imports = metered_poll_nested_stream_with_budget!(
            poll_durations.acc_pending_imports,
            "net::tx",
            "Batched pool imports stream",
            DEFAULT_BUDGET_TRY_DRAIN_PENDING_POOL_IMPORTS,
            this.pool_imports.poll_next_unpin(cx),
            |batch_results| this.on_batch_import_result(batch_results)
        );

        // Pooled samples fetch the custody columns they lack, as EIP-8070 requires. Polled after
        // imports, so a sample imported now is checked without waiting for another wake.
        this.poll_custody_backfill(cx);

        // Advances new __pending__ transactions, transactions that were successfully inserted into
        // pending set in pool (are valid), and propagates them (inform peers which
        // transactions we have seen).
        //
        // This is polled after pool imports so transactions that became pending in this poll
        // iteration are propagated immediately, instead of waiting for the task to be woken
        // again.
        //
        // We try to drain this to batch the transactions in a single message.
        //
        // We don't expect this buffer to be large, since only pending transactions are
        // emitted here.
        let mut new_txs = Vec::new();
        let mut maybe_more_pending_txns = match this.pending_transactions.poll_recv_many(
            cx,
            &mut new_txs,
            SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE,
        ) {
            Poll::Ready(count) => {
                if count == SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE {
                    // we filled the entire buffer capacity and need to try again on the next poll
                    // immediately
                    true
                } else {
                    // try once more, because mostlikely the channel is now empty and the waker is
                    // registered if this is pending, if we filled additional hashes, we poll again
                    // on the next iteration
                    let limit =
                        SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE -
                            new_txs.len();
                    this.pending_transactions.poll_recv_many(cx, &mut new_txs, limit).is_ready()
                }
            }
            Poll::Pending => false,
        };
        if !new_txs.is_empty() {
            // A previous nonce added outside this manager, e.g. over RPC, lets a blob transaction
            // waiting for it through too. Its import needs another poll to register its waker.
            let imports = this.pool_imports.len();
            for hash in &new_txs {
                this.import_next_nonce_gapped(*hash, None);
            }
            maybe_more_pending_txns |= this.pool_imports.len() > imports;
            this.on_new_pending_transactions(new_txs);
        }

        // Dispatch only below the soft import limit. Each request is capped independently;
        // outstanding requests do not reserve capacity against other peers.
        duration_metered_exec!(
            {
                // Peers whose session channel was full are retried on the next poll, which any
                // other event triggers.
                let budget = this.remaining_pool_import_capacity();
                if budget > 0 && this.transaction_fetcher.dispatch(&this.peers, budget) > 0 {
                    // poll the fetcher again so the new inflight requests register their wakers
                    maybe_more_tx_fetch_events = true;
                }
            },
            poll_durations.acc_pending_fetch
        );

        // Advance commands (propagate/fetch/serve txns).
        let maybe_more_commands = metered_poll_nested_stream_with_budget!(
            poll_durations.acc_cmds,
            "net::tx",
            "Commands channel",
            DEFAULT_BUDGET_TRY_DRAIN_STREAM,
            this.command_rx.poll_next_unpin(cx),
            |cmd| this.on_command(cmd)
        );

        this.transaction_fetcher.update_metrics();
        this.blob_fetcher.update_metrics();

        // Revisit the fetcher if imports freed capacity after response polling was paused.
        let resume_fetcher =
            fetcher_paused_at_capacity && this.has_capacity_for_pending_pool_imports();

        // all channels are fully drained and import futures pending
        if maybe_more_network_events ||
            maybe_more_commands ||
            maybe_more_tx_events ||
            maybe_more_tx_fetch_events ||
            maybe_more_pool_imports ||
            maybe_more_pending_txns ||
            resume_fetcher
        {
            // make sure we're woken up again
            cx.waker().wake_by_ref();
            return Poll::Pending
        }

        this.update_poll_metrics(start, poll_durations);

        Poll::Pending
    }
}

/// Represents the different modes of transaction propagation.
///
/// This enum is used to determine how transactions are propagated to peers in the network.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum PropagationMode {
    /// Default propagation mode.
    ///
    /// Transactions are only sent to peers that haven't seen them yet.
    Basic,
    /// Forced propagation mode.
    ///
    /// Transactions are sent to all peers regardless of whether they have been sent or received
    /// before.
    Forced,
}

impl PropagationMode {
    /// Returns `true` if the propagation kind is `Forced`.
    const fn is_forced(self) -> bool {
        matches!(self, Self::Forced)
    }
}

/// A transaction that's about to be propagated to multiple peers.
#[derive(Debug, Clone)]
struct PropagateTransaction {
    is_broadcastable_in_full: bool,
    /// Size advertised in eth/68 to eth/71 `NewPooledTransactionHashes` metadata and used for full
    /// broadcast soft-limit accounting.
    ///
    /// This is the network encoded transaction size. For pool-backed blob transactions, this is
    /// the pool's cached encoded length, which includes the sidecar returned by
    /// `PooledTransactions`.
    propagation_size: usize,
    /// Size advertised to eth/72 peers, which receive blob transactions without their blobs.
    propagation_size_without_blobs: Option<usize>,
    // Cells kept for every blob, or `None` if unknown, which is announced as all cells.
    cell_mask: Option<BlobCellMask>,
    transaction: LazyEncodedTransaction,
}

impl PropagateTransaction {
    /// Create a new instance from a transaction supplied directly for propagation.
    ///
    /// Direct transactions use their EIP-2718 encoded length so eth/68+ hash announcements carry
    /// the same size metadata as [`NewPooledTransactionHashes68::push`] and
    /// [`NewPooledTransactionHashes72::push`].
    fn new<T: SignedTransaction>(transaction: T) -> Self {
        let is_broadcastable_in_full = transaction.is_broadcastable_in_full();
        let propagation_size = transaction.encode_2718_len();

        Self {
            is_broadcastable_in_full,
            propagation_size,
            propagation_size_without_blobs: is_broadcastable_in_full.then_some(propagation_size),
            // Without its sidecar a blob transaction can't be served, so it's never announced.
            cell_mask: (!is_broadcastable_in_full).then(BlobCellMask::default),
            transaction: LazyEncoded::from_signed(transaction),
        }
    }

    /// Create a new instance from a pooled transaction.
    ///
    /// Pool transactions already cache the network encoded size used by txpool admission and
    /// pooled hash announcements. For blob transactions, this includes the sidecar size expected in
    /// a `PooledTransactions` response.
    fn pool_tx<P: PoolTransaction>(tx: Arc<ValidPoolTransaction<P>>) -> Self {
        let is_broadcastable_in_full = tx.transaction.consensus_ref().is_broadcastable_in_full();
        let propagation_size = tx.encoded_length();
        let propagation_size_without_blobs = tx.transaction.encoded_length_eth72();
        let cell_mask = tx.transaction.blob_cell_availability().map(BlobCellAvailability::get);
        Self {
            is_broadcastable_in_full,
            propagation_size,
            propagation_size_without_blobs,
            cell_mask,
            transaction: LazyEncoded::new(PropagatePooledTransactionEncoder::new(tx)),
        }
    }

    fn tx_hash(&self) -> &TxHash {
        self.transaction.tx_hash()
    }

    /// Returns the network encoded size used for propagation limits and hash metadata.
    const fn propagation_size(&self) -> usize {
        self.propagation_size
    }

    fn tx_type(&self) -> u8 {
        self.transaction.ty()
    }

    const fn is_broadcastable_in_full(&self) -> bool {
        self.is_broadcastable_in_full
    }

    fn shared(&self) -> LazyEncodedTransaction {
        self.transaction.clone()
    }

    /// Returns whether the transaction can be announced to a peer on `version`.
    fn can_announce_to(&self, version: EthVersion) -> bool {
        if version.is_eth72_or_newer() {
            self.propagation_size_without_blobs.is_some()
        } else {
            can_serve_blobs(self.cell_mask)
        }
    }
}

/// A pooled transaction encoder that avoids cloning into the consensus transaction for propagation.
#[derive(Debug)]
struct PropagatePooledTransactionEncoder<P: PoolTransaction> {
    transaction: Arc<ValidPoolTransaction<P>>,
}

impl<P: PoolTransaction> PropagatePooledTransactionEncoder<P> {
    const fn new(transaction: Arc<ValidPoolTransaction<P>>) -> Self {
        Self { transaction }
    }

    fn encode_uncached(&self, out: &mut dyn BufMut) {
        (*self.transaction.transaction.consensus_ref().inner()).encode(out);
    }
}

impl<P: PoolTransaction> Encodable for PropagatePooledTransactionEncoder<P> {
    fn encode(&self, out: &mut dyn BufMut) {
        self.encode_uncached(out);
    }

    fn length(&self) -> usize {
        (*self.transaction.transaction.consensus_ref().inner()).length()
    }
}

impl<P: PoolTransaction> TxHashRef for PropagatePooledTransactionEncoder<P> {
    fn tx_hash(&self) -> &TxHash {
        self.transaction.hash()
    }
}

impl<P: PoolTransaction> Typed2718 for PropagatePooledTransactionEncoder<P> {
    fn ty(&self) -> u8 {
        self.transaction.transaction.ty()
    }
}

/// Helper type to construct the appropriate message to send to the peer based on whether the peer
/// should receive them in full or as pooled
#[derive(Debug, Clone)]
enum PropagateTransactionsBuilder {
    Pooled(PooledTransactionsHashesBuilder),
    Full(FullTransactionsBuilder),
}

impl PropagateTransactionsBuilder {
    /// Create a builder for pooled transactions with capacity for the expected number of
    /// transactions.
    fn pooled(version: EthVersion, capacity: usize) -> Self {
        Self::Pooled(PooledTransactionsHashesBuilder::with_capacity(version, capacity))
    }

    /// Create a builder that sends transactions in full and records transactions that don't fit,
    /// with capacity for the expected number of transactions.
    fn full(version: EthVersion, capacity: usize) -> Self {
        Self::Full(FullTransactionsBuilder::with_capacity(version, capacity))
    }

    /// Returns true if no transactions are recorded.
    fn is_empty(&self) -> bool {
        match self {
            Self::Pooled(builder) => builder.is_empty(),
            Self::Full(builder) => builder.is_empty(),
        }
    }

    /// Consumes the type and returns the built messages that should be sent to the peer.
    fn build(self) -> PropagateTransactions {
        match self {
            Self::Pooled(pooled) => PropagateTransactions { pooled: pooled.build(), full: None },
            Self::Full(full) => full.build(),
        }
    }
}

impl PropagateTransactionsBuilder {
    /// Appends a transaction to the list.
    fn push(&mut self, transaction: &PropagateTransaction) {
        match self {
            Self::Pooled(builder) => builder.push(transaction),
            Self::Full(builder) => builder.push(transaction),
        }
    }
}

/// Represents how the transactions should be sent to a peer if any.
struct PropagateTransactions {
    /// The pooled transaction hashes to send.
    pooled: SmallVec<[NewPooledTransactionHashes; 1]>,
    /// The transactions to send in full.
    full: Option<BroadcastPoolTransactions>,
}

/// Helper type for constructing the full transaction message that enforces the
/// [`DEFAULT_SOFT_LIMIT_BYTE_SIZE_TRANSACTIONS_BROADCAST_MESSAGE`] for full transaction broadcast
/// and enforces other propagation rules for EIP-4844 and tracks those transactions that can't be
/// broadcasted in full.
#[derive(Debug, Clone)]
struct FullTransactionsBuilder {
    /// The soft limit to enforce for a single broadcast message of full transactions.
    total_size: usize,
    /// All transactions to be broadcasted.
    transactions: Vec<LazyEncodedTransaction>,
    /// Transactions that didn't fit into the broadcast message
    pooled: PooledTransactionsHashesBuilder,
}

impl FullTransactionsBuilder {
    /// Create a builder for the negotiated version of the peer's session
    fn new(version: EthVersion) -> Self {
        Self {
            total_size: 0,
            pooled: PooledTransactionsHashesBuilder::new(version),
            transactions: vec![],
        }
    }

    /// Create a builder with capacity for the expected number of full transactions.
    ///
    /// The overflow hashes builder remains lazily allocated since most transactions are expected
    /// to be broadcast in full.
    fn with_capacity(version: EthVersion, capacity: usize) -> Self {
        Self {
            total_size: 0,
            pooled: PooledTransactionsHashesBuilder::new(version),
            transactions: Vec::with_capacity(capacity),
        }
    }

    /// Returns whether or not any transactions are in the [`FullTransactionsBuilder`].
    fn is_empty(&self) -> bool {
        self.transactions.is_empty() && self.pooled.is_empty()
    }

    /// Returns the messages that should be propagated to the peer.
    fn build(self) -> PropagateTransactions {
        let pooled = self.pooled.build();
        let full =
            (!self.transactions.is_empty()).then_some(BroadcastPoolTransactions(self.transactions));
        PropagateTransactions { pooled, full }
    }

    /// Appends all transactions.
    fn extend(&mut self, txs: impl IntoIterator<Item = PropagateTransaction>) {
        for tx in txs {
            self.push(&tx)
        }
    }

    /// Append a transaction to the list of full transaction if the total message bytes size doesn't
    /// exceed the soft maximum target byte size. The limit is soft, meaning if one single
    /// transaction goes over the limit, it will be broadcasted in its own [`Transactions`]
    /// message. The same pattern is followed in filling a [`GetPooledTransactions`] request in
    /// [`TransactionFetcher::dispatch`].
    ///
    /// If the transaction is unsuitable for broadcast or would exceed the softlimit, it is appended
    /// to list of pooled transactions, (e.g. 4844 transactions).
    /// See also [`SignedTransaction::is_broadcastable_in_full`].
    fn push(&mut self, transaction: &PropagateTransaction) {
        // Do not send full 4844 transaction hashes to peers.
        //
        //  Nodes MUST NOT automatically broadcast blob transactions to their peers.
        //  Instead, those transactions are only announced using
        //  `NewPooledTransactionHashes` messages, and can then be manually requested
        //  via `GetPooledTransactions`.
        //
        // From: <https://eips.ethereum.org/EIPS/eip-4844#networking>
        if !transaction.is_broadcastable_in_full() {
            self.pooled.push(transaction);
            return
        }

        let new_size = self.total_size + transaction.propagation_size();
        if new_size > DEFAULT_SOFT_LIMIT_BYTE_SIZE_TRANSACTIONS_BROADCAST_MESSAGE &&
            self.total_size > 0
        {
            // transaction does not fit into the message
            self.pooled.push(transaction);
            return
        }

        self.total_size = new_size;
        self.transactions.push(transaction.shared());
    }
}

/// A helper type to create the pooled transactions message based on the negotiated version of the
/// session with the peer
#[derive(Debug, Clone)]
enum PooledTransactionsHashesBuilder {
    // Hashes only, for eth/66 and eth/67 peers.
    Eth66(NewPooledTransactionHashes66),
    // Hashes with types and sizes, for eth/68 to eth/71 peers.
    Eth68(NewPooledTransactionHashes68),
    // One announcement per cell mask for eth/72 and eth/73 peers, since each carries one mask.
    Eth72(SmallVec<[NewPooledTransactionHashes72; 1]>),
}

// === impl PooledTransactionsHashesBuilder ===

impl PooledTransactionsHashesBuilder {
    /// Push a transaction from the pool to the list.
    fn push_pooled<T: PoolTransaction>(&mut self, pooled_tx: Arc<ValidPoolTransaction<T>>) {
        self.push_hash(
            *pooled_tx.hash(),
            pooled_tx.transaction.ty(),
            pooled_tx.encoded_length(),
            pooled_tx.transaction.encoded_length_eth72(),
            pooled_tx.transaction.blob_cell_availability().map(BlobCellAvailability::get),
        );
    }

    /// Returns whether the announcement is empty.
    fn is_empty(&self) -> bool {
        match self {
            Self::Eth66(hashes) => hashes.is_empty(),
            Self::Eth68(hashes) => hashes.is_empty(),
            Self::Eth72(messages) => messages.iter().all(|msg| msg.is_empty()),
        }
    }

    /// Appends all hashes
    fn extend(&mut self, txs: impl IntoIterator<Item = PropagateTransaction>) {
        for tx in txs {
            self.push(&tx);
        }
    }

    fn push(&mut self, tx: &PropagateTransaction) {
        self.push_hash(
            *tx.tx_hash(),
            tx.tx_type(),
            tx.propagation_size(),
            tx.propagation_size_without_blobs,
            tx.cell_mask,
        );
    }

    // Appends a hash, skipping transactions that can't be served at the peer's version.
    fn push_hash(
        &mut self,
        hash: TxHash,
        ty: u8,
        size: usize,
        eth72_size: Option<usize>,
        cell_mask: Option<BlobCellMask>,
    ) {
        match self {
            Self::Eth66(msg) if can_serve_blobs(cell_mask) => msg.push(hash),
            Self::Eth68(msg) if can_serve_blobs(cell_mask) => {
                msg.hashes.push(hash);
                msg.sizes.push(size);
                msg.types.push(ty);
            }
            Self::Eth66(_) | Self::Eth68(_) => {}
            Self::Eth72(messages) => {
                let Some(size) = eth72_size else { return };
                // The mask only describes blob transactions, so others join any announcement.
                let cell_mask = if ty == EIP4844_TX_TYPE_ID {
                    Some(cell_mask.map_or(
                        NewPooledTransactionHashes72::ALL_CELLS_MASK,
                        BlobCellMask::to_b128,
                    ))
                } else {
                    cell_mask.map(BlobCellMask::to_b128)
                };
                let index = messages
                    .iter()
                    .position(|msg| {
                        cell_mask.is_none() ||
                            msg.cell_mask.is_none_or(|mask| Some(mask) == cell_mask)
                    })
                    .unwrap_or_else(|| {
                        messages.push(Default::default());
                        messages.len() - 1
                    });
                let msg = &mut messages[index];
                msg.hashes.push(hash);
                msg.sizes.push(size);
                msg.types.push(ty);
                msg.cell_mask = msg.cell_mask.or(cell_mask);
            }
        }
    }

    /// Create a builder for the negotiated version of the peer's session
    fn new(version: EthVersion) -> Self {
        match version {
            EthVersion::Eth66 | EthVersion::Eth67 => Self::Eth66(Default::default()),
            EthVersion::Eth68 | EthVersion::Eth69 | EthVersion::Eth70 | EthVersion::Eth71 => {
                Self::Eth68(Default::default())
            }
            EthVersion::Eth72 | EthVersion::Eth73 => Self::Eth72(Default::default()),
        }
    }

    /// Create a builder for the negotiated version of the peer's session with capacity for the
    /// expected number of hashes.
    fn with_capacity(version: EthVersion, capacity: usize) -> Self {
        match version {
            EthVersion::Eth66 | EthVersion::Eth67 => {
                Self::Eth66(NewPooledTransactionHashes66::with_capacity(capacity))
            }
            EthVersion::Eth68 | EthVersion::Eth69 | EthVersion::Eth70 | EthVersion::Eth71 => {
                Self::Eth68(NewPooledTransactionHashes68::with_capacity(capacity))
            }
            EthVersion::Eth72 | EthVersion::Eth73 => {
                Self::Eth72(SmallVec::from_buf([NewPooledTransactionHashes72::with_capacity(
                    capacity,
                )]))
            }
        }
    }

    // Returns the non-empty announcements to send.
    fn build(self) -> SmallVec<[NewPooledTransactionHashes; 1]> {
        let mut messages = match self {
            Self::Eth66(mut msg) => {
                msg.shrink_to_fit();
                SmallVec::from_buf([NewPooledTransactionHashes::from(msg)])
            }
            Self::Eth68(mut msg) => {
                msg.shrink_to_fit();
                SmallVec::from_buf([msg.into()])
            }
            Self::Eth72(messages) => messages
                .into_iter()
                .map(|mut msg| {
                    msg.shrink_to_fit();
                    msg.into()
                })
                .collect(),
        };
        messages.retain(|msg| !msg.is_empty());
        messages
    }
}

/// Returns whether a transaction with `cell_mask` can be served with its blobs, as eth/66 to eth/71
/// peers need.
fn can_serve_blobs(cell_mask: Option<BlobCellMask>) -> bool {
    cell_mask.is_none_or(BlobCellMask::is_recoverable)
}

/// How we received the transactions.
#[derive(Debug)]
enum TransactionSource {
    /// Transactions were broadcast to us via [`Transactions`] message.
    Broadcast,
    /// Transactions were sent as the response to a `GetPooledTransactions` request issued by us.
    Response {
        /// Only a response from the current session can be attributed to it.
        current_session: bool,
        /// Session metadata remains available after the responding peer disconnects.
        version: EthVersion,
        client_version: Arc<str>,
    },
}

// === impl TransactionSource ===

impl TransactionSource {
    /// Whether the transaction were sent as broadcast.
    const fn is_broadcast(&self) -> bool {
        matches!(self, Self::Broadcast)
    }
}

/// Tracks a single peer in the context of [`TransactionsManager`].
#[derive(Debug)]
pub struct PeerMetadata<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Optimistically keeps track of transactions that we know the peer has seen. Optimistic, in
    /// the sense that transactions are preemptively marked as seen by peer when they are sent to
    /// the peer.
    seen_transactions: LruCache<TxHash, FbBuildHasher<32>>,
    /// A communication channel directly to the peer's session task.
    request_tx: PeerRequestSender<PeerRequest<N>>,
    /// negotiated version of the session.
    version: EthVersion,
    /// The peer's client version.
    client_version: Arc<str>,
    /// The kind of peer.
    peer_kind: PeerKind,
}

impl<N: NetworkPrimitives> PeerMetadata<N> {
    /// Returns a new instance of [`PeerMetadata`].
    pub fn new(
        request_tx: PeerRequestSender<PeerRequest<N>>,
        version: EthVersion,
        client_version: Arc<str>,
        max_transactions_seen_by_peer: u32,
        peer_kind: PeerKind,
    ) -> Self {
        Self {
            seen_transactions: LruCache::with_hasher(
                max_transactions_seen_by_peer,
                Default::default(),
            ),
            request_tx,
            version,
            client_version,
            peer_kind,
        }
    }

    /// Returns a reference to the peer's request sender channel.
    pub const fn request_tx(&self) -> &PeerRequestSender<PeerRequest<N>> {
        &self.request_tx
    }

    /// Returns a mutable reference to the seen transactions LRU cache.
    pub const fn seen_transactions_mut(&mut self) -> &mut LruCache<TxHash, FbBuildHasher<32>> {
        &mut self.seen_transactions
    }

    /// Returns the negotiated `EthVersion` of the session.
    pub const fn version(&self) -> EthVersion {
        self.version
    }

    /// Returns a reference to the peer's client version string.
    pub fn client_version(&self) -> &str {
        &self.client_version
    }

    /// Returns the peer's kind.
    pub const fn peer_kind(&self) -> PeerKind {
        self.peer_kind
    }
}

/// Commands to send to the [`TransactionsManager`]
#[derive(Debug)]
enum TransactionsCommand<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Propagate a transaction hash to the network.
    PropagateHash(B256),
    /// Propagate transaction hashes to a specific peer.
    PropagateHashesTo(Vec<B256>, PeerId),
    /// Request the list of active peer IDs from the [`TransactionsManager`].
    GetActivePeers(oneshot::Sender<HashSet<PeerId>>),
    /// Propagate a collection of full transactions to a specific peer.
    PropagateTransactionsTo(Vec<TxHash>, PeerId),
    /// Propagate a collection of hashes to all peers.
    PropagateTransactions(Vec<TxHash>),
    /// Propagate a collection of broadcastable transactions in full to all peers.
    BroadcastTransactions(Vec<PropagateTransaction>),
    /// Request transaction hashes known by specific peers from the [`TransactionsManager`].
    GetTransactionHashes { peers: Vec<PeerId>, tx: oneshot::Sender<HashMap<PeerId, B256Set>> },
    /// Requests a clone of the sender channel to the peer.
    GetPeerSender {
        peer_id: PeerId,
        peer_request_sender: oneshot::Sender<Option<PeerRequestSender<PeerRequest<N>>>>,
    },
}

/// All events related to transactions emitted by the network.
#[derive(Debug)]
pub enum NetworkTransactionEvent<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Represents the event of receiving a list of transactions from a peer.
    ///
    /// This indicates transactions that were broadcasted to us from the peer.
    IncomingTransactions {
        /// The session that broadcast these transactions.
        session: PeerRequestSender<PeerRequest<N>>,
        /// The received transactions.
        msg: Transactions<N::BroadcastedTransaction>,
    },
    /// Represents the event of receiving a list of transaction hashes from a peer.
    IncomingPooledTransactionHashes {
        /// The ID of the peer from which the transaction hashes were received.
        peer_id: PeerId,
        /// The received new pooled transaction hashes.
        msg: NewPooledTransactionHashes,
    },
    /// Represents the event of receiving a `GetPooledTransactions` request from a peer.
    GetPooledTransactions {
        /// The ID of the peer from which the request was received.
        peer_id: PeerId,
        /// The received `GetPooledTransactions` request.
        request: GetPooledTransactions,
        /// The sender for responding to the request with a result of `PooledTransactions`.
        response: oneshot::Sender<RequestResult<PooledTransactions<N::PooledTransaction>>>,
    },
    /// Represents the event of receiving a `GetTransactionsHandle` request.
    GetTransactionsHandle(oneshot::Sender<Option<TransactionsHandle<N>>>),
}

/// Tracks stats about the [`TransactionsManager`].
#[derive(Debug)]
pub struct PendingPoolImportsInfo {
    /// Number of transactions about to be inserted into the pool.
    pending_pool_imports: Arc<AtomicUsize>,
    /// Max number of transactions allowed to be imported concurrently.
    max_pending_pool_imports: usize,
    /// Encoded byte size of the transactions about to be inserted into the pool.
    pending_pool_imports_bytes: Arc<AtomicUsize>,
    /// Max encoded byte size of transactions allowed to be imported concurrently.
    max_pending_pool_imports_bytes: usize,
}

impl PendingPoolImportsInfo {
    /// Returns a new [`PendingPoolImportsInfo`].
    pub fn new(max_pending_pool_imports: usize, max_pending_pool_imports_bytes: usize) -> Self {
        Self {
            pending_pool_imports: Arc::new(AtomicUsize::default()),
            max_pending_pool_imports,
            pending_pool_imports_bytes: Arc::new(AtomicUsize::default()),
            max_pending_pool_imports_bytes,
        }
    }

    /// Returns `true` if the number of pool imports and their encoded byte size are both under
    /// the configured max.
    pub fn has_capacity(&self) -> bool {
        self.pending_pool_imports.load(Ordering::Relaxed) < self.max_pending_pool_imports &&
            self.pending_pool_imports_bytes.load(Ordering::Relaxed) <
                self.max_pending_pool_imports_bytes
    }
}

impl Default for PendingPoolImportsInfo {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_COUNT_PENDING_POOL_IMPORTS,
            DEFAULT_MAX_BYTE_SIZE_PENDING_POOL_IMPORTS,
        )
    }
}

#[derive(Debug, Default)]
struct TxManagerPollDurations {
    acc_network_events: Duration,
    acc_pending_imports: Duration,
    acc_tx_events: Duration,
    acc_imported_txns: Duration,
    acc_fetch_events: Duration,
    acc_pending_fetch: Duration,
    acc_cmds: Duration,
}

impl<N: NetworkPrimitives> InMemorySize for NetworkTransactionEvent<N> {
    // `N::BroadcastedTransaction` and `N::PooledTransaction` already implement
    // `InMemorySize` via `SignedTransaction: InMemorySize`, so no extra bound is needed.
    fn size(&self) -> usize {
        match self {
            Self::IncomingTransactions { session, msg } => {
                core::mem::size_of_val(session) +
                    msg.0
                        .iter()
                        .map(|tx| tx.size().max(core::mem::size_of::<N::BroadcastedTransaction>()))
                        .sum::<usize>()
            }
            Self::IncomingPooledTransactionHashes { peer_id, msg } => {
                core::mem::size_of_val(peer_id) + msg.size()
            }
            Self::GetPooledTransactions { peer_id, request, response } => {
                core::mem::size_of_val(peer_id) +
                    request.0.len() * core::mem::size_of::<TxHash>() +
                    core::mem::size_of_val(response)
            }
            Self::GetTransactionsHandle(_) => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        test_utils::{
            transactions::{buffer_hash_to_tx_fetcher, new_mock_session, new_tx_manager},
            Testnet,
        },
        transactions::config::RelaxedEthAnnouncementFilter,
        NetworkConfigBuilder, NetworkManager,
    };
    use alloy_consensus::{
        transaction::{Recovered, TxEip4844WithSidecar, TxEip8141WithSidecar},
        SignableTransaction, TxEip1559, TxEip4844, TxEip8141, TxLegacy,
    };
    use alloy_eips::{
        eip1559::{ETHEREUM_BLOCK_GAS_LIMIT_30M, MIN_PROTOCOL_BASE_FEE},
        eip2718::Encodable2718,
        eip2930::{AccessList, AccessListItem},
        eip4844::{Blob, BlobTransactionSidecar, Bytes48},
        eip7594::{BlobTransactionSidecarEip7594, CELLS_PER_EXT_BLOB},
    };
    use alloy_primitives::{address, hex, Address, Sealable, Signature, TxKind, B256, U256};
    use alloy_rlp::Decodable;
    use futures::{task::noop_waker_ref, FutureExt};
    use metrics::{atomics::AtomicU64, Counter};
    use reth_chainspec::MIN_TRANSACTION_GAS;
    use reth_concurrency::sync::time::Instant;
    use reth_ethereum_primitives::{PooledTransactionVariant, Transaction, TransactionSigned};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_network_api::{NetworkInfo, PeerKind};
    use reth_network_p2p::{
        error::{RequestError, RequestResult},
        sync::{NetworkSyncUpdater, SyncState},
    };
    use reth_network_types::ReputationChangeWeights;
    use reth_primitives_traits::transaction::error::InvalidTransactionError;
    use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
    use reth_storage_api::noop::NoopProvider;
    use reth_tasks::Runtime;
    use reth_transaction_pool::{
        blobstore::{BlobStore, BlobTransactionCellSidecar, InMemoryBlobStore, PooledBlobSidecar},
        error::{
            Eip4844PoolTransactionError, Eip8141PoolTransactionError, InvalidPoolTransactionError,
            PoolError,
        },
        identifier::SenderIdentifiers,
        test_utils::{
            blob_tx_without_blobs, blob_tx_without_blobs_at, blob_tx_without_blobs_with_settings,
            custom_kzg_settings, testing_pool, MockTransaction, MockTransactionFactory,
            OkValidator, TestPool, TransactionGenerator,
        },
        validate::EthTransactionValidatorBuilder,
        CoinbaseTipOrdering, EthBlobTransactionSidecar, EthPoolTransaction, EthPooledTransaction,
        Pool, TransactionOrigin, TransactionValidator, ValidPoolTransaction,
    };
    use secp256k1::SecretKey;
    use std::{
        future::poll_fn,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        str::FromStr,
    };
    use tokio::sync::mpsc::error::TryRecvError;
    use tracing::error;

    // Polls `manager` until `done` returns a value, for at most ten seconds.
    async fn poll_until<T>(
        manager: &mut TransactionsManager<EthTestPool, EthNetworkPrimitives>,
        mut done: impl FnMut(&TransactionsManager<EthTestPool, EthNetworkPrimitives>) -> Option<T>,
    ) -> T {
        let poll = async {
            loop {
                poll_fn(|cx| {
                    let _ = manager.poll_unpin(cx);
                    Poll::Ready(())
                })
                .await;
                if let Some(value) = done(manager) {
                    return value
                }
                tokio::task::yield_now().await;
            }
        };
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), poll)
            .await
            .expect("condition never held")
    }

    type EthTestPool<V = OkValidator<EthPooledTransaction>> =
        Pool<V, CoinbaseTipOrdering<EthPooledTransaction>, InMemoryBlobStore>;

    // Imports the verified blob transaction `tx` and handles the pool's result.
    async fn import_verified(tx_manager: &mut TransactionsManager<TestPool>, tx: MockTransaction) {
        tx_manager.import_verified_blob_transactions(vec![(None, tx)]);
        let results = tx_manager.pool_imports.next().await.unwrap();
        tx_manager.on_batch_import_result(results);
    }

    #[reth_concurrency::test]
    async fn invalid_cell_batches_do_not_query_a_peer() {
        let (manager_tx, mut manager_rx) = mpsc::unbounded_channel();
        let handle = TransactionsHandle::<EthNetworkPrimitives> { manager_tx };
        for (hashes, masks) in [
            (vec![], vec![]),
            (vec![B256::ZERO], vec![]),
            (vec![B256::ZERO; 2], vec![B128::ZERO, B128::repeat_byte(1)]),
        ] {
            let result = reth_concurrency::_async::time::timeout(
                Duration::from_secs(1),
                handle.get_cells_with_masks_from(PeerId::default(), hashes, masks),
            )
            .await
            .expect("invalid request should be rejected before looking up a peer");
            assert_eq!(result, Err(RequestError::InvalidRequest));
            assert!(matches!(manager_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        }
    }

    #[reth_concurrency::test]
    async fn announcement_policy_preserves_order_and_skips_pending_and_bad_imports() {
        #[derive(Debug, Clone, Default)]
        struct RecordingPolicy(Arc<parking_lot::Mutex<Vec<(u8, TxHash, usize)>>>);

        impl AnnouncementFilteringPolicy<EthNetworkPrimitives> for RecordingPolicy {
            fn decide_on_announcement(
                &self,
                tx_type: u8,
                hash: &TxHash,
                size: usize,
            ) -> AnnouncementAcceptance {
                self.0.lock().push((tx_type, *hash, size));
                match tx_type {
                    0xff => AnnouncementAcceptance::Reject { penalize_peer: true },
                    1 => AnnouncementAcceptance::Ignore,
                    _ => AnnouncementAcceptance::Accept,
                }
            }
        }

        let (mut manager, _network) = new_tx_manager().await;
        let policy = RecordingPolicy::default();
        manager.policies =
            NetworkPolicies::new(TransactionPropagationKind::default(), policy.clone());
        let peer_id = PeerId::repeat_byte(1);
        let (peer, mut rx) = new_mock_session(peer_id, EthVersion::Eth68);
        manager.peers.insert(peer_id, peer);
        let [pending, accepted, ignored, rejected, later, bad] =
            [1, 2, 3, 4, 5, 6].map(B256::repeat_byte);
        manager.transactions_by_peers.insert(pending, Default::default());
        manager.bad_imports.insert(bad, false);
        manager.on_new_pooled_transaction_hashes(
            peer_id,
            NewPooledTransactionHashes68 {
                hashes: vec![pending, accepted, accepted, ignored, rejected, later, bad],
                types: vec![0xff, 2, 0xff, 1, 0xff, 2, 0xff],
                sizes: vec![100, 200, 300, 400, 500, 600, 700],
            }
            .into(),
        );

        assert_eq!(
            *policy.0.lock(),
            [(2, accepted, 200), (1, ignored, 400), (0xff, rejected, 500), (2, later, 600)]
        );
        poll_fn(|cx| {
            let _ = manager.poll_unpin(cx);
            Poll::Ready(())
        })
        .await;
        let PeerRequest::GetPooledTransactions { request, .. } = rx.try_recv().unwrap() else {
            panic!("expected transaction request")
        };
        assert_eq!(request.0, [accepted, later]);
    }

    async fn new_eth_tx_manager<
        V: TransactionValidator<Transaction = EthPooledTransaction> + 'static,
    >(
        validator: V,
    ) -> (
        TransactionsManager<EthTestPool<V>, EthNetworkPrimitives>,
        NetworkManager<EthNetworkPrimitives>,
    ) {
        let secret_key = SecretKey::new(&mut rand::rng());
        let client = NoopProvider::default();

        let config = NetworkConfigBuilder::new(secret_key, Runtime::test())
            .listener_port(0)
            .disable_discovery()
            .build(client);

        let pool = Pool::new(
            validator,
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );

        let transactions_manager_config = config.transactions_manager_config.clone();
        let (_network_handle, network, transactions, _) = NetworkManager::new(config)
            .await
            .unwrap()
            .into_builder()
            .transactions(pool.clone(), transactions_manager_config)
            .split_with_handle();

        (transactions, network)
    }

    // Polls the manager once.
    async fn poll_once(manager: &mut TransactionsManager<EthTestPool, EthNetworkPrimitives>) {
        poll_fn(|cx| {
            let _ = manager.poll_unpin(cx);
            Poll::Ready(())
        })
        .await
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn blob_fetcher_samples_the_custody_set_on_the_network_handle() {
        let (mut manager, _network) = new_eth_tx_manager(OkValidator::default()).await;
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        NetworkInfo::cell_custody(&manager.network).set(custody);
        let (first, second) = (PeerId::repeat_byte(1), PeerId::repeat_byte(2));
        let (first_peer, mut first_rx) = new_mock_session(first, EthVersion::Eth72);
        let (second_peer, _second_rx) = new_mock_session(second, EthVersion::Eth72);
        manager.peers.insert(first, first_peer);
        manager.peers.insert(second, second_peer);
        let (tx, _) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let msg = NewPooledTransactionHashes::Eth72(NewPooledTransactionHashes72 {
            types: vec![EIP4844_TX_TYPE_ID],
            sizes: vec![tx.encoded_length()],
            hashes: vec![hash],
            cell_mask: Some(NewPooledTransactionHashes72::ALL_CELLS_MASK),
        });
        let mut cx = Context::from_waker(noop_waker_ref());

        // A transaction is fetched in full 15% of the time, which repeating the announcement
        // draws again, so 64 draws all fetching in full has a probability of about 1e-53.
        for _ in 0..64 {
            for peer in [first, second] {
                let mut announcement =
                    TransactionAnnouncement::from_message(&msg, &mut B256Set::default()).unwrap();
                manager.blob_fetcher.on_announcement(peer, &mut announcement);
            }
            assert!(manager.blob_fetcher.body(first, tx.clone()));
            assert!(manager.blob_fetcher.poll(&mut cx, &manager.peers).is_pending());
            let Ok(PeerRequest::GetCells { request, .. }) = first_rx.try_recv() else {
                panic!("expected a GetCells request")
            };
            let requested = request.cell_mask(0).unwrap();
            if requested != BlobCellMask::DATA_COLUMNS {
                // The custody columns and the sample's extra column.
                assert_eq!(requested.count(), custody.count() + 1);
                assert!(custody.is_subset_of(requested));
                return
            }
            manager.blob_fetcher.remove(&hash);
        }
        panic!("never sampled")
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn custody_expansion_fetches_the_delta_columns_of_pooled_samples() {
        let (mut manager, _network) = new_eth_tx_manager(OkValidator::default()).await;
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        NetworkInfo::cell_custody(&manager.network).set(custody);
        let mut cx = Context::from_waker(noop_waker_ref());
        // No sample is pooled yet, so this custody needs no fetch.
        let _ = manager.poll_unpin(&mut cx);
        let peer_id = PeerId::repeat_byte(1);
        let (peer, mut rx) = new_mock_session(peer_id, EthVersion::Eth72);
        manager.peers.insert(peer_id, peer);
        // Both samples have the same blobs, so their cells are the same.
        let (_, cells) = blob_tx_without_blobs(1);
        // Answers the first `count` samples of `request` with the columns asked for each.
        let reply = |request: &GetCells, count: usize| Cells {
            hashes: request.hashes[..count].to_vec(),
            cells: (0..count)
                .map(|index| cells.matching_cells(request.cell_mask(index).unwrap()).unwrap())
                .collect(),
            cell_mask: request.cell_mask.clone(),
        };
        let sample = BlobTransactionCellSidecar::new(
            cells.commitments().to_vec(),
            cells.proofs().to_vec(),
            cells.matching_cells(custody).unwrap(),
            custody,
        )
        .unwrap();
        // Pooled and stored as admission does.
        let mut both = B256Set::default();
        for nonce in 0..2 {
            let (mut tx, _) = blob_tx_without_blobs_at(1, nonce);
            let hash = *tx.hash();
            assert!(tx.set_blob_sidecar(PooledBlobSidecar::from_cells(sample.clone())));
            manager.pool.add_external_transaction(tx).await.unwrap();
            manager.pool.blob_store().insert_cells(hash, sample.clone()).unwrap();
            both.insert(hash);
        }

        // The custody gains columns, which the peer is asked for in one request for both samples.
        let gained = BlobCellMask::from_bits(0b11 << 80);
        NetworkInfo::cell_custody(&manager.network).set(custody.union(gained));
        let PeerRequest::GetCells { request, response } =
            poll_until(&mut manager, |_| rx.try_recv().ok()).await
        else {
            panic!("expected a GetCells request")
        };
        assert_eq!(B256Set::from_iter(request.hashes.clone()), both);
        assert_eq!(request.cell_mask(0).unwrap(), gained);
        // A gain while that fetch runs waits for it, so the two merges can't overwrite each other.
        let later = BlobCellMask::from_bits(0b11 << 90);
        NetworkInfo::cell_custody(&manager.network).set(custody.union(gained).union(later));
        let _ = manager.poll_unpin(&mut cx);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        // Only the first sample gets the gained columns, and the peer then drops the second.
        response.send(Ok(reply(&request, 1))).unwrap();
        let PeerRequest::GetCells { request, .. } =
            poll_until(&mut manager, |_| rx.try_recv().ok()).await
        else {
            panic!("expected a GetCells request")
        };
        let second = request.hashes[0];
        // The later gain asks each sample for its own gap, with the gained columns the second
        // sample missed, in one shared-mask request per gap as eth/72 peers need.
        let mut asked = B256Set::default();
        for _ in 0..2 {
            let PeerRequest::GetCells { request, response } =
                poll_until(&mut manager, |_| rx.try_recv().ok()).await
            else {
                panic!("expected a GetCells request")
            };
            assert!(!request.cell_mask.is_indexed());
            let [hash] = request.hashes[..] else { panic!("expected one sample per gap") };
            let lacking = if hash == second { gained.union(later) } else { later };
            assert_eq!(request.cell_mask(0).unwrap(), lacking);
            asked.insert(hash);
            response.send(Ok(reply(&request, 1))).unwrap();
        }
        assert_eq!(asked, both);
        let columns = custody.union(gained).union(later);
        for &hash in &both {
            let stored = poll_until(&mut manager, |manager| {
                let stored = manager.pool.blob_store().get_cell_sidecar(hash).unwrap()?;
                (stored.mask() == columns).then_some(stored)
            })
            .await;
            assert_eq!(stored.cells(), cells.matching_cells(columns).unwrap());
        }

        // Samples that left the pool ask for nothing.
        manager.pool.remove_transactions(both.into_iter().collect());
        let current = columns.union(BlobCellMask::ALL.first(1));
        NetworkInfo::cell_custody(&manager.network).set(current);
        let _ = manager.poll_unpin(&mut cx);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        // A sample fetched under the first custody and imported since is asked for its own gap
        // in the poll that imports it, data columns first. Other pooled samples aren't asked again.
        let (mut stale, _) = blob_tx_without_blobs_at(1, 2);
        assert!(stale.set_blob_sidecar(PooledBlobSidecar::from_cells(sample.clone())));
        manager.pool.add_external_transaction(stale).await.unwrap();
        let (mut tx, _) = blob_tx_without_blobs_at(1, 3);
        let late = *tx.hash();
        assert!(tx.set_blob_sidecar(PooledBlobSidecar::from_cells(sample.clone())));
        manager.pool.blob_store().insert_cells(late, sample).unwrap();
        manager.import_verified_blob_transactions(vec![(Some(peer_id), tx)]);
        let _ = manager.poll_unpin(&mut cx);
        let Ok(PeerRequest::GetCells { request, response }) = rx.try_recv() else {
            panic!("expected a GetCells request")
        };
        assert_eq!(request.hashes, [late]);
        assert_eq!(request.cell_mask(0).unwrap(), BlobCellMask::ALL.first(1));
        // The peer that served them is asked for the parity columns next.
        response.send(Ok(reply(&request, 1))).unwrap();
        let PeerRequest::GetCells { request, .. } =
            poll_until(&mut manager, |_| rx.try_recv().ok()).await
        else {
            panic!("expected a GetCells request")
        };
        assert_eq!(request.hashes, [late]);
        assert_eq!(request.cell_mask(0).unwrap(), gained.union(later));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn custody_expansion_asks_a_bounded_number_of_peers() {
        let (mut manager, _network) = new_eth_tx_manager(OkValidator::default()).await;
        let custody = BlobCellMask::from_bits(0b1111 << 70);
        NetworkInfo::cell_custody(&manager.network).set(custody);
        let mut cx = Context::from_waker(noop_waker_ref());
        // No sample is pooled yet, so this custody needs no fetch.
        let _ = manager.poll_unpin(&mut cx);
        let (mut tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let sample = BlobTransactionCellSidecar::new(
            cells.commitments().to_vec(),
            cells.proofs().to_vec(),
            cells.matching_cells(custody).unwrap(),
            custody,
        )
        .unwrap();
        assert!(tx.set_blob_sidecar(PooledBlobSidecar::from_cells(sample.clone())));
        manager.pool.add_external_transaction(tx).await.unwrap();
        manager.pool.blob_store().insert_cells(hash, sample).unwrap();
        // One more peer than the cap.
        let mut rxs = Vec::new();
        for _ in 0..=MAX_CUSTODY_PROVIDERS {
            let peer_id = PeerId::random();
            let (peer, rx) = new_mock_session(peer_id, EthVersion::Eth72);
            manager.peers.insert(peer_id, peer);
            rxs.push(rx);
        }

        // Each peer drops the request, which has the next one asked, up to the cap.
        NetworkInfo::cell_custody(&manager.network).set(custody.union(BlobCellMask::from_bits(1)));
        let mut asked = 0;
        poll_until(&mut manager, |manager| {
            asked += rxs.iter_mut().filter_map(|rx| rx.try_recv().ok()).count();
            manager.custody_fetches.is_empty().then_some(())
        })
        .await;
        assert_eq!(asked, MAX_CUSTODY_PROVIDERS);
    }

    #[reth_concurrency::test]
    async fn failed_cell_check_disconnects_the_cell_sender() {
        let (mut manager, mut network) = new_eth_tx_manager(OkValidator::default()).await;
        let ids = [1, 2, 3].map(PeerId::repeat_byte);
        let mut rxs = ids.map(|id| {
            let (peer, rx) = new_mock_session(id, EthVersion::Eth72);
            manager.peers.insert(id, peer);
            rx
        });
        let (tx, cells) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let mut body = tx.clone();
        let EthBlobTransactionSidecar::Present(sidecar) = body.take_blob() else {
            panic!("expected a sidecar")
        };
        let body =
            body.try_into_pooled_eip4844(Arc::new(sidecar.sidecar().clone())).unwrap().into_inner();
        let announcement = NewPooledTransactionHashes72 {
            types: vec![EIP4844_TX_TYPE_ID],
            sizes: vec![body.encode_2718_len()],
            hashes: vec![hash],
            cell_mask: Some(NewPooledTransactionHashes72::ALL_CELLS_MASK),
        };
        for id in ids {
            manager.on_new_pooled_transaction_hashes(id, announcement.clone().into());
        }
        poll_once(&mut manager).await;
        let Ok(PeerRequest::GetPooledTransactions { response, .. }) = rxs[0].try_recv() else {
            panic!("expected a body request")
        };
        response.send(Ok(PooledTransactions(vec![body.clone()]))).unwrap();
        poll_once(&mut manager).await;
        let Ok(PeerRequest::GetCells { request, response }) = rxs[0].try_recv() else {
            panic!("expected a cell request")
        };
        let mask = request.cell_mask(0).unwrap();

        // Announcing it again doesn't fetch the held body again. The check of the first peer's
        // corrupted cells then fails, so it's disconnected and the retry asks the second peer for
        // the body.
        manager.on_new_pooled_transaction_hashes(ids[0], announcement.into());
        poll_once(&mut manager).await;
        assert!(rxs[0].is_empty());
        assert!(matches!(
            network.try_recv_handle_message(),
            Ok(NetworkHandleMessage::ReputationChange(
                _,
                ReputationChangeKind::AlreadySeenTransaction
            ))
        ));
        let mut corrupted = Cells {
            hashes: vec![hash],
            cells: vec![cells.matching_cells(mask).unwrap()],
            cell_mask: mask.to_b128().into(),
        };
        corrupted.cells[0][0][31] ^= 1;
        response.send(Ok(corrupted)).unwrap();
        let response = reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            loop {
                poll_once(&mut manager).await;
                if let Ok(PeerRequest::GetPooledTransactions { response, .. }) = rxs[1].try_recv() {
                    break response
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!manager.peers.contains_key(&ids[0]));
        assert!(matches!(
            network.try_recv_handle_message(),
            Ok(NetworkHandleMessage::ReputationChange(peer, ReputationChangeKind::BadTransactions))
                if peer == ids[0]
        ));
        assert!(matches!(
            network.try_recv_handle_message(),
            Ok(NetworkHandleMessage::DisconnectSession(_, DisconnectReason::ProtocolBreach))
        ));
        // The other providers sent no cells, so they stay.
        assert!(ids[1..].iter().all(|id| manager.peers.contains_key(id)));
        response.send(Ok(PooledTransactions(vec![body]))).unwrap();
        poll_once(&mut manager).await;
        // The cells come from a provider that wasn't excluded, and the transaction is imported.
        assert!(rxs[0].is_empty());
        let Some(PeerRequest::GetCells { request, response }) =
            rxs.iter_mut().find_map(|rx| rx.try_recv().ok())
        else {
            panic!("expected a cell request")
        };
        let mask = request.cell_mask(0).unwrap();
        response
            .send(Ok(Cells {
                hashes: vec![hash],
                cells: vec![cells.matching_cells(mask).unwrap()],
                cell_mask: mask.to_b128().into(),
            }))
            .unwrap();
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            while !manager.pool.contains(&hash) {
                poll_once(&mut manager).await;
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    fn valid_eth_pool_transaction(
        transaction: EthPooledTransaction,
    ) -> Arc<ValidPoolTransaction<EthPooledTransaction>> {
        let mut ids = SenderIdentifiers::default();
        let transaction_id =
            ids.sender_id_or_create(transaction.sender()).into_transaction_id(transaction.nonce());

        Arc::new(ValidPoolTransaction {
            propagate: false,
            transaction_id,
            transaction,
            timestamp: Instant::now(),
            origin: TransactionOrigin::External,
            authority_ids: None,
        })
    }

    fn gen_eip1559_pooled_with_nonce<R: rand::RngCore>(
        tx_gen: &mut TransactionGenerator<R>,
        nonce: u64,
    ) -> EthPooledTransaction {
        EthPooledTransaction::try_from_consensus(
            tx_gen.transaction().nonce(nonce).into_eip1559().try_into_recovered().unwrap(),
        )
        .unwrap()
    }

    fn frame_transaction(with_blob: bool) -> TransactionSigned {
        TransactionSigned::Eip8141(
            TxEip8141 {
                blob_versioned_hashes: if with_blob {
                    vec![B256::repeat_byte(1)]
                } else {
                    Vec::new()
                },
                ..Default::default()
            }
            .seal_slow(),
        )
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_ignored_tx_broadcasts_while_initially_syncing() {
        reth_tracing::init_test_tracing();
        let net = Testnet::create(3).await.spawn();
        let [peer0, peer1, _] = net.peers_array();

        let listener0 = peer0.event_listener();
        peer0.add_peer(peer1);
        let secret_key = SecretKey::new(&mut rand::rng());

        let client = NoopProvider::default();
        let pool = testing_pool();
        let config = NetworkConfigBuilder::eth(secret_key, Runtime::test())
            .disable_discovery()
            .listener_port(0)
            .build(client);
        let transactions_manager_config = config.transactions_manager_config.clone();
        let (network_handle, network, mut transactions, _) = NetworkManager::new(config)
            .await
            .unwrap()
            .into_builder()
            .transactions(pool.clone(), transactions_manager_config)
            .split_with_handle();

        reth_concurrency::_async::task::spawn(network);

        // go to syncing (pipeline sync)
        network_handle.update_sync_state(SyncState::Syncing);
        assert!(NetworkInfo::is_syncing(&network_handle));
        assert!(NetworkInfo::is_initially_syncing(&network_handle));

        // wait for all initiator connections
        let mut established = listener0.take(2);
        while let Some(ev) = established.next().await {
            transactions.on_network_event(ev);
        }
        // random tx: <https://etherscan.io/getRawTx?tx=0x9448608d36e721ef403c53b00546068a6474d6cbab6816c3926de449898e7bce>
        let input = hex!(
            "02f871018302a90f808504890aef60826b6c94ddf4c5025d1a5742cf12f74eec246d4432c295e487e09c3bbcc12b2b80c080a0f21a4eacd0bf8fea9c5105c543be5a1d8c796516875710fafafdf16d16d8ee23a001280915021bb446d1973501a67f93d2b38894a514b976e7b46dc2fe54598d76"
        );
        let signed_tx = TransactionSigned::decode(&mut &input[..]).unwrap();
        transactions.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
            session: transactions.peers[peer1.peer_id()].request_tx.clone(),
            msg: Transactions(vec![signed_tx.clone()]),
        });
        poll_fn(|cx| {
            let _ = transactions.poll_unpin(cx);
            Poll::Ready(())
        })
        .await;
        assert!(pool.is_empty());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_tx_broadcasts_through_two_syncs() {
        reth_tracing::init_test_tracing();
        let net = Testnet::create(3).await.spawn();
        let [peer0, peer1, _] = net.peers_array();

        let listener0 = peer0.event_listener();
        peer0.add_peer(peer1);
        let secret_key = SecretKey::new(&mut rand::rng());

        let client = NoopProvider::default();
        let pool = testing_pool();
        let config = NetworkConfigBuilder::new(secret_key, Runtime::test())
            .disable_discovery()
            .listener_port(0)
            .build(client);
        let transactions_manager_config = config.transactions_manager_config.clone();
        let (network_handle, network, mut transactions, _) = NetworkManager::new(config)
            .await
            .unwrap()
            .into_builder()
            .transactions(pool.clone(), transactions_manager_config)
            .split_with_handle();

        reth_concurrency::_async::task::spawn(network);

        // go to syncing (pipeline sync) to idle and then to syncing (live)
        network_handle.update_sync_state(SyncState::Syncing);
        assert!(NetworkInfo::is_syncing(&network_handle));
        network_handle.update_sync_state(SyncState::Idle);
        assert!(!NetworkInfo::is_syncing(&network_handle));
        network_handle.update_sync_state(SyncState::Syncing);
        assert!(NetworkInfo::is_syncing(&network_handle));

        // wait for all initiator connections
        let mut established = listener0.take(2);
        while let Some(ev) = established.next().await {
            match ev {
                NetworkEvent::ActivePeerSession { .. } |
                NetworkEvent::Peer(PeerEvent::SessionEstablished(_)) => {
                    // to insert a new peer in transactions peerset
                    transactions.on_network_event(ev);
                }
                NetworkEvent::Peer(PeerEvent::PeerAdded(_peer_id)) => {}
                _ => {
                    error!("unexpected event {ev:?}")
                }
            }
        }
        // random tx: <https://etherscan.io/getRawTx?tx=0x9448608d36e721ef403c53b00546068a6474d6cbab6816c3926de449898e7bce>
        let input = hex!(
            "02f871018302a90f808504890aef60826b6c94ddf4c5025d1a5742cf12f74eec246d4432c295e487e09c3bbcc12b2b80c080a0f21a4eacd0bf8fea9c5105c543be5a1d8c796516875710fafafdf16d16d8ee23a001280915021bb446d1973501a67f93d2b38894a514b976e7b46dc2fe54598d76"
        );
        let signed_tx = TransactionSigned::decode(&mut &input[..]).unwrap();
        transactions.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
            session: transactions.peers[peer1.peer_id()].request_tx.clone(),
            msg: Transactions(vec![signed_tx.clone()]),
        });
        poll_fn(|cx| {
            let _ = transactions.poll_unpin(cx);
            Poll::Ready(())
        })
        .await;
        assert!(!NetworkInfo::is_initially_syncing(&network_handle));
        assert!(NetworkInfo::is_syncing(&network_handle));
        assert!(!pool.is_empty());
    }

    // Ensure that the transaction manager correctly handles the `IncomingPooledTransactionHashes`
    // event and is able to retrieve the corresponding transactions.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_handle_incoming_transactions_hashes() {
        reth_tracing::init_test_tracing();

        let secret_key = SecretKey::new(&mut rand::rng());
        let client = NoopProvider::default();

        let config = NetworkConfigBuilder::new(secret_key, Runtime::test())
            // let OS choose port
            .listener_port(0)
            .disable_discovery()
            .build(client);

        let pool = testing_pool();

        let transactions_manager_config = config.transactions_manager_config.clone();
        let (_network_handle, _network, mut tx_manager, _) = NetworkManager::new(config)
            .await
            .unwrap()
            .into_builder()
            .transactions(pool.clone(), transactions_manager_config)
            .split_with_handle();

        let peer_id_1 = PeerId::repeat_byte(1);
        let eth_version = EthVersion::Eth66;

        let txs = vec![TransactionSigned::new_unhashed(
            Transaction::Legacy(TxLegacy {
                chain_id: Some(4),
                nonce: 15u64,
                gas_price: 2200000000,
                gas_limit: 34811,
                to: TxKind::Call(address!("cf7f9e66af820a19257a2108375b180b0ec49167")),
                value: U256::from(1234u64),
                input: Default::default(),
            }),
            Signature::new(
                U256::from_str(
                    "0x35b7bfeb9ad9ece2cbafaaf8e202e706b4cfaeb233f46198f00b44d4a566a981",
                )
                .unwrap(),
                U256::from_str(
                    "0x612638fb29427ca33b9a3be2a0a561beecfe0269655be160d35e72d366a6a860",
                )
                .unwrap(),
                true,
            ),
        )];

        let txs_hashes: Vec<B256> = txs.iter().map(|tx| *tx.hash()).collect();

        let (peer_1, mut to_mock_session_rx) = new_mock_session(peer_id_1, eth_version);
        tx_manager.peers.insert(peer_id_1, peer_1);

        assert!(pool.is_empty());

        // An announcement in another version's format comes from an earlier session and is
        // dropped.
        tx_manager.on_network_tx_event(NetworkTransactionEvent::IncomingPooledTransactionHashes {
            peer_id: peer_id_1,
            msg: NewPooledTransactionHashes::Eth68(NewPooledTransactionHashes68 {
                types: vec![0],
                sizes: vec![txs[0].encode_2718_len()],
                hashes: txs_hashes.clone(),
            }),
        });
        assert_eq!(tx_manager.transaction_fetcher.num_hashes(), 0);

        tx_manager.on_network_tx_event(NetworkTransactionEvent::IncomingPooledTransactionHashes {
            peer_id: peer_id_1,
            msg: NewPooledTransactionHashes::from(NewPooledTransactionHashes66::from(
                txs_hashes.clone(),
            )),
        });

        // advance the transaction manager future to send the request
        poll_fn(|cx| {
            let _ = tx_manager.poll_unpin(cx);
            Poll::Ready(())
        })
        .await;

        // mock session of peer_1 receives request
        let req = to_mock_session_rx
            .recv()
            .await
            .expect("peer_1 session should receive request with buffered hashes");
        let PeerRequest::GetPooledTransactions { request, response } = req else { unreachable!() };
        assert_eq!(request, GetPooledTransactions::from(txs_hashes.clone()));

        let message: Vec<PooledTransactionVariant> = txs
            .into_iter()
            .map(|tx| {
                PooledTransactionVariant::try_from(tx)
                    .expect("Failed to convert MockTransaction to PooledTransaction")
            })
            .collect();

        // return the transactions corresponding to the transaction hashes.
        response
            .send(Ok(PooledTransactions(message)))
            .expect("should send peer_1 response to tx manager");

        // adance the transaction manager future
        poll_fn(|cx| {
            let _ = tx_manager.poll_unpin(cx);
            Poll::Ready(())
        })
        .await;

        // ensure that the transactions corresponding to the transaction hashes have been
        // successfully retrieved and stored in the Pool.
        assert_eq!(pool.get_all(txs_hashes.clone()).len(), txs_hashes.len());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_handle_incoming_transactions() {
        reth_tracing::init_test_tracing();
        let net = Testnet::create(3).await.spawn();
        let [peer0, peer1, _] = net.peers_array();

        let listener0 = peer0.event_listener();

        peer0.add_peer(peer1);
        let secret_key = SecretKey::new(&mut rand::rng());

        let client = NoopProvider::default();
        let pool = testing_pool();
        let config = NetworkConfigBuilder::new(secret_key, Runtime::test())
            .disable_discovery()
            .listener_port(0)
            .build(client);
        let transactions_manager_config = config.transactions_manager_config.clone();
        let (network_handle, network, mut transactions, _) = NetworkManager::new(config)
            .await
            .unwrap()
            .into_builder()
            .transactions(pool.clone(), transactions_manager_config)
            .split_with_handle();
        reth_concurrency::_async::task::spawn(network);

        network_handle.update_sync_state(SyncState::Idle);

        assert!(!NetworkInfo::is_syncing(&network_handle));

        // wait for all initiator connections
        let mut established = listener0.take(2);
        while let Some(ev) = established.next().await {
            match ev {
                NetworkEvent::ActivePeerSession { .. } |
                NetworkEvent::Peer(PeerEvent::SessionEstablished(_)) => {
                    // to insert a new peer in transactions peerset
                    transactions.on_network_event(ev);
                }
                NetworkEvent::Peer(PeerEvent::PeerAdded(_peer_id)) => {}
                ev => {
                    error!("unexpected event {ev:?}")
                }
            }
        }
        // random tx: <https://etherscan.io/getRawTx?tx=0x9448608d36e721ef403c53b00546068a6474d6cbab6816c3926de449898e7bce>
        let input = hex!(
            "02f871018302a90f808504890aef60826b6c94ddf4c5025d1a5742cf12f74eec246d4432c295e487e09c3bbcc12b2b80c080a0f21a4eacd0bf8fea9c5105c543be5a1d8c796516875710fafafdf16d16d8ee23a001280915021bb446d1973501a67f93d2b38894a514b976e7b46dc2fe54598d76"
        );
        let signed_tx = TransactionSigned::decode(&mut &input[..]).unwrap();
        transactions.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
            session: transactions.peers[peer1.peer_id()].request_tx.clone(),
            msg: Transactions(vec![signed_tx.clone()]),
        });
        assert!(transactions
            .transactions_by_peers
            .get(signed_tx.tx_hash())
            .unwrap()
            .iter()
            .any(|peer| peer.peer_id() == peer1.peer_id()));

        // advance the transaction manager future
        poll_fn(|cx| {
            let _ = transactions.poll_unpin(cx);
            Poll::Ready(())
        })
        .await;

        assert!(!pool.is_empty());
        assert!(pool.get(signed_tx.tx_hash()).is_some());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_session_closed_cleans_transaction_peer_state() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let peer_id = PeerId::repeat_byte(1);
        let fallback_peer = PeerId::repeat_byte(2);
        let (peer, _) = new_mock_session(peer_id, EthVersion::Eth66);
        let (fallback, _) = new_mock_session(fallback_peer, EthVersion::Eth66);
        let hash_shared = B256::from_slice(&[1; 32]);

        tx_manager.peers.insert(peer_id, peer);
        tx_manager.peers.insert(fallback_peer, fallback);
        buffer_hash_to_tx_fetcher(&mut tx_manager.transaction_fetcher, hash_shared, peer_id, None);
        buffer_hash_to_tx_fetcher(
            &mut tx_manager.transaction_fetcher,
            hash_shared,
            fallback_peer,
            None,
        );
        assert_eq!(
            tx_manager.transaction_fetcher.candidate_peers(&hash_shared),
            vec![peer_id, fallback_peer]
        );

        tx_manager.on_network_event(NetworkEvent::Peer(PeerEvent::SessionClosed {
            peer_id,
            reason: None,
        }));

        // peer removed from peers map and from the fetcher
        assert!(!tx_manager.peers.contains_key(&peer_id));
        assert!(tx_manager.transaction_fetcher.queued_hashes(&peer_id).is_empty());
        // fallback peer is still available for the hash
        assert_eq!(
            tx_manager.transaction_fetcher.candidate_peers(&hash_shared),
            vec![fallback_peer]
        );
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn blob_tx_turned_away_for_a_nonce_gap_follows_its_previous_nonce() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let first = MockTransaction::eip4844();
        let second = first.next();

        // The cells of the second transaction passed the check first.
        import_verified(&mut tx_manager, second.clone()).await;
        assert!(!tx_manager.pool.contains(second.hash()));

        import_verified(&mut tx_manager, first.clone()).await;
        let results = tx_manager.pool_imports.next().await.unwrap();
        tx_manager.on_batch_import_result(results);
        assert!(tx_manager.pool.contains(second.hash()));
        assert!(tx_manager.nonce_gapped_blob_txs.is_empty());
        assert!(tx_manager.importing_blob_txs.is_empty());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn blob_tx_turned_away_for_a_nonce_gap_follows_a_previous_nonce_added_elsewhere() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let first = MockTransaction::eip4844();
        let second = first.next();
        import_verified(&mut tx_manager, second.clone()).await;
        assert!(!tx_manager.nonce_gapped_blob_txs.is_empty());

        // The previous nonce arrives over RPC, not through the manager's imports.
        let pool = tx_manager.pool.clone();
        let mut pending = pool.pending_transactions_listener();
        reth_concurrency::_async::spawn(tx_manager);
        pool.add_external_transaction(first).await.unwrap();
        reth_concurrency::_async::time::timeout(Duration::from_secs(10), async {
            while pending.recv().await.unwrap() != *second.hash() {}
        })
        .await
        .unwrap();
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn blob_tx_turned_away_for_a_nonce_gap_retries_if_its_previous_nonce_arrived() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let first = MockTransaction::eip4844();
        let second = first.next();

        tx_manager.import_verified_blob_transactions(vec![(None, second.clone())]);
        let results = tx_manager.pool_imports.next().await.unwrap();
        // The previous nonce was imported before the result of the second one was handled.
        tx_manager.pool.add_external_transaction(first).await.unwrap();
        tx_manager.on_batch_import_result(results);

        let results = tx_manager.pool_imports.next().await.unwrap();
        tx_manager.on_batch_import_result(results);
        assert!(tx_manager.pool.contains(second.hash()));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn blob_tx_after_a_pooled_nonce_is_not_kept_for_a_retry() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let first = MockTransaction::eip4844();
        let second = first.next();
        tx_manager.pool.add_external_transaction(first).await.unwrap();

        tx_manager.import_verified_blob_transactions(vec![(None, second)]);
        assert!(tx_manager.importing_blob_txs.is_empty());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn blob_tx_with_a_nonce_too_low_is_not_kept_for_a_retry() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let second = MockTransaction::eip4844().next();
        tx_manager.import_verified_blob_transactions(vec![(None, second.clone())]);
        assert!(!tx_manager.importing_blob_txs.is_empty());

        // Both nonces were mined while the cells of the second transaction were checked.
        let err = PoolError::new(
            *second.hash(),
            InvalidPoolTransactionError::Consensus(InvalidTransactionError::NonceNotConsistent {
                tx: second.nonce(),
                state: second.nonce() + 1,
            }),
        );
        tx_manager.on_batch_import_result(vec![Err(err)]);
        assert!(tx_manager.importing_blob_txs.is_empty());
        assert!(tx_manager.nonce_gapped_blob_txs.is_empty());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn verified_blob_skips_a_transaction_rejected_during_cell_checks() {
        let (mut manager, _network) = new_tx_manager().await;
        let tx = MockTransaction::eip4844().next();
        let hash = *tx.hash();
        manager.bad_imports.insert(hash, false);

        manager.import_verified_blob_transactions(vec![(None, tx)]);
        assert!(manager.pool_imports.is_empty());
        assert!(!manager.transactions_by_peers.contains_key(&hash));
        assert!(!manager.importing_blob_txs.contains_key(&hash));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn blob_txs_checked_together_are_imported_in_nonce_order() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let first = MockTransaction::eip4844();
        let second = first.next();

        tx_manager.import_verified_blob_transactions(vec![(None, second.clone()), (None, first)]);
        let results = tx_manager.pool_imports.next().await.unwrap();
        assert!(results.iter().all(Result::is_ok));
        tx_manager.on_batch_import_result(results);
        // Neither a retry nor a kept copy is left behind.
        assert!(tx_manager.pool_imports.is_empty());
        assert!(tx_manager.importing_blob_txs.is_empty());
        assert!(tx_manager.pool.contains(second.hash()));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_bad_blob_sidecar_not_cached_as_bad_import() {
        let (tx, _) = blob_tx_without_blobs(1);
        let hash = *tx.hash();
        let provider = MockEthProvider::default().with_genesis_block();
        provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::MAX));
        let validator = EthTransactionValidatorBuilder::new(provider, EthEvmConfig::mainnet())
            .set_cancun(true)
            .set_osaka(true)
            .set_block_gas_limit(ETHEREUM_BLOCK_GAS_LIMIT_30M)
            .build(InMemoryBlobStore::default());
        let (mut manager, mut network) = new_eth_tx_manager(validator).await;
        manager.network.update_sync_state(SyncState::Idle);
        let [sender, alternate] = [1, 2].map(PeerId::repeat_byte);
        let sessions = [sender, alternate].map(|id| {
            let (peer, rx) = new_mock_session(id, EthVersion::Eth68);
            manager.peers.insert(id, peer);
            if id == sender {
                buffer_hash_to_tx_fetcher(&mut manager.transaction_fetcher, hash, id, None);
            }
            rx
        });
        let good = BlobTransactionSidecarEip7594::try_from_blobs(vec![Blob::default()]).unwrap();
        let mut bad = good.clone();
        bad.blobs[0][31] ^= 1;
        for (index, (mut rx, sidecar)) in sessions.into_iter().zip([bad, good]).enumerate() {
            assert_eq!(manager.transaction_fetcher.dispatch(&manager.peers, usize::MAX), 1);
            let PeerRequest::GetPooledTransactions { request, response } = rx.try_recv().unwrap()
            else {
                panic!("expected a sidecar request")
            };
            assert_eq!(request.0, [hash]);
            let body =
                tx.clone().try_into_pooled_eip4844(Arc::new(sidecar.into())).unwrap().into_inner();
            let encoded_length = body.encode_2718_len();
            response.send(Ok(PooledTransactions(vec![body]))).unwrap();
            let event = manager.transaction_fetcher.next().now_or_never().unwrap().unwrap();
            manager.on_fetch_event(event);
            assert_eq!(manager.transaction_fetcher.num_fetching_hashes(), 1);
            if index == 0 {
                // Announcements arriving while the first copy is checked must remain candidates.
                manager.on_new_pooled_transaction_hashes(
                    alternate,
                    NewPooledTransactionHashes68 {
                        hashes: vec![hash],
                        types: vec![tx.ty()],
                        sizes: vec![encoded_length],
                    }
                    .into(),
                );
                assert_eq!(manager.transaction_fetcher.candidate_peers(&hash), [sender, alternate]);
                assert_eq!(manager.transaction_fetcher.dispatch(&manager.peers, usize::MAX), 0);
            }
            let results = manager.pool_imports.next().await.unwrap();
            manager.on_batch_import_result(results);
            assert!(!manager.bad_imports.contains(&hash));
            if index == 0 {
                assert!(!manager.pool.contains(&hash));
                assert_eq!(manager.transaction_fetcher.candidate_peers(&hash), [alternate]);
            }
        }
        assert!(manager.pool.contains(&hash));
        assert_eq!(manager.transaction_fetcher.num_hashes(), 0);
        assert!(matches!(
            network.try_recv_handle_message(),
            Ok(NetworkHandleMessage::SessionReputationChange(peer, ReputationChangeKind::BadTransactions))
                if peer.peer_id == sender
        ));
        assert!(matches!(network.try_recv_handle_message(), Err(mpsc::error::TryRecvError::Empty)));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_missing_blob_sidecar_not_cached_as_bad_import() {
        let (mut tx_manager, _network) = new_tx_manager().await;
        let peer_id = PeerId::repeat_byte(1);
        let hash = B256::from_slice(&[3; 32]);

        tx_manager.network.update_sync_state(SyncState::Idle);
        let (peer, _) = new_mock_session(peer_id, EthVersion::Eth68);
        tx_manager.transactions_by_peers.insert(hash, smallvec::smallvec![peer.request_tx]);

        let err = PoolError::new(
            hash,
            InvalidPoolTransactionError::Eip4844(
                Eip4844PoolTransactionError::MissingEip4844BlobSidecar,
            ),
        );

        tx_manager.on_bad_import(err);

        assert!(!tx_manager.bad_imports.contains(&hash));
    }

    #[reth_concurrency::test]
    async fn frame_backoff_retries_only_the_frame_from_an_alternate() {
        let (mut manager, _network) = new_eth_tx_manager(OkValidator::default()).await;
        manager.network.update_sync_state(SyncState::Idle);
        let [sender, alternate] = [1, 2].map(PeerId::repeat_byte);
        let ordinary = TransactionGenerator::new(rand::rng()).transaction().into_eip1559();
        let ordinary_hash = *ordinary.tx_hash();
        let frame = frame_transaction(false);
        let hash = frame.trie_hash();
        let announcement = NewPooledTransactionHashes68::default()
            .with_transaction(&ordinary)
            .with_transaction(&frame);
        let [mut first, mut second] = [sender, alternate].map(|id| {
            let (peer, rx) = new_mock_session(id, EthVersion::Eth68);
            manager.peers.insert(id, peer);
            manager.on_new_pooled_transaction_hashes(id, announcement.clone().into());
            rx
        });
        assert_eq!(manager.transaction_fetcher.dispatch(&manager.peers, usize::MAX), 1);
        let PeerRequest::GetPooledTransactions { response, .. } = first.try_recv().unwrap() else {
            panic!("expected the initial request")
        };
        // An earlier validation failed while this request was in flight.
        manager
            .transaction_fetcher
            .frame_validation_backoff
            .insert(sender, time::Instant::now() + MAX_FRAME_VALIDATION_BACKOFF);
        response
            .send(Ok(PooledTransactions(vec![
                PooledTransactionVariant::try_from(ordinary).unwrap(),
                PooledTransactionVariant::try_from(frame).unwrap(),
            ])))
            .unwrap();
        let event = manager.transaction_fetcher.next().now_or_never().unwrap().unwrap();
        manager.on_fetch_event(event);
        assert!(manager.transactions_by_peers.contains_key(&ordinary_hash));
        assert!(!manager.transactions_by_peers.contains_key(&hash));
        assert_eq!(manager.transaction_fetcher.candidate_peers(&hash), [alternate]);
        assert_eq!(manager.transaction_fetcher.dispatch(&manager.peers, usize::MAX), 1);
        let PeerRequest::GetPooledTransactions { request, .. } = second.try_recv().unwrap() else {
            panic!("expected a retry from the alternate")
        };
        assert_eq!(request.0, [hash]);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn failed_frame_proof_targets_only_the_supplying_session() {
        let (mut manager, mut network) = new_eth_tx_manager(OkValidator::default()).await;
        let reports = Arc::new(AtomicU64::new(0));
        manager.metrics.reported_bad_transactions = Counter::from_arc(reports.clone());
        manager.network.update_sync_state(SyncState::Idle);
        let id = PeerId::repeat_byte(1);
        let (peer, _rx) = new_mock_session(id, EthVersion::Eth68);
        let session = peer.request_tx.clone();
        manager.peers.insert(id, peer);
        let tx = frame_transaction(false);
        let hash = tx.trie_hash();
        manager.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
            session: session.clone(),
            msg: Transactions(vec![tx.clone()]),
        });
        manager.on_peer_session_closed(&id);
        let (replacement, _rx) = new_mock_session(id, EthVersion::Eth68);
        manager.peers.insert(id, replacement);
        manager.on_bad_import(PoolError::new(
            hash,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::ProofFailed),
        ));
        assert!(manager.bad_imports.contains(&hash));
        assert!(matches!(network.try_recv_handle_message(),
            Ok(NetworkHandleMessage::InvalidFrame(sender))
                if sender.to_session_tx.same_channel(&session.to_session_tx)));
        let current = manager.peers[&id].request_tx.clone();
        manager.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
            session: current.clone(),
            msg: Transactions(vec![tx.clone()]),
        });
        assert!(matches!(network.try_recv_handle_message(),
            Ok(NetworkHandleMessage::InvalidFrame(sender))
                if sender.to_session_tx.same_channel(&current.to_session_tx)));
        manager.transactions_by_peers.insert(hash, smallvec::smallvec![current.clone()]);
        manager.on_bad_import(PoolError::new(
            hash,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::ChainIdMismatch),
        ));
        assert!(matches!(network.try_recv_handle_message(),
            Ok(NetworkHandleMessage::InvalidFrame(sender))
                if sender.to_session_tx.same_channel(&current.to_session_tx)));
        assert!(matches!(network.try_recv_handle_message(), Err(TryRecvError::Empty)));
        assert_eq!(reports.load(Ordering::Relaxed), 3);
        manager.bad_imports.remove(&hash);
        manager.transactions_by_peers.insert(hash, smallvec::smallvec![current.clone()]);
        manager.on_bad_import(PoolError::new(
            hash,
            InvalidPoolTransactionError::Eip8141(Eip8141PoolTransactionError::PublicMempoolPolicy(
                "sender approval failed",
            )),
        ));
        for _ in 0..100 {
            manager.transactions_by_peers.insert(hash, smallvec::smallvec![current.clone()]);
            manager.on_bad_import(PoolError::new(
                hash,
                InvalidPoolTransactionError::Eip8141(
                    Eip8141PoolTransactionError::PublicMempoolPolicy("sender approval failed"),
                ),
            ));
        }
        assert!(manager.transaction_fetcher.frame_import_throttled(&id));
        assert!(
            *manager.transaction_fetcher.frame_validation_backoff.peek(&id).unwrap() <=
                time::Instant::now() + MAX_FRAME_VALIDATION_BACKOFF
        );
        assert!(matches!(network.try_recv_handle_message(), Err(TryRecvError::Empty)));
        manager.on_peer_session_closed(&id);
        let (reconnected, _rx) = new_mock_session(id, EthVersion::Eth68);
        let session = reconnected.request_tx.clone();
        manager.peers.insert(id, reconnected);
        let pending = manager.pool_imports.len();
        manager.on_new_pooled_transaction_hashes(
            id,
            NewPooledTransactionHashes68 {
                hashes: vec![hash],
                types: vec![EIP8141_TX_TYPE_ID],
                sizes: vec![tx.encode_2718_len()],
            }
            .into(),
        );
        assert_eq!(manager.transaction_fetcher.num_hashes(), 0);
        let blob = frame_transaction(true);
        let blob_sender = blob.frame_transaction().unwrap().sender;
        manager.import_verified_blob_transactions(vec![(
            Some(id),
            EthPooledTransaction::new(Recovered::new_unchecked(blob, blob_sender), 0),
        )]);
        assert_eq!(manager.pool_imports.len(), pending + 1);
        let pending = manager.pool_imports.len();
        let ordinary = TransactionGenerator::new(rand::rng())
            .gen_eip1559_pooled()
            .clone_into_consensus()
            .into_inner();
        let ordinary_hash = *ordinary.tx_hash();
        manager.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
            session: session.clone(),
            msg: Transactions(vec![tx.clone(), ordinary]),
        });
        assert_eq!(manager.pool_imports.len(), pending + 1);
        assert!(manager.transactions_by_peers.contains_key(&ordinary_hash));
        assert!(!manager.transactions_by_peers.contains_key(&hash));
        manager
            .transaction_fetcher
            .frame_validation_backoff
            .insert(id, time::Instant::now() - Duration::from_secs(1));
        manager.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
            session,
            msg: Transactions(vec![tx]),
        });
        assert_eq!(manager.pool_imports.len(), pending + 2);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_bad_import_penalizes_only_bad_transactions() {
        let (mut manager, mut network) = new_tx_manager().await;
        manager.network.update_sync_state(SyncState::Idle);
        let peer = PeerId::repeat_byte(1);
        for (id, (error, bad)) in (1u8..).zip([
            (
                InvalidPoolTransactionError::Eip4844(Eip4844PoolTransactionError::NoEip4844Blobs),
                true,
            ),
            (Eip8141PoolTransactionError::NotActivated.into(), false),
            (Eip8141PoolTransactionError::ExceedsBlockGasLimit(101, 100).into(), false),
            (Eip8141PoolTransactionError::PublicMempoolPolicy("policy").into(), false),
            (InvalidTransactionError::GasTooLow.into(), false),
        ]) {
            let hash = B256::repeat_byte(id);
            let (session, _) = new_mock_session(peer, EthVersion::Eth68);
            manager.transactions_by_peers.insert(hash, smallvec::smallvec![session.request_tx]);
            manager.on_bad_import(PoolError::new(hash, error));
            assert_eq!(manager.bad_imports.contains(&hash), bad);
            assert!(!manager.transactions_by_peers.contains_key(&hash));
            if bad {
                assert!(matches!(
                    network.try_recv_handle_message(),
                    Ok(NetworkHandleMessage::SessionReputationChange(
                        penalized, ReputationChangeKind::BadTransactions
                    )) if penalized.peer_id == peer
                ));
            }
            assert!(matches!(network.try_recv_handle_message(), Err(TryRecvError::Empty)));
        }
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_on_get_pooled_transactions_network() {
        reth_tracing::init_test_tracing();
        let net = Testnet::create(2).await.spawn();
        let [peer0, peer1] = net.peers_array();

        let listener0 = peer0.event_listener();

        peer0.add_peer(peer1);
        let secret_key = SecretKey::new(&mut rand::rng());

        let client = NoopProvider::default();
        let pool = testing_pool();
        let config = NetworkConfigBuilder::new(secret_key, Runtime::test())
            .disable_discovery()
            .listener_port(0)
            .build(client);
        let transactions_manager_config = config.transactions_manager_config.clone();
        let (network_handle, network, mut transactions, _) = NetworkManager::new(config)
            .await
            .unwrap()
            .into_builder()
            .transactions(pool.clone(), transactions_manager_config)
            .split_with_handle();
        reth_concurrency::_async::task::spawn(network);

        network_handle.update_sync_state(SyncState::Idle);

        assert!(!NetworkInfo::is_syncing(&network_handle));

        // wait for all initiator connections
        let mut established = listener0.take(2);
        while let Some(ev) = established.next().await {
            match ev {
                NetworkEvent::ActivePeerSession { .. } |
                NetworkEvent::Peer(PeerEvent::SessionEstablished(_)) => {
                    transactions.on_network_event(ev);
                }
                NetworkEvent::Peer(PeerEvent::PeerAdded(_peer_id)) => {}
                ev => {
                    error!("unexpected event {ev:?}")
                }
            }
        }

        let tx = MockTransaction::eip1559();
        let _ = transactions
            .pool
            .add_transaction(reth_transaction_pool::TransactionOrigin::External, tx.clone())
            .await;

        let request = GetPooledTransactions(vec![*tx.get_hash()]);

        let (send, receive) =
            oneshot::channel::<RequestResult<PooledTransactions<PooledTransactionVariant>>>();

        transactions.on_network_tx_event(NetworkTransactionEvent::GetPooledTransactions {
            peer_id: *peer1.peer_id(),
            request,
            response: send,
        });

        match receive.await.unwrap() {
            Ok(PooledTransactions(transactions)) => {
                assert_eq!(transactions.len(), 1);
            }
            Err(e) => {
                panic!("error: {e:?}");
            }
        }

        // requests above the hash count soft limit are served up to the limit
        let mut hashes = vec![*tx.get_hash()];
        for _ in 0..SOFT_LIMIT_COUNT_HASHES_IN_GET_POOLED_TRANSACTIONS_REQUEST {
            let tx = MockTransaction::eip1559();
            hashes.push(*tx.get_hash());
            transactions
                .pool
                .add_transaction(reth_transaction_pool::TransactionOrigin::External, tx)
                .await
                .unwrap();
        }

        let (send, receive) =
            oneshot::channel::<RequestResult<PooledTransactions<PooledTransactionVariant>>>();
        transactions.on_network_tx_event(NetworkTransactionEvent::GetPooledTransactions {
            peer_id: *peer1.peer_id(),
            request: GetPooledTransactions(hashes.clone()),
            response: send,
        });

        let PooledTransactions(served) = receive.await.unwrap().unwrap();
        let served = served.iter().map(|tx| *tx.tx_hash()).collect::<Vec<_>>();
        assert_eq!(served, hashes[..SOFT_LIMIT_COUNT_HASHES_IN_GET_POOLED_TRANSACTIONS_REQUEST]);
    }

    // Ensure that when the remote peer only returns part of the requested transactions, the
    // replied transactions are removed from the `tx_fetcher`, while the unresponsive ones are
    // re-buffered.
    #[reth_concurrency::test]
    async fn test_partially_tx_response() {
        reth_tracing::init_test_tracing();

        let mut tx_manager = new_tx_manager().await.0;
        let tx_fetcher = &mut tx_manager.transaction_fetcher;

        let peer_id_1 = PeerId::repeat_byte(1);
        let eth_version = EthVersion::Eth66;

        let txs = vec![
            TransactionSigned::new_unhashed(
                Transaction::Legacy(TxLegacy {
                    chain_id: Some(4),
                    nonce: 15u64,
                    gas_price: 2200000000,
                    gas_limit: 34811,
                    to: TxKind::Call(address!("cf7f9e66af820a19257a2108375b180b0ec49167")),
                    value: U256::from(1234u64),
                    input: Default::default(),
                }),
                Signature::new(
                    U256::from_str(
                        "0x35b7bfeb9ad9ece2cbafaaf8e202e706b4cfaeb233f46198f00b44d4a566a981",
                    )
                    .unwrap(),
                    U256::from_str(
                        "0x612638fb29427ca33b9a3be2a0a561beecfe0269655be160d35e72d366a6a860",
                    )
                    .unwrap(),
                    true,
                ),
            ),
            TransactionSigned::new_unhashed(
                Transaction::Eip1559(TxEip1559 {
                    chain_id: 4,
                    nonce: 26u64,
                    max_priority_fee_per_gas: 1500000000,
                    max_fee_per_gas: 1500000013,
                    gas_limit: MIN_TRANSACTION_GAS,
                    to: TxKind::Call(address!("61815774383099e24810ab832a5b2a5425c154d5")),
                    value: U256::from(3000000000000000000u64),
                    input: Default::default(),
                    access_list: Default::default(),
                }),
                Signature::new(
                    U256::from_str(
                        "0x59e6b67f48fb32e7e570dfb11e042b5ad2e55e3ce3ce9cd989c7e06e07feeafd",
                    )
                    .unwrap(),
                    U256::from_str(
                        "0x016b83f4f980694ed2eee4d10667242b1f40dc406901b34125b008d334d47469",
                    )
                    .unwrap(),
                    true,
                ),
            ),
        ];

        let txs_hashes: Vec<B256> = txs.iter().map(|tx| *tx.hash()).collect();

        let (mut peer_1, mut to_mock_session_rx) = new_mock_session(peer_id_1, eth_version);
        // mark hashes as seen by peer so it can fish them out from the cache for hashes pending
        // fetch
        peer_1.seen_transactions.insert(txs_hashes[0]);
        peer_1.seen_transactions.insert(txs_hashes[1]);
        tx_manager.peers.insert(peer_id_1, peer_1);

        buffer_hash_to_tx_fetcher(tx_fetcher, txs_hashes[0], peer_id_1, None);
        buffer_hash_to_tx_fetcher(tx_fetcher, txs_hashes[1], peer_id_1, None);

        // peer_1 is idle
        assert!(tx_fetcher.is_idle(&peer_id_1));
        assert_eq!(tx_fetcher.num_inflight_requests(), 0);

        // sends requests for buffered hashes to peer_1
        assert_eq!(tx_fetcher.dispatch(&tx_manager.peers, usize::MAX), 1);

        assert_eq!(tx_fetcher.num_pending_hashes(), 0);
        // as long as request is in flight peer_1 is not idle
        assert!(!tx_fetcher.is_idle(&peer_id_1));
        assert_eq!(tx_fetcher.num_inflight_requests(), 1);

        // mock session of peer_1 receives request
        let req = to_mock_session_rx
            .recv()
            .await
            .expect("peer_1 session should receive request with buffered hashes");
        let PeerRequest::GetPooledTransactions { response, .. } = req else { unreachable!() };

        let message: Vec<PooledTransactionVariant> = txs
            .into_iter()
            .take(1)
            .map(|tx| {
                PooledTransactionVariant::try_from(tx)
                    .expect("Failed to convert MockTransaction to PooledTransaction")
            })
            .collect();
        // response partial request
        response
            .send(Ok(PooledTransactions(message)))
            .expect("should send peer_1 response to tx manager");
        let Some(FetchEvent::TransactionsFetched { peer_id, .. }) = tx_fetcher.next().await else {
            unreachable!()
        };

        // request has resolved, peer_1 is idle again
        assert!(tx_fetcher.is_idle(&peer_id));
        assert_eq!(tx_fetcher.num_inflight_requests(), 0);
        // the undelivered hash at the end of the request is retried with peer_1
        assert_eq!(tx_fetcher.num_pending_hashes(), 1);
        assert_eq!(tx_fetcher.candidate_peers(&txs_hashes[1]), vec![peer_id_1]);
    }

    /// Tests that hashes of a failed request are retried with the alternate peer that announced
    /// them, and are given up on when no peer is left to fetch them from.
    #[reth_concurrency::test]
    async fn test_failed_request_retries_on_alternate_peer() {
        reth_tracing::init_test_tracing();

        let mut tx_manager = new_tx_manager().await.0;
        let tx_fetcher = &mut tx_manager.transaction_fetcher;

        let peer_id_1 = PeerId::repeat_byte(1);
        let peer_id_2 = PeerId::repeat_byte(2);
        let eth_version = EthVersion::Eth66;
        let seen_hashes = [B256::from_slice(&[1; 32]), B256::from_slice(&[2; 32])];

        let (peer_1, mut to_mock_session_rx_1) = new_mock_session(peer_id_1, eth_version);
        let (peer_2, mut to_mock_session_rx_2) = new_mock_session(peer_id_2, eth_version);
        tx_manager.peers.insert(peer_id_1, peer_1);
        tx_manager.peers.insert(peer_id_2, peer_2);

        // both peers announce the hashes, peer_1 first
        for hash in seen_hashes {
            buffer_hash_to_tx_fetcher(tx_fetcher, hash, peer_id_1, None);
            buffer_hash_to_tx_fetcher(tx_fetcher, hash, peer_id_2, None);
        }
        assert!(tx_fetcher.is_idle(&peer_id_1));
        assert!(tx_fetcher.is_idle(&peer_id_2));

        // the hashes are requested from peer_1 only
        assert_eq!(tx_fetcher.dispatch(&tx_manager.peers, usize::MAX), 1);
        assert_eq!(tx_fetcher.num_pending_hashes(), 0);
        assert!(!tx_fetcher.is_idle(&peer_id_1));
        assert!(tx_fetcher.is_idle(&peer_id_2));

        let req = to_mock_session_rx_1
            .recv()
            .await
            .expect("peer_1 session should receive request with buffered hashes");
        let PeerRequest::GetPooledTransactions { request, response } = req else { unreachable!() };
        let GetPooledTransactions(hashes) = request;
        assert_eq!(
            hashes.into_iter().collect::<B256Set>(),
            seen_hashes.into_iter().collect::<B256Set>()
        );

        // fail request to peer_1
        response
            .send(Err(RequestError::BadResponse))
            .expect("should send peer_1 response to tx manager");
        let Some(FetchEvent::FetchError { peer_id, .. }) = tx_fetcher.next().await else {
            unreachable!()
        };
        assert_eq!(peer_id, peer_id_1);

        // request has resolved, peer_1 is idle again and the hashes are pending for peer_2 only
        assert!(tx_fetcher.is_idle(&peer_id_1));
        assert_eq!(tx_fetcher.num_inflight_requests(), 0);
        assert_eq!(tx_fetcher.num_pending_hashes(), 2);
        assert_eq!(tx_fetcher.candidate_peers(&seen_hashes[0]), vec![peer_id_2]);

        // the hashes are retried with peer_2
        assert_eq!(tx_fetcher.dispatch(&tx_manager.peers, usize::MAX), 1);
        assert_eq!(tx_fetcher.num_pending_hashes(), 0);
        let req = to_mock_session_rx_2
            .recv()
            .await
            .expect("peer_2 session should receive request with buffered hashes");
        let PeerRequest::GetPooledTransactions { response, .. } = req else { unreachable!() };

        // fail request to peer_2 as well
        response
            .send(Err(RequestError::BadResponse))
            .expect("should send peer_2 response to tx manager");
        let Some(FetchEvent::FetchError { .. }) = tx_fetcher.next().await else { unreachable!() };

        // no peer is left to fetch the hashes from, they are dropped
        assert_eq!(tx_fetcher.num_hashes(), 0);
        assert_eq!(tx_fetcher.num_inflight_requests(), 0);
    }

    #[test]
    fn test_direct_propagation_transaction_uses_2718_size() {
        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let tx = tx_gen.gen_eip1559();
        let expected_size = tx.encode_2718_len();

        let tx = PropagateTransaction::new(tx);

        assert_eq!(tx.propagation_size(), expected_size);
    }

    #[reth_concurrency::test]
    fn test_blob_transactions_are_announced_with_their_cells() {
        let sidecar = BlobTransactionSidecarEip7594::new(
            vec![Blob::repeat_byte(1)],
            vec![Bytes48::repeat_byte(2)],
            vec![Bytes48::repeat_byte(3); CELLS_PER_EXT_BLOB],
        );
        let blob_tx = |nonce, mask, frame| {
            let tx = if frame {
                PooledTransactionVariant::from(TxEip8141WithSidecar::new(
                    TxEip8141 {
                        nonce,
                        frames: vec![Default::default()],
                        blob_versioned_hashes: sidecar.versioned_hashes().collect(),
                        ..Default::default()
                    },
                    sidecar.clone(),
                ))
            } else {
                PooledTransactionVariant::Eip4844(
                    TxEip4844WithSidecar {
                        tx: TxEip4844 {
                            nonce,
                            blob_versioned_hashes: vec![B256::ZERO],
                            ..Default::default()
                        },
                        sidecar: sidecar.clone().into(),
                    }
                    .into_signed(Signature::test_signature()),
                )
            };
            let mut tx =
                EthPooledTransaction::from_pooled(Recovered::new_unchecked(tx, Address::ZERO));
            tx.blob_cell_availability = Some(BlobCellAvailability::new(mask));
            valid_eth_pool_transaction(tx)
        };
        let all = BlobCellMask::ALL;
        let custody = BlobCellMask::from_bits(0b11);
        let plain =
            valid_eth_pool_transaction(TransactionGenerator::new(rand::rng()).gen_eip1559_pooled());
        let plain_frame = valid_eth_pool_transaction(EthPooledTransaction::new(
            Recovered::new_unchecked(frame_transaction(false), Address::ZERO),
            0,
        ));
        let provider = blob_tx(0, all, false);
        let frame_provider = blob_tx(1, all, true);
        let sampler = blob_tx(2, custody, true);

        // An eth/72 announcement has one mask for its blob transactions, so each mask gets its own
        // announcement, while other transactions join the first one.
        for push in [true, false] {
            let mut builder = PooledTransactionsHashesBuilder::new(EthVersion::Eth72);
            for tx in [&sampler, &plain, &plain_frame, &provider, &frame_provider] {
                if push {
                    builder.push(&PropagateTransaction::pool_tx(tx.clone()));
                } else {
                    builder.push_pooled(tx.clone());
                }
            }
            let announced: Vec<_> = builder
                .build()
                .iter()
                .map(|msg| {
                    let encoded = alloy_rlp::encode(msg.as_eth72().unwrap());
                    let msg =
                        NewPooledTransactionHashes72::decode(&mut encoded.as_slice()).unwrap();
                    (msg.hashes, msg.cell_mask)
                })
                .collect();
            assert_eq!(
                announced,
                [
                    (
                        vec![*sampler.hash(), *plain.hash(), *plain_frame.hash()],
                        Some(custody.to_b128()),
                    ),
                    (
                        vec![*provider.hash(), *frame_provider.hash()],
                        Some(NewPooledTransactionHashes72::ALL_CELLS_MASK),
                    ),
                ]
            );
        }

        // Older peers need the blobs, which the sampler can't rebuild.
        let sampler = PropagateTransaction::pool_tx(sampler);
        assert!(sampler.can_announce_to(EthVersion::Eth72));
        assert!(!sampler.can_announce_to(EthVersion::Eth71));
        let mut builder = PooledTransactionsHashesBuilder::new(EthVersion::Eth68);
        builder.push(&PropagateTransaction::pool_tx(provider.clone()));
        builder.push(&sampler);
        let [NewPooledTransactionHashes::Eth68(msg)] = &builder.build()[..] else {
            panic!("expected one eth/68 announcement")
        };
        assert_eq!(msg.hashes, vec![*provider.hash()]);
    }

    #[reth_concurrency::test]
    fn test_blob_transaction_announced_size_matches_served_body() {
        let sidecar = BlobTransactionSidecarEip7594::new(
            vec![Blob::repeat_byte(1); 2],
            vec![Bytes48::repeat_byte(2); 2],
            vec![Bytes48::repeat_byte(3); 2 * CELLS_PER_EXT_BLOB],
        );
        let full = PooledTransactionVariant::Eip4844(
            TxEip4844WithSidecar {
                tx: TxEip4844 { blob_versioned_hashes: vec![B256::ZERO; 2], ..Default::default() },
                sidecar: sidecar.into(),
            }
            .into_signed(Signature::test_signature()),
        );
        let mut without_blobs = full.clone();
        without_blobs.clear_eip7594_blobs();
        let pool_tx = valid_eth_pool_transaction(EthPooledTransaction::from_pooled(
            Recovered::new_unchecked(full.clone(), Address::ZERO),
        ));
        let tx = PropagateTransaction::pool_tx(pool_tx.clone());

        // eth/72 peers are served blob transactions without their blobs, both in gossip and in the
        // announcement sent when a session is established.
        for (version, served) in [
            (EthVersion::Eth71, &full),
            (EthVersion::Eth72, &without_blobs),
            (EthVersion::Eth73, &without_blobs),
        ] {
            let mut builder = PooledTransactionsHashesBuilder::new(version);
            builder.push(&tx);
            builder.push_pooled(pool_tx.clone());
            let sizes = match &builder.build()[..] {
                [NewPooledTransactionHashes::Eth68(msg)] => msg.sizes.clone(),
                [NewPooledTransactionHashes::Eth72(msg)] => {
                    assert_eq!(msg.cell_mask, Some(NewPooledTransactionHashes72::ALL_CELLS_MASK));
                    msg.sizes.clone()
                }
                msgs => panic!("unexpected announcements {msgs:?}"),
            };
            assert_eq!(sizes, vec![served.encode_2718_len(); 2]);
        }
    }

    #[reth_concurrency::test]
    fn test_transaction_builder_empty() {
        let mut builder = PropagateTransactionsBuilder::pooled(EthVersion::Eth68, 0);
        assert!(builder.is_empty());

        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let tx =
            PropagateTransaction::pool_tx(valid_eth_pool_transaction(tx_gen.gen_eip1559_pooled()));
        builder.push(&tx);
        assert!(!builder.is_empty());

        let txs = builder.build();
        assert!(txs.full.is_none());
        let [txs] = &txs.pooled[..] else { panic!("expected one announcement") };
        assert_eq!(txs.len(), 1);
    }

    #[reth_concurrency::test]
    fn test_pooled_propagation_transaction_encoder_length_matches_network_encoding() {
        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let tx = valid_eth_pool_transaction(tx_gen.gen_eip1559_pooled());
        let pooled = PropagatePooledTransactionEncoder::new(tx);

        let mut pooled_encoded = Vec::new();
        pooled.encode(&mut pooled_encoded);
        assert_eq!(pooled.length(), pooled_encoded.len());

        let broadcast = BroadcastPoolTransactions(vec![LazyEncoded::new(pooled)]);
        let mut first_encoded = Vec::new();
        broadcast.encode(&mut first_encoded);
        let mut second_encoded = Vec::new();
        broadcast.encode(&mut second_encoded);
        assert_eq!(first_encoded, second_encoded);

        let mut encoded = first_encoded.as_slice();
        let decoded = Transactions::<TransactionSigned>::decode(&mut encoded).unwrap();
        assert_eq!(decoded.len(), 1);
        assert!(encoded.is_empty());
    }

    #[reth_concurrency::test]
    fn test_transaction_builder_large() {
        let mut builder = PropagateTransactionsBuilder::full(EthVersion::Eth68, 0);
        assert!(builder.is_empty());

        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let mut tx = tx_gen.gen_eip1559_pooled();
        // create a transaction that still fits
        tx.encoded_length = DEFAULT_SOFT_LIMIT_BYTE_SIZE_TRANSACTIONS_BROADCAST_MESSAGE + 1;
        let tx = PropagateTransaction::pool_tx(valid_eth_pool_transaction(tx));
        builder.push(&tx);
        assert!(!builder.is_empty());

        let txs = builder.clone().build();
        assert!(txs.pooled.is_empty());
        let txs = txs.full.unwrap();
        assert_eq!(txs.len(), 1);

        builder.push(&tx);

        let txs = builder.clone().build();
        let [pooled] = &txs.pooled[..] else { panic!("expected one announcement") };
        assert_eq!(pooled.len(), 1);
        let txs = txs.full.unwrap();
        assert_eq!(txs.len(), 1);
    }

    #[reth_concurrency::test]
    fn frame_blob_transactions_use_hash_only_propagation() {
        let sidecar = BlobTransactionSidecarEip7594::new(
            vec![Blob::repeat_byte(1)],
            vec![Bytes48::repeat_byte(2)],
            vec![Bytes48::repeat_byte(3); CELLS_PER_EXT_BLOB],
        );
        for with_blob in [false, true] {
            let frame = TxEip8141 {
                blob_versioned_hashes: if with_blob {
                    sidecar.versioned_hashes().collect()
                } else {
                    Vec::new()
                },
                ..Default::default()
            };
            let transaction = TransactionSigned::Eip8141(frame.clone().seal_slow());
            let hash = transaction.trie_hash();
            assert_ne!(hash, *transaction.tx_hash());
            let pooled = if with_blob {
                EthPooledTransaction::from_pooled(Recovered::new_unchecked(
                    PooledTransactionVariant::from(TxEip8141WithSidecar::new(
                        frame,
                        sidecar.clone(),
                    )),
                    Address::ZERO,
                ))
            } else {
                EthPooledTransaction::new(
                    transaction.clone().with_signer(Address::ZERO),
                    transaction.encode_2718_len(),
                )
            };
            for (transaction, has_sidecar) in [
                (PropagateTransaction::new(transaction), false),
                (PropagateTransaction::pool_tx(valid_eth_pool_transaction(pooled)), true),
            ] {
                assert_eq!(transaction.tx_hash(), &hash);
                let mut builder = PropagateTransactionsBuilder::full(EthVersion::Eth68, 1);
                builder.push(&transaction);
                let messages = builder.build();
                if with_blob {
                    assert!(messages.full.is_none());
                    if has_sidecar {
                        let [announcement] = &messages.pooled[..] else {
                            panic!("expected one pooled announcement")
                        };
                        assert_eq!(announcement.hashes().as_slice(), &[hash]);
                    } else {
                        assert!(messages.pooled.is_empty());
                    }
                } else {
                    assert!(messages.pooled.is_empty());
                    let full = messages.full.unwrap();
                    assert_eq!(full.0.len(), 1);
                    assert_eq!(full.0[0].tx_hash(), &hash);
                }
            }
        }
    }

    #[reth_concurrency::test]
    async fn full_blob_frame_broadcast_penalizes_peer_and_preserves_blobless_frame() {
        let (mut manager, network) = new_eth_tx_manager(OkValidator::default()).await;
        let handle = network.handle().clone();
        let peer_id = PeerId::repeat_byte(1);
        let (peer, _session_rx) = new_mock_session(peer_id, EthVersion::Eth68);
        manager.peers.insert(peer_id, peer);
        handle.update_sync_state(SyncState::Idle);
        handle.set_network_hibernate();
        handle.add_peer_kind(
            peer_id,
            Some(PeerKind::Basic),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            None,
        );
        let task = reth_concurrency::_async::task::spawn(network);
        let blobless = frame_transaction(false);
        let blob = frame_transaction(true);
        let blobless_hash = blobless.trie_hash();
        let blob_hash = blob.trie_hash();
        let reputation = reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            assert_eq!(handle.reputation_by_id(peer_id).await.unwrap(), Some(0));
            manager.on_network_tx_event(NetworkTransactionEvent::IncomingTransactions {
                session: manager.peers[&peer_id].request_tx.clone(),
                msg: Transactions(vec![blobless, blob]),
            });
            handle.reputation_by_id(peer_id).await.unwrap()
        })
        .await
        .unwrap();
        task.abort();

        assert_eq!(reputation, Some(ReputationChangeWeights::default().bad_transactions));
        assert!(manager.transactions_by_peers.contains_key(&blobless_hash));
        assert!(!manager.transactions_by_peers.contains_key(&blob_hash));
        assert!(!manager.bad_imports.contains(&blob_hash));
    }

    #[reth_concurrency::test]
    fn test_transaction_builder_eip4844() {
        let mut builder = PropagateTransactionsBuilder::full(EthVersion::Eth68, 0);
        assert!(builder.is_empty());

        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let tx =
            PropagateTransaction::pool_tx(valid_eth_pool_transaction(tx_gen.gen_eip4844_pooled()));
        builder.push(&tx);
        assert!(!builder.is_empty());

        let txs = builder.clone().build();
        assert!(txs.full.is_none());
        let [txs] = &txs.pooled[..] else { panic!("expected one announcement") };
        assert_eq!(txs.len(), 1);

        let tx =
            PropagateTransaction::pool_tx(valid_eth_pool_transaction(tx_gen.gen_eip1559_pooled()));
        builder.push(&tx);

        let txs = builder.clone().build();
        let [pooled] = &txs.pooled[..] else { panic!("expected one announcement") };
        assert_eq!(pooled.len(), 1);
        let txs = txs.full.unwrap();
        assert_eq!(txs.len(), 1);
    }

    #[reth_concurrency::test]
    async fn test_propagate_full() {
        reth_tracing::init_test_tracing();

        let (mut tx_manager, network) = new_eth_tx_manager(OkValidator::default()).await;
        let peer_id = PeerId::random();

        // ensure not syncing
        network.handle().update_sync_state(SyncState::Idle);

        // mock a peer
        let (tx, _rx) = mpsc::channel::<PeerRequest>(1);

        let session_info = SessionInfo {
            peer_id,
            remote_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            client_version: Arc::from(""),
            capabilities: Arc::new(vec![].into()),
            status: Arc::new(Default::default()),
            version: EthVersion::Eth68,
            peer_kind: PeerKind::Basic,
        };
        let messages: PeerRequestSender<PeerRequest> = PeerRequestSender::new(peer_id, tx);
        tx_manager
            .on_network_event(NetworkEvent::ActivePeerSession { info: session_info, messages });
        let mut propagate = vec![];
        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let eip1559_tx = valid_eth_pool_transaction(tx_gen.gen_eip1559_pooled());
        propagate.push(eip1559_tx.clone());
        let eip4844_tx = valid_eth_pool_transaction(tx_gen.gen_eip4844_pooled());
        propagate.push(eip4844_tx.clone());

        let propagated = tx_manager.propagate_transactions(
            propagate.clone().into_iter().map(PropagateTransaction::pool_tx).collect(),
            PropagationMode::Basic,
        );
        assert_eq!(propagated.len(), 2);
        let prop_txs = propagated.get(eip1559_tx.transaction.hash()).unwrap();
        assert_eq!(prop_txs.len(), 1);
        assert!(prop_txs[0].is_full());

        let prop_txs = propagated.get(eip4844_tx.transaction.hash()).unwrap();
        assert_eq!(prop_txs.len(), 1);
        assert!(prop_txs[0].is_hash());

        let peer = tx_manager.peers.get(&peer_id).unwrap();
        assert!(peer.seen_transactions.contains(eip1559_tx.transaction.hash()));
        assert!(peer.seen_transactions.contains(eip1559_tx.transaction.hash()));
        peer.seen_transactions.contains(eip4844_tx.transaction.hash());

        // propagate again
        let propagated = tx_manager.propagate_transactions(
            propagate.into_iter().map(PropagateTransaction::pool_tx).collect(),
            PropagationMode::Basic,
        );
        assert!(propagated.is_empty());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(flavor = "multi_thread"))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(flavor = "multi_thread"))]
    async fn broadcast_announces_blob_transactions_from_the_pool() {
        let sidecar = BlobTransactionSidecarEip7594::new(
            vec![Blob::default()],
            vec![Bytes48::ZERO],
            vec![Bytes48::ZERO; CELLS_PER_EXT_BLOB],
        );
        let tx = TxEip4844 {
            max_fee_per_gas: MIN_PROTOCOL_BASE_FEE.into(),
            gas_limit: MIN_TRANSACTION_GAS,
            blob_versioned_hashes: sidecar.versioned_hashes().collect(),
            ..Default::default()
        };
        let tx = TxEip4844WithSidecar { tx, sidecar: sidecar.into() }
            .into_signed(Signature::test_signature());
        let pooled = EthPooledTransaction::from_pooled(Recovered::new_unchecked(
            PooledTransactionVariant::Eip4844(tx),
            Address::ZERO,
        ));
        let unpooled = TransactionGenerator::new(rand::rng()).gen_eip4844_pooled();
        for propagate in [true, false] {
            let validator = OkValidator::default().set_propagate_transactions(propagate);
            let (mut tx_manager, network) = new_eth_tx_manager(validator).await;
            network.handle().update_sync_state(SyncState::Idle);
            let peer_id = PeerId::random();
            let (peer, _rx) = new_mock_session(peer_id, EthVersion::Eth72);
            tx_manager.peers.insert(peer_id, peer);
            tx_manager.pool.add_external_transaction(pooled.clone()).await.unwrap();
            tx_manager
                .pool
                .blob_store()
                .insert(*pooled.hash(), pooled.blob_sidecar().unwrap().clone())
                .unwrap();

            let txs = [&pooled, &unpooled]
                .map(|tx| PropagateTransaction::new(tx.clone_into_consensus().into_inner()));
            assert!(!txs[0].can_announce_to(EthVersion::Eth72));
            tx_manager.on_command(TransactionsCommand::BroadcastTransactions(txs.into()));
            let seen = &tx_manager.peers[&peer_id].seen_transactions;
            assert_eq!(seen.contains(pooled.hash()), propagate);
            assert!(!seen.contains(unpooled.hash()));

            let (response, mut received) = oneshot::channel();
            tx_manager.on_get_pooled_transactions(
                peer_id,
                GetPooledTransactions(vec![*pooled.hash()]),
                response,
            );
            let served = received.try_recv().unwrap().unwrap();
            assert_eq!(served.first().map(|tx| tx.tx_hash()), propagate.then_some(pooled.hash()));
        }
    }

    #[reth_concurrency::test]
    fn test_eth72_hashes_without_a_cell_sidecar() {
        let mut tx_gen = TransactionGenerator::new(rand::rng());

        // no blob transactions: the mask stays unset and encodes as a zero mask
        let mut builder = PooledTransactionsHashesBuilder::new(EthVersion::Eth72);
        builder.push(&PropagateTransaction::pool_tx(valid_eth_pool_transaction(
            tx_gen.gen_eip1559_pooled(),
        )));
        let [msg] = &builder.build()[..] else { panic!("expected one announcement") };
        assert_eq!(msg.as_eth72().unwrap().cell_mask, None);

        // A blob transaction without a known cell sidecar cannot be served over eth/72.
        let legacy = PooledTransactionVariant::Eip4844(
            TxEip4844WithSidecar {
                tx: TxEip4844 { blob_versioned_hashes: vec![B256::ZERO], ..Default::default() },
                sidecar: BlobTransactionSidecar::new(
                    vec![Blob::default()],
                    vec![Bytes48::ZERO],
                    vec![Bytes48::ZERO],
                )
                .into(),
            }
            .into_signed(Signature::test_signature()),
        );
        for blob in [
            tx_gen.gen_eip4844_pooled(),
            EthPooledTransaction::from_pooled(Recovered::new_unchecked(legacy, Address::ZERO)),
        ] {
            let blob = valid_eth_pool_transaction(blob);
            let mut builder = PooledTransactionsHashesBuilder::new(EthVersion::Eth72);
            builder.push(&PropagateTransaction::pool_tx(blob.clone()));
            builder.push_pooled(blob);
            assert!(builder.build().is_empty());
        }
    }

    #[reth_concurrency::test]
    async fn propagation_skips_known_transactions_evicted_in_the_same_batch() {
        let (mut manager, _network) = new_tx_manager().await;
        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let [new, known] = [0, 1].map(|nonce| {
            PropagateTransaction::new(tx_gen.transaction().nonce(nonce).into_eip1559())
        });

        // With two peers the default policy sends one full transaction and one hash.
        for id in [PeerId::random(), PeerId::random()] {
            let (mut peer, _rx) = new_mock_session(id, EthVersion::Eth68);
            peer.seen_transactions = LruCache::with_hasher(1, Default::default());
            peer.seen_transactions.insert(*known.tx_hash());
            manager.peers.insert(id, peer);
        }

        let new_hash = *new.tx_hash();
        let propagated =
            manager.propagate_transactions(vec![new.clone(), known, new], PropagationMode::Basic);
        assert_eq!(propagated.len(), 1);
        let sends = propagated.get(&new_hash).unwrap();
        assert_eq!(sends.len(), 2);
        assert!(sends[0].is_full());
        assert!(sends[1].is_hash());
        for peer in manager.peers.values() {
            assert!(peer.seen_transactions.contains(&new_hash));
        }
    }

    #[reth_concurrency::test]
    async fn test_truncated_hash_announcement_not_marked_seen() {
        reth_tracing::init_test_tracing();

        let (mut tx_manager, network) = new_eth_tx_manager(OkValidator::default()).await;
        // all peers receive hash announcements only
        tx_manager.config.propagation_mode = TransactionPropagationMode::Max(0);

        // ensure not syncing
        network.handle().update_sync_state(SyncState::Idle);

        let peer_id = PeerId::random();
        let (peer, _rx) = new_mock_session(peer_id, EthVersion::Eth68);
        tx_manager.peers.insert(peer_id, peer);

        // one more transaction than fits into a single hashes broadcast message
        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let limit = SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE;
        let txs = (0..=limit)
            .map(|nonce| {
                valid_eth_pool_transaction(gen_eip1559_pooled_with_nonce(&mut tx_gen, nonce as u64))
            })
            .map(PropagateTransaction::pool_tx)
            .collect::<Vec<_>>();
        let last_sent = *txs[limit - 1].tx_hash();
        let truncated = *txs[limit].tx_hash();
        let mut forced = vec![txs[limit - 1].clone(); limit];
        forced.push(txs[limit].clone());

        let propagated = tx_manager.propagate_transactions(txs, PropagationMode::Basic);

        // the truncated hash was not sent, so it must not be tracked as seen by the peer
        assert!(propagated.get(&truncated).is_none());
        let peer = tx_manager.peers.get_mut(&peer_id).unwrap();
        assert!(!peer.seen_transactions.contains(&truncated));
        assert!(peer.seen_transactions.contains(&last_sent));

        // Repeat one known hash so the forced broadcast cannot evict the known tail from the LRU.
        peer.seen_transactions.insert(truncated);
        let propagated = tx_manager.propagate_transactions(forced, PropagationMode::Forced);
        assert_eq!(propagated.get(&last_sent).unwrap().len(), limit);
        assert!(propagated.get(&truncated).is_none());
        assert!(tx_manager.peers[&peer_id].seen_transactions.contains(&truncated));
    }

    #[reth_concurrency::test]
    async fn test_propagate_pending_txs_while_initially_syncing() {
        reth_tracing::init_test_tracing();

        let (mut tx_manager, network) = new_eth_tx_manager(OkValidator::default()).await;
        let peer_id = PeerId::random();

        // Keep the node in initial sync mode.
        network.handle().update_sync_state(SyncState::Syncing);
        assert!(NetworkInfo::is_initially_syncing(&network.handle()));

        // Add a peer so propagation has a destination.
        let (peer, _rx) = new_mock_session(peer_id, EthVersion::Eth68);
        tx_manager.peers.insert(peer_id, peer);

        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let tx = gen_eip1559_pooled_with_nonce(&mut tx_gen, 0);
        let tx_hash = *tx.hash();
        tx_manager
            .pool
            .add_transaction(reth_transaction_pool::TransactionOrigin::External, tx.clone())
            .await
            .expect("transaction should be accepted into the pool");

        tx_manager.on_new_pending_transactions(vec![tx_hash]);

        let peer = tx_manager.peers.get(&peer_id).expect("peer should exist");
        assert!(peer.seen_transactions.contains(&tx_hash));
    }

    #[reth_concurrency::test]
    async fn test_relaxed_filter_ignores_unknown_tx_types() {
        reth_tracing::init_test_tracing();

        let transactions_manager_config = TransactionsManagerConfig::default();

        let propagation_policy = TransactionPropagationKind::default();
        let announcement_policy = RelaxedEthAnnouncementFilter::default();

        let policy_bundle = NetworkPolicies::new(propagation_policy, announcement_policy);

        let pool = testing_pool();
        let secret_key = SecretKey::new(&mut rand::rng());
        let client = NoopProvider::default();

        let network_config = NetworkConfigBuilder::new(secret_key, Runtime::test())
            .listener_port(0)
            .disable_discovery()
            .build(client.clone());

        let mut network_manager = NetworkManager::new(network_config).await.unwrap();
        let (to_tx_manager_tx, from_network_rx) =
            reth_metrics::common::mpsc::memory_bounded_channel::<
                NetworkTransactionEvent<EthNetworkPrimitives>,
            >(
                crate::transactions::constants::tx_manager::DEFAULT_TX_MANAGER_CHANNEL_MEMORY_LIMIT_BYTES,
                "test_tx_channel",
            );
        network_manager.set_transactions(to_tx_manager_tx);
        let network_handle = network_manager.handle().clone();
        let network_service_handle = reth_concurrency::_async::spawn(network_manager);

        let mut tx_manager = TransactionsManager::<TestPool, EthNetworkPrimitives>::with_policy(
            network_handle.clone(),
            pool.clone(),
            from_network_rx,
            transactions_manager_config,
            policy_bundle,
        );

        let peer_id = PeerId::random();
        let eth_version = EthVersion::Eth68;
        let (mock_peer_metadata, mut mock_session_rx) = new_mock_session(peer_id, eth_version);
        tx_manager.peers.insert(peer_id, mock_peer_metadata);

        let mut tx_factory = MockTransactionFactory::default();

        let valid_known_tx = tx_factory.create_eip1559();
        let known_tx_signed: Arc<ValidPoolTransaction<MockTransaction>> = Arc::new(valid_known_tx);

        let known_tx_hash = *known_tx_signed.hash();
        let known_tx_type_byte = known_tx_signed.transaction.tx_type();
        let known_tx_size = known_tx_signed.encoded_length();

        let unknown_tx_hash = B256::random();
        let unknown_tx_type_byte = 0xff_u8;
        let unknown_tx_size = 150;

        let announcement_msg = NewPooledTransactionHashes::Eth68(NewPooledTransactionHashes68 {
            types: vec![known_tx_type_byte, unknown_tx_type_byte],
            sizes: vec![known_tx_size, unknown_tx_size],
            hashes: vec![known_tx_hash, unknown_tx_hash],
        });

        tx_manager.on_new_pooled_transaction_hashes(peer_id, announcement_msg);

        poll_fn(|cx| {
            let _ = tx_manager.poll_unpin(cx);
            Poll::Ready(())
        })
        .await;

        let mut requested_hashes_in_getpooled = B256Set::default();
        let mut unexpected_request_received = false;

        match reth_concurrency::_async::time::timeout(
            std::time::Duration::from_millis(200),
            mock_session_rx.recv(),
        )
        .await
        {
            Ok(Some(PeerRequest::GetPooledTransactions { request, response: tx_response_ch })) => {
                let GetPooledTransactions(hashes) = request;
                for hash in hashes {
                    requested_hashes_in_getpooled.insert(hash);
                }
                let _ = tx_response_ch.send(Ok(PooledTransactions(vec![])));
            }
            Ok(Some(other_request)) => {
                tracing::error!(?other_request, "Received unexpected PeerRequest type");
                unexpected_request_received = true;
            }
            Ok(None) => tracing::info!("Mock session channel closed or no request received."),
            Err(_timeout_err) => {
                tracing::info!("Timeout: No GetPooledTransactions request received.")
            }
        }

        assert!(
            requested_hashes_in_getpooled.contains(&known_tx_hash),
            "Should have requested the known EIP-1559 transaction. Requested: {requested_hashes_in_getpooled:?}"
        );
        assert!(
            !requested_hashes_in_getpooled.contains(&unknown_tx_hash),
            "Should NOT have requested the unknown transaction type. Requested: {requested_hashes_in_getpooled:?}"
        );
        assert!(
            !unexpected_request_received,
            "An unexpected P2P request was received by the mock peer."
        );

        network_service_handle.abort();
    }

    #[reth_concurrency::test]
    async fn pending_import_bytes_count_decoded_access_lists() {
        let (mut tx_manager, network) = new_eth_tx_manager(OkValidator::default()).await;
        network.handle().update_sync_state(SyncState::Idle);
        let peer_id = PeerId::random();
        let (peer, _rx) = new_mock_session(peer_id, EthVersion::Eth68);
        tx_manager.peers.insert(peer_id, peer);

        // Decoded access lists take several times their encoded size, so both transactions fit
        // the limit in encoded bytes but only one fits in memory.
        let mut tx_gen = TransactionGenerator::new(rand::rng());
        let txs = (0..2)
            .map(|nonce| {
                let tx = tx_gen
                    .transaction()
                    .nonce(nonce)
                    .access_list(AccessList(vec![AccessListItem::default(); 64]))
                    .into_eip1559();
                PooledTransactionVariant::try_from(tx).unwrap()
            })
            .collect::<Vec<_>>();
        assert!(2 * txs[0].encode_2718_len() < txs[0].size());
        tx_manager.pending_pool_imports_info.max_pending_pool_imports_bytes = txs[0].size();

        tx_manager.import_transactions(
            peer_id,
            PooledTransactions(txs.clone()),
            TransactionSource::Broadcast,
        );
        assert!(tx_manager.transactions_by_peers.contains_key(txs[0].tx_hash()));
        assert!(!tx_manager.transactions_by_peers.contains_key(txs[1].tx_hash()));
        let pending_bytes =
            tx_manager.pending_pool_imports_info.pending_pool_imports_bytes.load(Ordering::Relaxed);
        assert!(pending_bytes > 2 * txs[0].encode_2718_len());
    }

    #[test]
    fn incoming_transactions_event_size_floors_at_inline_size() {
        // A legacy transaction with a one byte signature and no payload.
        let tx =
            TransactionSigned::decode(&mut hex!("cc8080830f42408080801b0101").as_slice()).unwrap();

        let (peer, _) = new_mock_session(PeerId::random(), EthVersion::Eth68);
        let size = size_of_val(&peer.request_tx);
        let event = NetworkTransactionEvent::<EthNetworkPrimitives>::IncomingTransactions {
            session: peer.request_tx,
            msg: Transactions(vec![tx; 3]),
        };
        assert_eq!(event.size(), size + 3 * size_of::<TransactionSigned>());
    }

    #[reth_concurrency::test]
    async fn fetched_cells_are_checked_with_the_pool_kzg_settings() {
        let settings = custom_kzg_settings();
        let (mut manager, _network) =
            new_eth_tx_manager(OkValidator::default().with_kzg_settings(settings.clone())).await;
        let id = PeerId::repeat_byte(1);
        let (peer, mut rx) = new_mock_session(id, EthVersion::Eth72);
        manager.peers.insert(id, peer);
        // Its proofs only pass the pool's setup, as the second blob isn't zero.
        let (tx, cells) = blob_tx_without_blobs_with_settings(2, 0, &settings);
        let hash = *tx.hash();
        let msg = NewPooledTransactionHashes::Eth72(NewPooledTransactionHashes72 {
            types: vec![EIP4844_TX_TYPE_ID],
            sizes: vec![tx.encoded_length()],
            hashes: vec![hash],
            cell_mask: Some(NewPooledTransactionHashes72::ALL_CELLS_MASK),
        });
        let mut announcement =
            TransactionAnnouncement::from_message(&msg, &mut B256Set::default()).unwrap();
        manager.blob_fetcher.on_announcement(id, &mut announcement);
        assert!(manager.blob_fetcher.body(id, tx));
        let PeerRequest::GetCells { request, response } =
            poll_until(&mut manager, |_| rx.try_recv().ok()).await
        else {
            panic!("expected a GetCells request")
        };
        let mask = request.cell_mask(0).unwrap();
        response
            .send(Ok(Cells {
                hashes: vec![hash],
                cells: vec![cells.matching_cells(mask).unwrap()],
                cell_mask: mask.to_b128().into(),
            }))
            .unwrap();
        poll_until(&mut manager, |manager| manager.pool.contains(&hash).then_some(())).await;
    }
}
