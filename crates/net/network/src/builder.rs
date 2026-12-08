//! Builder support for configuring the entire setup.

use crate::{
    eth_requests::EthRequestHandler,
    metrics::NETWORK_POOL_TRANSACTIONS_SCOPE,
    transactions::{
        config::{
            AnnouncementFilteringPolicy, StrictEthAnnouncementFilter, TransactionPropagationKind,
        },
        policy::NetworkPolicies,
        TransactionPropagationPolicy, TransactionsManager, TransactionsManagerConfig,
    },
    NetworkHandle, NetworkManager,
};
use reth_eth_wire::{EthNetworkPrimitives, NetworkPrimitives};
use reth_metrics::common::mpsc::memory_bounded_channel;
use reth_storage_api::BalProvider;
use reth_transaction_pool::{BlobStore, TransactionPool};
use tokio::sync::mpsc;

/// We set the max channel capacity of the `EthRequestHandler` to 256
/// 256 requests with malicious 10MB body requests is 2.6GB which can be absorbed by the node.
pub(crate) const ETH_REQUEST_CHANNEL_CAPACITY: usize = 256;

/// A builder that can configure all components of the network.
#[expect(missing_debug_implementations)]
pub struct NetworkBuilder<Tx, Eth, N: NetworkPrimitives = EthNetworkPrimitives> {
    pub(crate) network: NetworkManager<N>,
    pub(crate) transactions: Tx,
    pub(crate) request_handler: Eth,
    // Blob store of the transactions manager's pool, served by `Self::request_handler`.
    pub(crate) blob_store: Option<Box<dyn BlobStore>>,
}

// === impl NetworkBuilder ===

impl<Tx, Eth, N: NetworkPrimitives> NetworkBuilder<Tx, Eth, N> {
    /// Maps the transactions component.
    pub fn map_transactions<F, NewTx>(self, f: F) -> NetworkBuilder<NewTx, Eth, N>
    where
        F: FnOnce(Tx) -> NewTx,
    {
        let Self { network, transactions, request_handler, blob_store } = self;
        NetworkBuilder { network, transactions: f(transactions), request_handler, blob_store }
    }

    /// Consumes the type and returns all fields.
    pub fn split(self) -> (NetworkManager<N>, Tx, Eth) {
        let Self { network, transactions, request_handler, .. } = self;
        (network, transactions, request_handler)
    }

    /// Returns the network manager.
    pub const fn network(&self) -> &NetworkManager<N> {
        &self.network
    }

    /// Returns the mutable network manager.
    pub const fn network_mut(&mut self) -> &mut NetworkManager<N> {
        &mut self.network
    }

    /// Returns the handle to the network.
    pub fn handle(&self) -> NetworkHandle<N> {
        self.network.handle().clone()
    }

    /// Consumes the type and returns all fields and also return a [`NetworkHandle`].
    pub fn split_with_handle(self) -> (NetworkHandle<N>, NetworkManager<N>, Tx, Eth) {
        let Self { network, transactions, request_handler, .. } = self;
        let handle = network.handle().clone();
        (handle, network, transactions, request_handler)
    }

    /// Creates a new [`EthRequestHandler`] and wires it to the network.
    ///
    /// Serves cells from the pool of [`Self::transactions`] if that was called first.
    pub fn request_handler<Client>(
        self,
        client: Client,
    ) -> NetworkBuilder<Tx, EthRequestHandler<Client, N>, N>
    where
        Client: BalProvider,
    {
        let Self { mut network, transactions, blob_store, .. } = self;
        let (tx, rx) = mpsc::channel(ETH_REQUEST_CHANNEL_CAPACITY);
        network.set_eth_request_handler(tx);
        let mut request_handler = EthRequestHandler::new(client, rx);
        if let Some(blob_store) = blob_store {
            request_handler = request_handler.with_blob_store(blob_store);
        }
        NetworkBuilder { network, request_handler, transactions, blob_store: None }
    }

    /// Creates a new [`EthRequestHandler`] with access to a blob store and wires it to the network.
    pub fn request_handler_with_blob_store<Client>(
        self,
        client: Client,
        blob_store: Box<dyn BlobStore>,
    ) -> NetworkBuilder<Tx, EthRequestHandler<Client, N>, N>
    where
        Client: BalProvider,
    {
        let NetworkBuilder { network, transactions, request_handler, .. } =
            self.request_handler(client);
        let request_handler = request_handler.with_blob_store(blob_store);
        NetworkBuilder { network, request_handler, transactions, blob_store: None }
    }

    /// Creates a new [`TransactionsManager`] and wires it to the network.
    pub fn transactions<Pool: TransactionPool>(
        self,
        pool: Pool,
        transactions_manager_config: TransactionsManagerConfig,
    ) -> NetworkBuilder<TransactionsManager<Pool, N>, Eth, N> {
        self.transactions_with_policy(
            pool,
            transactions_manager_config,
            TransactionPropagationKind::default(),
        )
    }

    /// Creates a new [`TransactionsManager`] and wires it to the network.
    ///
    /// Uses the default [`StrictEthAnnouncementFilter`] for announcement filtering.
    pub fn transactions_with_policy<Pool: TransactionPool, P: TransactionPropagationPolicy<N>>(
        self,
        pool: Pool,
        transactions_manager_config: TransactionsManagerConfig,
        propagation_policy: P,
    ) -> NetworkBuilder<TransactionsManager<Pool, N>, Eth, N> {
        self.transactions_with_policies(
            pool,
            transactions_manager_config,
            propagation_policy,
            StrictEthAnnouncementFilter::default(),
        )
    }

    /// Creates a new [`TransactionsManager`] with custom propagation and announcement policies.
    ///
    /// This allows chains with custom transaction types (like CATX) to configure
    /// the announcement filter to accept their transaction types.
    pub fn transactions_with_policies<
        Pool: TransactionPool,
        P: TransactionPropagationPolicy<N>,
        A: AnnouncementFilteringPolicy<N>,
    >(
        self,
        pool: Pool,
        transactions_manager_config: TransactionsManagerConfig,
        propagation_policy: P,
        announcement_policy: A,
    ) -> NetworkBuilder<TransactionsManager<Pool, N>, Eth, N> {
        let Self { mut network, request_handler, .. } = self;
        let (tx, rx) = memory_bounded_channel(
            transactions_manager_config.tx_channel_memory_limit_bytes,
            NETWORK_POOL_TRANSACTIONS_SCOPE,
        );
        network.set_transactions(tx);
        let handle = network.handle().clone();
        let policies = NetworkPolicies::new(propagation_policy, announcement_policy);
        let blob_store = Some(pool.blob_store());

        let transactions = TransactionsManager::with_policy(
            handle,
            pool,
            rx,
            transactions_manager_config,
            policies,
        );
        NetworkBuilder { network, request_handler, transactions, blob_store }
    }
}
