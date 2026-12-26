//! Network config support

use crate::{
    error::NetworkError,
    import::{BlockImport, ProofOfStakeBlockImport},
    transactions::TransactionsManagerConfig,
    NetworkHandle, NetworkManager,
};
use alloy_eips::BlockNumHash;
use futures::FutureExt;
use reth_chainspec::{ChainSpecProvider, EthChainSpec, Hardforks};
use reth_discv4::{Discv4Config, Discv4ConfigBuilder, NatResolver, DEFAULT_DISCOVERY_ADDRESS};
use reth_discv5::NetworkStackId;
use reth_dns_discovery::DnsDiscoveryConfig;
use reth_ecies::FrameSizeWidth;
use reth_eth_wire::{
    handshake::{EthHandshake, EthRlpxHandshake},
    EthNetworkPrimitives, HelloMessage, HelloMessageWithProtocols, NetworkPrimitives,
    UnifiedStatus, MAX_PAYLOAD_SIZE,
};
use reth_eth_wire_types::{message::MAX_MESSAGE_SIZE, EthVersion, SnapVersion};
use reth_ethereum_forks::{ForkFilter, Head};
use reth_network_peers::{mainnet_nodes, pk2id, sepolia_nodes, PeerId, TrustedPeer};
use reth_network_types::{PeersConfig, SessionsConfig};
use reth_storage_api::{
    noop::NoopProvider, BalProvider, BlockNumReader, BlockReader, StateProviderFactory,
    StateRangeProviderFactory,
};
use reth_tasks::Runtime;
use std::{collections::HashSet, net::SocketAddr, sync::Arc};

// re-export for convenience
use crate::{
    protocol::{IntoRlpxSubProtocol, RlpxSubProtocols},
    transactions::TransactionPropagationMode,
};
pub use secp256k1::SecretKey;

/// Convenience function to create a new random [`SecretKey`]
pub fn rng_secret_key() -> SecretKey {
    SecretKey::new(&mut rand::rng())
}

/// All network related initialization settings.
#[derive(Debug)]
pub struct NetworkConfig<C, N: NetworkPrimitives = EthNetworkPrimitives> {
    /// The client type that can interact with the chain.
    ///
    /// This type is used to fetch the block number after we established a session and received the
    /// [`UnifiedStatus`] block hash.
    pub client: C,
    /// The node's secret key, from which the node's identity is derived.
    pub secret_key: SecretKey,
    /// All boot nodes to start network discovery with.
    pub boot_nodes: HashSet<TrustedPeer>,
    /// How to set up discovery over DNS.
    pub dns_discovery_config: Option<DnsDiscoveryConfig>,
    /// Address to use for discovery v4.
    pub discovery_v4_addr: SocketAddr,
    /// How to set up discovery.
    pub discovery_v4_config: Option<Discv4Config>,
    /// How to set up discovery version 5.
    pub discovery_v5_config: Option<reth_discv5::Config>,
    /// Address to listen for incoming connections
    pub listener_addr: SocketAddr,
    /// How to instantiate peer manager.
    pub peers_config: PeersConfig,
    /// How to configure the [`SessionManager`](crate::session::SessionManager).
    pub sessions_config: SessionsConfig,
    /// The chain id
    pub chain_id: u64,
    /// The [`ForkFilter`] to use at launch for authenticating sessions.
    ///
    /// See also <https://github.com/ethereum/EIPs/blob/master/EIPS/eip-2124.md#stale-software-examples>
    ///
    /// For sync from block `0`, this should be the default chain [`ForkFilter`] beginning at the
    /// first hardfork, `Frontier` for mainnet.
    pub fork_filter: ForkFilter,
    /// The block importer type.
    pub block_import: Box<dyn BlockImport<N::NewBlockPayload>>,
    /// The default mode of the network.
    pub network_mode: NetworkMode,
    /// The executor to use for spawning tasks.
    pub executor: Runtime,
    /// The `Status` message to send to peers at the beginning.
    pub status: UnifiedStatus,
    /// Sets the hello message for the p2p handshake in `RLPx`
    pub hello_message: HelloMessageWithProtocols,
    /// Additional `RLPx` sub-protocols to announce and handle alongside `eth`.
    ///
    /// Does not cover `snap/2`, which is supported natively (see
    /// [`NetworkConfigBuilder::with_snap`]).
    pub extra_protocols: RlpxSubProtocols,
    /// Whether to disable transaction gossip
    pub tx_gossip_disabled: bool,
    /// How to instantiate transactions manager.
    pub transactions_manager_config: TransactionsManagerConfig,
    /// The NAT resolver for external IP
    pub nat: Option<NatResolver>,
    /// The Ethereum P2P handshake, see also:
    /// <https://github.com/ethereum/devp2p/blob/master/rlpx.md#initial-handshake>.
    /// This can be overridden to support custom handshake logic via the
    /// [`NetworkConfigBuilder`].
    pub handshake: Arc<dyn EthRlpxHandshake>,
    /// Maximum allowed ETH message size for post-handshake ETH/Snap streams.
    pub eth_max_message_size: usize,
    /// Maximum uncompressed size of a message payload on the `p2p` stream, which carries every
    /// subprotocol.
    pub p2p_max_payload_size: usize,
    /// Width of the `frame-size` field in `RLPx` frame headers, which must match the peer's.
    pub rlpx_frame_size_width: FrameSizeWidth,
    /// List of block number-hash pairs to check for required blocks.
    /// If non-empty, peers that don't have these blocks will be filtered out.
    pub required_block_hashes: Vec<BlockNumHash>,
}

// === impl NetworkConfig ===

impl<N: NetworkPrimitives> NetworkConfig<(), N> {
    /// Convenience method for creating the corresponding builder type.
    pub fn builder(secret_key: SecretKey, executor: Runtime) -> NetworkConfigBuilder<N> {
        NetworkConfigBuilder::new(secret_key, executor)
    }

    /// Convenience method for creating the corresponding builder type with a random secret key.
    pub fn builder_with_rng_secret_key(executor: Runtime) -> NetworkConfigBuilder<N> {
        NetworkConfigBuilder::with_rng_secret_key(executor)
    }
}

impl<C, N: NetworkPrimitives> NetworkConfig<C, N> {
    /// Apply a function to the config.
    pub fn apply<F>(self, f: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        f(self)
    }

    /// Sets the config to use for the discovery v4 protocol.
    pub fn set_discovery_v4(mut self, discovery_config: Discv4Config) -> Self {
        self.discovery_v4_config = Some(discovery_config);
        self
    }

    /// Sets the address for the incoming `RLPx` connection listener.
    pub const fn set_listener_addr(mut self, listener_addr: SocketAddr) -> Self {
        self.listener_addr = listener_addr;
        self
    }

    /// Returns the address for the incoming `RLPx` connection listener.
    pub const fn listener_addr(&self) -> &SocketAddr {
        &self.listener_addr
    }
}

impl<C, N> NetworkConfig<C, N>
where
    C: BlockNumReader + 'static,
    N: NetworkPrimitives,
{
    /// Convenience method for calling [`NetworkManager::new`].
    pub async fn manager(self) -> Result<NetworkManager<N>, NetworkError> {
        NetworkManager::new(self).await
    }
}

impl<C, N> NetworkConfig<C, N>
where
    N: NetworkPrimitives,
    C: BalProvider
        + StateProviderFactory
        + StateRangeProviderFactory
        + BlockReader<Block = N::Block, Receipt = N::Receipt, Header = N::BlockHeader>
        + Clone
        + Unpin
        + 'static,
{
    /// Starts the networking stack given a [`NetworkConfig`] and returns a handle to the network.
    pub async fn start_network(self) -> Result<NetworkHandle<N>, NetworkError> {
        let client = self.client.clone();
        let (handle, network, _txpool, eth) = NetworkManager::builder::<C>(self)
            .await?
            .request_handler::<C>(client)
            .split_with_handle();

        reth_concurrency::_async::task::spawn(network.boxed());
        reth_concurrency::_async::task::spawn(eth.boxed());
        Ok(handle)
    }
}

/// Builder for [`NetworkConfig`].
#[derive(Debug)]
pub struct NetworkConfigBuilder<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// The node's secret key, from which the node's identity is derived.
    secret_key: SecretKey,
    /// How to configure discovery over DNS.
    dns_discovery_config: Option<DnsDiscoveryConfig>,
    /// How to set up discovery version 4.
    discovery_v4_builder: Option<Discv4ConfigBuilder>,
    /// How to set up discovery version 5.
    discovery_v5_builder: Option<reth_discv5::ConfigBuilder>,
    /// All boot nodes to start network discovery with.
    boot_nodes: HashSet<TrustedPeer>,
    /// Address to use for discovery
    discovery_addr: Option<SocketAddr>,
    /// Listener for incoming connections
    listener_addr: Option<SocketAddr>,
    /// How to instantiate peer manager.
    peers_config: Option<PeersConfig>,
    /// How to configure the sessions manager
    sessions_config: Option<SessionsConfig>,
    /// The default mode of the network.
    network_mode: NetworkMode,
    /// The executor to use for spawning tasks.
    executor: Runtime,
    /// Sets the hello message for the p2p handshake in `RLPx`
    hello_message: Option<HelloMessageWithProtocols>,
    /// Additional `RLPx` sub-protocols to announce and handle alongside `eth`. Does not cover
    /// `snap/2`, which is supported natively (see [`NetworkConfigBuilder::with_snap`]).
    extra_protocols: RlpxSubProtocols,
    /// Head used to start set for the fork filter and status.
    head: Option<Head>,
    /// Whether tx gossip is disabled
    tx_gossip_disabled: bool,
    /// The block importer type
    block_import: Option<Box<dyn BlockImport<N::NewBlockPayload>>>,
    /// How to instantiate transactions manager.
    transactions_manager_config: TransactionsManagerConfig,
    /// The NAT resolver for external IP
    nat: Option<NatResolver>,
    /// The Ethereum P2P handshake, see also:
    /// <https://github.com/ethereum/devp2p/blob/master/rlpx.md#initial-handshake>.
    handshake: Arc<dyn EthRlpxHandshake>,
    /// Maximum allowed ETH message size for post-handshake ETH/Snap streams.
    eth_max_message_size: usize,
    /// Maximum uncompressed size of a message payload on the `p2p` stream.
    p2p_max_payload_size: usize,
    /// Width of the `frame-size` field in `RLPx` frame headers.
    rlpx_frame_size_width: FrameSizeWidth,
    /// List of block hashes to check for required blocks.
    required_block_hashes: Vec<BlockNumHash>,
    /// Optional network id
    network_id: Option<u64>,
    /// Whether to advertise the `snap/2` satellite protocol (EIP-8189) in the handshake.
    snap_enabled: bool,
    /// Whether to advertise `eth/72` (EIP-8070) in the handshake.
    eth72_enabled: bool,
}

impl NetworkConfigBuilder<EthNetworkPrimitives> {
    /// Creates the `NetworkConfigBuilder` with [`EthNetworkPrimitives`] types.
    pub fn eth(secret_key: SecretKey, executor: Runtime) -> Self {
        Self::new(secret_key, executor)
    }
}

// === impl NetworkConfigBuilder ===

#[expect(missing_docs)]
impl<N: NetworkPrimitives> NetworkConfigBuilder<N> {
    /// Create a new builder instance with a random secret key.
    pub fn with_rng_secret_key(executor: Runtime) -> Self {
        Self::new(rng_secret_key(), executor)
    }

    /// Create a new builder instance with the given secret key.
    pub fn new(secret_key: SecretKey, executor: Runtime) -> Self {
        Self {
            secret_key,
            dns_discovery_config: Some(Default::default()),
            discovery_v4_builder: Some(Default::default()),
            discovery_v5_builder: None,
            boot_nodes: Default::default(),
            discovery_addr: None,
            listener_addr: None,
            peers_config: None,
            sessions_config: None,
            network_mode: Default::default(),
            executor,
            hello_message: None,
            extra_protocols: Default::default(),
            head: None,
            tx_gossip_disabled: false,
            block_import: None,
            transactions_manager_config: Default::default(),
            nat: None,
            handshake: Arc::new(EthHandshake::default()),
            eth_max_message_size: MAX_MESSAGE_SIZE,
            p2p_max_payload_size: MAX_PAYLOAD_SIZE,
            rlpx_frame_size_width: FrameSizeWidth::default(),
            required_block_hashes: Vec::new(),
            network_id: None,
            snap_enabled: false,
            eth72_enabled: false,
        }
    }

    /// Apply a function to the builder.
    pub fn apply<F>(self, f: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        f(self)
    }

    /// Returns the configured [`PeerId`]
    pub fn get_peer_id(&self) -> PeerId {
        pk2id(&self.secret_key.public_key())
    }

    /// Returns the configured [`SecretKey`], from which the node's identity is derived.
    pub const fn secret_key(&self) -> &SecretKey {
        &self.secret_key
    }

    /// Sets the [`NetworkMode`].
    pub const fn network_mode(mut self, network_mode: NetworkMode) -> Self {
        self.network_mode = network_mode;
        self
    }

    /// Configures the network to use proof-of-work.
    ///
    /// This effectively allows block propagation in the `eth` sub-protocol, which has been
    /// soft-deprecated with ethereum `PoS` after the merge. Even if block propagation is
    /// technically allowed, according to the eth protocol, it is not expected to be used in `PoS`
    /// networks and peers are supposed to terminate the connection if they receive a `NewBlock`
    /// message.
    pub const fn with_pow(self) -> Self {
        self.network_mode(NetworkMode::Work)
    }

    /// Sets the highest synced block.
    ///
    /// This is used to construct the appropriate [`ForkFilter`] and [`UnifiedStatus`] message.
    ///
    /// If not set, this defaults to the genesis specified by the current chain specification.
    pub const fn set_head(mut self, head: Head) -> Self {
        self.head = Some(head);
        self
    }

    /// Sets the `HelloMessage` to send when connecting to peers.
    ///
    /// ```
    /// # use reth_eth_wire::HelloMessage;
    /// # use reth_network::NetworkConfigBuilder;
    /// # fn builder(builder: NetworkConfigBuilder) {
    /// let peer_id = builder.get_peer_id();
    /// builder.hello_message(HelloMessage::builder(peer_id).build());
    /// # }
    /// ```
    pub fn hello_message(mut self, hello_message: HelloMessageWithProtocols) -> Self {
        self.hello_message = Some(hello_message);
        self
    }

    /// Set a custom peer config for how peers are handled
    pub fn peer_config(mut self, config: PeersConfig) -> Self {
        self.peers_config = Some(config);
        self
    }

    /// Sets the executor to use for spawning tasks.
    pub fn with_task_executor(mut self, executor: Runtime) -> Self {
        self.executor = executor;
        self
    }

    /// Sets a custom config for how sessions are handled.
    pub const fn sessions_config(mut self, config: SessionsConfig) -> Self {
        self.sessions_config = Some(config);
        self
    }

    /// Configures the transactions manager with the given config.
    pub const fn transactions_manager_config(mut self, config: TransactionsManagerConfig) -> Self {
        self.transactions_manager_config = config;
        self
    }

    /// Configures the propagation mode for the transaction manager.
    pub const fn transaction_propagation_mode(mut self, mode: TransactionPropagationMode) -> Self {
        self.transactions_manager_config.propagation_mode = mode;
        self
    }

    /// Sets the discovery and listener address
    ///
    /// This is a convenience function for both [`NetworkConfigBuilder::listener_addr`] and
    /// [`NetworkConfigBuilder::discovery_addr`].
    ///
    /// By default, both are on the same port:
    /// [`DEFAULT_DISCOVERY_PORT`](reth_discv4::DEFAULT_DISCOVERY_PORT)
    pub const fn set_addrs(self, addr: SocketAddr) -> Self {
        self.listener_addr(addr).discovery_addr(addr)
    }

    /// Sets the socket address the network will listen on.
    ///
    /// By default, this is [`DEFAULT_DISCOVERY_ADDRESS`]
    pub const fn listener_addr(mut self, listener_addr: SocketAddr) -> Self {
        self.listener_addr = Some(listener_addr);
        self
    }

    /// Sets the port of the address the network will listen on.
    ///
    /// By default, this is [`DEFAULT_DISCOVERY_PORT`](reth_discv4::DEFAULT_DISCOVERY_PORT)
    pub fn listener_port(mut self, port: u16) -> Self {
        self.listener_addr.get_or_insert(DEFAULT_DISCOVERY_ADDRESS).set_port(port);
        self
    }

    /// Sets the socket address the discovery network will listen on
    pub const fn discovery_addr(mut self, discovery_addr: SocketAddr) -> Self {
        self.discovery_addr = Some(discovery_addr);
        self
    }

    /// Sets the port of the address the discovery network will listen on.
    ///
    /// By default, this is [`DEFAULT_DISCOVERY_PORT`](reth_discv4::DEFAULT_DISCOVERY_PORT)
    pub fn discovery_port(mut self, port: u16) -> Self {
        self.discovery_addr.get_or_insert(DEFAULT_DISCOVERY_ADDRESS).set_port(port);
        self
    }

    /// Launches the network with an unused network and discovery port
    /// This is useful for testing.
    pub fn with_unused_ports(self) -> Self {
        self.with_unused_discovery_port().with_unused_listener_port()
    }

    /// Sets the discovery port to an unused port.
    /// This is useful for testing.
    pub fn with_unused_discovery_port(self) -> Self {
        self.discovery_port(0)
    }

    /// Sets the listener port to an unused port.
    /// This is useful for testing.
    pub fn with_unused_listener_port(self) -> Self {
        self.listener_port(0)
    }

    /// Sets the external ip resolver to use for discovery v4.
    ///
    /// If no [`Discv4ConfigBuilder`] is set via [`Self::discovery`], this will create a new one.
    ///
    /// This is a convenience function for setting the external ip resolver on the default
    /// [`Discv4Config`] config.
    pub fn external_ip_resolver(mut self, resolver: NatResolver) -> Self {
        self.discovery_v4_builder
            .get_or_insert_with(Discv4Config::builder)
            .external_ip_resolver(Some(resolver.clone()));
        self.nat = Some(resolver);
        self
    }

    /// Sets the discv4 config to use.
    pub fn discovery(mut self, builder: Discv4ConfigBuilder) -> Self {
        self.discovery_v4_builder = Some(builder);
        self
    }

    /// Sets the discv5 config to use.
    pub fn discovery_v5(mut self, builder: reth_discv5::ConfigBuilder) -> Self {
        self.discovery_v5_builder = Some(builder);
        self
    }

    /// Sets the dns discovery config to use.
    pub fn dns_discovery(mut self, config: DnsDiscoveryConfig) -> Self {
        self.dns_discovery_config = Some(config);
        self
    }

    /// Convenience function for setting [`Self::boot_nodes`] to the mainnet boot nodes.
    pub fn mainnet_boot_nodes(self) -> Self {
        self.boot_nodes(mainnet_nodes())
    }

    /// Convenience function for setting [`Self::boot_nodes`] to the sepolia boot nodes.
    pub fn sepolia_boot_nodes(self) -> Self {
        self.boot_nodes(sepolia_nodes())
    }

    /// Sets the boot nodes to use to bootstrap the configured discovery services (discv4 + discv5).
    pub fn boot_nodes<T: Into<TrustedPeer>>(mut self, nodes: impl IntoIterator<Item = T>) -> Self {
        self.boot_nodes = nodes.into_iter().map(Into::into).collect();
        self
    }

    /// Returns an iterator over all configured boot nodes.
    pub fn boot_nodes_iter(&self) -> impl Iterator<Item = &TrustedPeer> + '_ {
        self.boot_nodes.iter()
    }

    /// Disable the DNS discovery.
    pub fn disable_dns_discovery(mut self) -> Self {
        self.dns_discovery_config = None;
        self
    }

    // Disable nat
    pub fn disable_nat(mut self) -> Self {
        self.nat = None;
        if let Some(builder) = &mut self.discovery_v4_builder {
            builder.external_ip_resolver(None);
        }
        self
    }

    /// Disables all discovery.
    pub fn disable_discovery(self) -> Self {
        self.disable_discv4_discovery().disable_discv5_discovery().disable_dns_discovery()
    }

    /// Disables all discovery if the given condition is true.
    pub fn disable_discovery_if(self, disable: bool) -> Self {
        if disable {
            self.disable_discovery()
        } else {
            self
        }
    }

    /// Disable the Discv4 discovery.
    pub fn disable_discv4_discovery(mut self) -> Self {
        self.discovery_v4_builder = None;
        self
    }

    /// Disable the Discv5 discovery.
    pub fn disable_discv5_discovery(mut self) -> Self {
        self.discovery_v5_builder = None;
        self
    }

    /// Disable the DNS discovery if the given condition is true.
    pub fn disable_dns_discovery_if(self, disable: bool) -> Self {
        if disable {
            self.disable_dns_discovery()
        } else {
            self
        }
    }

    /// Disable the Discv4 discovery if the given condition is true.
    pub fn disable_discv4_discovery_if(self, disable: bool) -> Self {
        if disable {
            self.disable_discv4_discovery()
        } else {
            self
        }
    }

    /// Disable the Discv5 discovery if the given condition is true.
    pub fn disable_discv5_discovery_if(self, disable: bool) -> Self {
        if disable {
            self.disable_discv5_discovery()
        } else {
            self
        }
    }

    /// Adds a new additional protocol to the `RLPx` sub-protocol list.
    ///
    /// Not for `snap/2`, which is supported natively (see [`Self::with_snap`]). Built-in `snap/2`
    /// can't be combined with other subprotocols: the network then fails to start with
    /// [`NetworkError::SnapWithSubprotocols`].
    pub fn add_rlpx_sub_protocol(mut self, protocol: impl IntoRlpxSubProtocol) -> Self {
        self.extra_protocols.push(protocol);
        self
    }

    /// Toggles advertisement of the `snap/2` satellite protocol (EIP-8189).
    ///
    /// Default off: snap/2 is only negotiated with peers when explicitly enabled. It can't be
    /// combined with other `RLPx` subprotocols (see [`Self::add_rlpx_sub_protocol`]).
    pub const fn with_snap(mut self, snap_enabled: bool) -> Self {
        self.snap_enabled = snap_enabled;
        self
    }

    /// Toggles advertisement of `eth/72` (EIP-8070), which exchanges blob transactions as cells.
    ///
    /// Default off: peers negotiate at most `eth/71` unless explicitly enabled.
    pub const fn with_eth72(mut self, eth72_enabled: bool) -> Self {
        self.eth72_enabled = eth72_enabled;
        self
    }

    /// Sets whether tx gossip is disabled.
    pub const fn disable_tx_gossip(mut self, disable_tx_gossip: bool) -> Self {
        self.tx_gossip_disabled = disable_tx_gossip;
        self
    }

    /// Sets the required block hashes for peer filtering.
    pub fn required_block_hashes(mut self, hashes: Vec<BlockNumHash>) -> Self {
        self.required_block_hashes = hashes;
        self
    }

    /// Sets the block import type.
    pub fn block_import(mut self, block_import: Box<dyn BlockImport<N::NewBlockPayload>>) -> Self {
        self.block_import = Some(block_import);
        self
    }

    /// Convenience function for creating a [`NetworkConfig`] with a noop provider that does
    /// nothing.
    pub fn build_with_noop_provider<ChainSpec>(
        self,
        chain_spec: Arc<ChainSpec>,
    ) -> NetworkConfig<NoopProvider<ChainSpec>, N>
    where
        ChainSpec: EthChainSpec + Hardforks + 'static,
    {
        self.build(NoopProvider::eth(chain_spec))
    }

    /// Sets the NAT resolver for external IP.
    pub fn add_nat(mut self, nat: Option<NatResolver>) -> Self {
        self.nat = nat;
        self
    }

    /// Overrides the default Eth `RLPx` handshake.
    pub fn eth_rlpx_handshake(mut self, handshake: Arc<dyn EthRlpxHandshake>) -> Self {
        self.handshake = handshake;
        self
    }

    /// Sets the maximum allowed ETH message size for post-handshake ETH/Snap streams.
    ///
    /// This does not affect the initial status handshake, which continues to use
    /// [`MAX_MESSAGE_SIZE`].
    ///
    /// Every message also passes the `p2p` stream's payload limit first, so a value above
    /// [`p2p_max_payload_size`](Self::p2p_max_payload_size) only takes effect once that is raised
    /// as well.
    pub const fn eth_max_message_size(mut self, max_message_size: usize) -> Self {
        self.eth_max_message_size = max_message_size;
        self
    }

    /// Sets the maximum allowed ETH message size for post-handshake ETH/Snap streams if present.
    pub const fn eth_max_message_size_opt(mut self, max_message_size: Option<usize>) -> Self {
        if let Some(max_message_size) = max_message_size {
            self.eth_max_message_size = max_message_size;
        }
        self
    }

    /// Sets the maximum uncompressed size of a message payload on the `p2p` stream, which defaults
    /// to [`MAX_PAYLOAD_SIZE`] (16 MiB, from EIP-706).
    ///
    /// The limit applies to every subprotocol, in both directions, and to the `p2p` handshake.
    /// It also caps incoming `RLPx` frames at the worst-case snappy-compressed size of such a
    /// payload, so a peer cannot make a session buffer a larger frame. With the default
    /// [`rlpx_frame_size_width`](Self::rlpx_frame_size_width), an `RLPx` frame carries less than
    /// 16 MiB of snappy-compressed data, so a larger value only admits messages that compress below
    /// that. Sending a frame that does not fit closes the session with an error.
    pub const fn p2p_max_payload_size(mut self, max_payload_size: usize) -> Self {
        self.p2p_max_payload_size = max_payload_size;
        self
    }

    /// Sets the width of the `frame-size` field in `RLPx` frame headers, which defaults to the
    /// 3-byte field of devp2p.
    ///
    /// [`FrameSizeWidth::Wide`] lets a frame carry more than 16 MiB, so messages up to
    /// [`p2p_max_payload_size`](Self::p2p_max_payload_size) fit even when they do not compress.
    /// Every peer must use the same width: a node with wide frames only talks to nodes configured
    /// the same way, not to standard devp2p peers.
    ///
    /// Messages over 16 MiB also need the payload and eth message limits raised:
    ///
    /// ```
    /// use reth_network::{FrameSizeWidth, NetworkConfigBuilder};
    ///
    /// fn wide_frames(builder: NetworkConfigBuilder) -> NetworkConfigBuilder {
    ///     const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;
    ///     builder
    ///         .rlpx_frame_size_width(FrameSizeWidth::Wide)
    ///         .p2p_max_payload_size(MAX_MESSAGE_SIZE)
    ///         .eth_max_message_size(MAX_MESSAGE_SIZE)
    /// }
    /// ```
    pub const fn rlpx_frame_size_width(mut self, width: FrameSizeWidth) -> Self {
        self.rlpx_frame_size_width = width;
        self
    }

    /// Set the optional network id.
    pub const fn network_id(mut self, network_id: Option<u64>) -> Self {
        self.network_id = network_id;
        self
    }

    /// Consumes the type and creates the actual [`NetworkConfig`]
    /// for the given client type that can interact with the chain.
    ///
    /// The given client is to be used for interacting with the chain, for example fetching the
    /// corresponding block for a given block hash we receive from a peer in the status message when
    /// establishing a connection.
    pub fn build<C>(self, client: C) -> NetworkConfig<C, N>
    where
        C: ChainSpecProvider<ChainSpec: Hardforks>,
    {
        let peer_id = self.get_peer_id();
        let chain_spec = client.chain_spec();
        let Self {
            secret_key,
            mut dns_discovery_config,
            mut discovery_v4_builder,
            mut discovery_v5_builder,
            boot_nodes,
            discovery_addr,
            listener_addr,
            peers_config,
            sessions_config,
            network_mode,
            executor,
            hello_message,
            extra_protocols,
            head,
            tx_gossip_disabled,
            block_import,
            transactions_manager_config,
            nat,
            handshake,
            eth_max_message_size,
            p2p_max_payload_size,
            rlpx_frame_size_width,
            required_block_hashes,
            network_id,
            snap_enabled,
            eth72_enabled,
        } = self;

        let head = head.unwrap_or_else(|| Head {
            hash: chain_spec.genesis_hash(),
            number: 0,
            timestamp: chain_spec.genesis().timestamp,
            difficulty: chain_spec.genesis().difficulty,
            total_difficulty: chain_spec.genesis().difficulty,
        });

        let listener_addr = listener_addr.unwrap_or(DEFAULT_DISCOVERY_ADDRESS);
        // Static NAT addresses (`extip`/`extaddr`) tell peers which IP to dial, but that IP may
        // not exist on a local interface. Keep binding to `listener_addr` and use the NAT IP only
        // as the ENR address.
        let advertised_ip = nat.clone().and_then(|nat| nat.as_external_ip(listener_addr.port()));

        // EIP-8189: DNS discovery lists select snap servers by the versions in this ENR entry.
        let snap_versions = snap_enabled.then(|| vec![SnapVersion::V2 as u64]);
        if let (Some(builder), Some(versions)) = (discovery_v4_builder.as_mut(), &snap_versions) {
            builder.add_eip868_pair("snap", versions);
        }

        discovery_v5_builder = discovery_v5_builder.map(|mut builder| {
            let fork_id = chain_spec.fork_id(&head);
            if let Some(network_stack_id) = NetworkStackId::id(&chain_spec) {
                builder = builder.fork(network_stack_id, fork_id)
            } else {
                // Custom Ethereum chains are not recognized by `NetworkStackId::id`, but still
                // use the `eth` key for fork-aware discovery. Preserve any explicit override.
                builder = builder.fork_if_unset(NetworkStackId::ETH, fork_id)
            }

            if let Some(ip) = advertised_ip {
                builder = builder.advertised_ip(ip);
            }

            if let Some(versions) = &snap_versions {
                builder = builder.add_enr_kv_pair(b"snap", alloy_rlp::encode(versions).into());
            }

            builder
        });

        let mut hello_message =
            hello_message.unwrap_or_else(|| HelloMessage::builder(peer_id).build());
        hello_message.port = listener_addr.port();
        hello_message = hello_message.with_snap(snap_enabled);
        if eth72_enabled {
            let _ = hello_message.try_add_protocol(EthVersion::Eth72.into());
        }

        // set the status
        let mut status = UnifiedStatus::spec_builder(&chain_spec, &head);

        if let Some(id) = network_id {
            status.chain = id.into();
        }

        // set a fork filter based on the chain spec and head
        let fork_filter = chain_spec.fork_filter(head);

        // get the chain id
        let chain_id = chain_spec.chain().id();

        // If default DNS config is used then we add the known dns network to bootstrap from
        if let Some(dns_networks) =
            dns_discovery_config.as_mut().and_then(|c| c.bootstrap_dns_networks.as_mut()) &&
            dns_networks.is_empty() &&
            let Some(link) = chain_spec.chain().public_dns_network_protocol()
        {
            dns_networks.insert(link.parse().expect("is valid DNS link entry"));
        }

        NetworkConfig {
            client,
            secret_key,
            boot_nodes,
            dns_discovery_config,
            discovery_v4_config: discovery_v4_builder.map(|builder| builder.build()),
            discovery_v5_config: discovery_v5_builder.map(|builder| builder.build()),
            discovery_v4_addr: discovery_addr.unwrap_or(DEFAULT_DISCOVERY_ADDRESS),
            listener_addr,
            peers_config: peers_config.unwrap_or_default(),
            sessions_config: sessions_config.unwrap_or_default(),
            chain_id,
            block_import: block_import.unwrap_or_else(|| Box::<ProofOfStakeBlockImport>::default()),
            network_mode,
            executor,
            status,
            hello_message,
            extra_protocols,
            fork_filter,
            tx_gossip_disabled,
            transactions_manager_config,
            nat,
            handshake,
            eth_max_message_size,
            p2p_max_payload_size,
            rlpx_frame_size_width,
            required_block_hashes,
        }
    }
}

/// Describes the mode of the network wrt. POS or POW.
///
/// This affects block propagation in the `eth` sub-protocol [EIP-3675](https://eips.ethereum.org/EIPS/eip-3675#devp2p)
///
/// In POS `NewBlockHashes` and `NewBlock` messages become invalid.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NetworkMode {
    /// Network is in proof-of-work mode.
    Work,
    /// Network is in proof-of-stake mode
    #[default]
    Stake,
}

// === impl NetworkMode ===

impl NetworkMode {
    /// Returns true if network has entered proof-of-stake
    pub const fn is_stake(&self) -> bool {
        matches!(self, Self::Stake)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_eips::eip2124::ForkHash;
    use alloy_genesis::Genesis;
    use alloy_primitives::U256;
    use reth_chainspec::{
        Chain, ChainSpecBuilder, EthereumHardfork, ForkCondition, ForkId, MAINNET,
    };
    use reth_discv5::build_local_enr;
    use reth_dns_discovery::tree::LinkEntry;
    use reth_storage_api::noop::NoopProvider;
    use std::{net::Ipv4Addr, sync::Arc};

    fn builder() -> NetworkConfigBuilder {
        let secret_key = SecretKey::new(&mut rand::rng());
        NetworkConfigBuilder::new(secret_key, Runtime::test())
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_snap_advertisement_default_off() {
        // snap/2 must not be advertised unless explicitly enabled.
        let config = builder().build(NoopProvider::default());
        assert!(config.hello_message.protocols.iter().all(|p| p.cap.name != "snap"));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_snap_advertisement_when_enabled() {
        let config = builder().with_snap(true).build(NoopProvider::default());
        let snap_caps =
            config.hello_message.protocols.iter().filter(|p| p.cap.name == "snap").count();
        assert_eq!(snap_caps, 1);
        assert_eq!(
            config
                .hello_message
                .protocols
                .iter()
                .find(|p| p.cap.name == "snap")
                .unwrap()
                .cap
                .version,
            2
        );
        // eth is still advertised alongside snap.
        assert!(config.hello_message.protocols.iter().any(|p| p.cap.name == "eth"));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_snap_enr_entry_lists_served_versions() {
        let config = builder()
            .with_snap(true)
            .discovery_v5(reth_discv5::Config::builder((Ipv4Addr::LOCALHOST, 30303).into()))
            .build(NoopProvider::default());

        let discv4 = config.discovery_v4_config.expect("should build discv4 config");
        assert_eq!(
            discv4.additional_eip868_rlp_pairs.get(b"snap".as_slice()).map(|rlp| rlp.as_ref()),
            Some([0xc1, 0x02].as_slice())
        );

        let local_enr = build_local_enr(
            &config.secret_key,
            &config.discovery_v5_config.expect("should build discv5 config"),
        )
        .unwrap();
        assert_eq!(
            local_enr.get_decodable::<Vec<u64>>("snap").expect("should read 'snap'").unwrap(),
            vec![2]
        );
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_snap_enr_entry_absent_by_default() {
        let config = builder()
            .discovery_v5(reth_discv5::Config::builder((Ipv4Addr::LOCALHOST, 30303).into()))
            .build(NoopProvider::default());

        let discv4 = config.discovery_v4_config.expect("should build discv4 config");
        assert!(!discv4.additional_eip868_rlp_pairs.contains_key(b"snap".as_slice()));

        let local_enr = build_local_enr(
            &config.secret_key,
            &config.discovery_v5_config.expect("should build discv5 config"),
        )
        .unwrap();
        assert!(local_enr.get_raw_rlp("snap").is_none());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_disable_nat_clears_discv4_resolver() {
        let config = builder()
            .external_ip_resolver(NatResolver::Any)
            .disable_nat()
            .build(NoopProvider::default());

        assert!(config.nat.is_none());
        assert!(config.discovery_v4_config.unwrap().external_ip_resolver.is_none());

        let config =
            builder().disable_discv4_discovery().disable_nat().build(NoopProvider::default());
        assert!(config.discovery_v4_config.is_none());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_network_dns_defaults() {
        let config = builder().build(NoopProvider::default());

        let dns = config.dns_discovery_config.unwrap();
        let bootstrap_nodes = dns.bootstrap_dns_networks.unwrap();
        let mainnet_dns: LinkEntry =
            Chain::mainnet().public_dns_network_protocol().unwrap().parse().unwrap();
        assert!(bootstrap_nodes.contains(&mainnet_dns));
        assert_eq!(bootstrap_nodes.len(), 1);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_network_fork_filter_default() {
        let mut chain_spec = Arc::clone(&MAINNET);

        // remove any `next` fields we would have by removing all hardforks
        Arc::make_mut(&mut chain_spec).hardforks = Default::default();

        // check that the forkid is initialized with the genesis and no other forks
        let genesis_fork_hash = ForkHash::from(chain_spec.genesis_hash());

        // enforce that the fork_id set in the status is consistent with the generated fork filter
        let config = builder().build_with_noop_provider(chain_spec);

        let status = config.status;
        let fork_filter = config.fork_filter;

        // assert that there are no other forks
        assert_eq!(status.forkid.next, 0);

        // assert the same thing for the fork_filter
        assert_eq!(fork_filter.current().next, 0);

        // check status and fork_filter forkhash
        assert_eq!(status.forkid.hash, genesis_fork_hash);
        assert_eq!(fork_filter.current().hash, genesis_fork_hash);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_discv5_fork_id_default() {
        const GENESIS_TIME: u64 = 151_515;

        let genesis = Genesis::default().with_timestamp(GENESIS_TIME);

        let active_fork = (EthereumHardfork::Shanghai, ForkCondition::Timestamp(GENESIS_TIME));
        let future_fork = (EthereumHardfork::Cancun, ForkCondition::Timestamp(GENESIS_TIME + 1));

        let chain_spec = ChainSpecBuilder::default()
            .chain(Chain::dev())
            .genesis(genesis)
            .with_fork(active_fork.0, active_fork.1)
            .with_fork(future_fork.0, future_fork.1)
            .build();

        // get the fork id to advertise on discv5
        let genesis_fork_hash = ForkHash::from(chain_spec.genesis_hash());
        let fork_id = ForkId { hash: genesis_fork_hash, next: GENESIS_TIME + 1 };
        // check the fork id is set to active fork and _not_ yet future fork
        assert_eq!(
            fork_id,
            chain_spec.fork_id(&Head {
                hash: chain_spec.genesis_hash(),
                number: 0,
                timestamp: GENESIS_TIME,
                difficulty: U256::ZERO,
                total_difficulty: U256::ZERO,
            })
        );
        assert_ne!(fork_id, chain_spec.latest_fork_id());

        // enforce that the fork_id set in local enr
        let fork_key = b"odyssey";
        let config = builder()
            .discovery_v5(
                reth_discv5::Config::builder((Ipv4Addr::LOCALHOST, 30303).into())
                    .fork(fork_key, fork_id),
            )
            .build_with_noop_provider(Arc::new(chain_spec));

        let local_enr = build_local_enr(
            &config.secret_key,
            &config.discovery_v5_config.expect("should build config"),
        )
        .unwrap();

        // peers on the odyssey network will check discovered enrs for the 'odyssey' key and
        // decide based on this if they attempt and rlpx connection to the peer or not
        let advertised_fork_id = *local_enr
            .get_decodable::<Vec<ForkId>>(fork_key)
            .expect("should read 'odyssey'")
            .expect("should decode fork id list")
            .first()
            .expect("should be non-empty");

        assert_eq!(advertised_fork_id, fork_id);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_discv5_fork_id_custom_chain_id_fallback() {
        const GENESIS_TIME: u64 = 151_515;

        let genesis = Genesis::default().with_timestamp(GENESIS_TIME);

        let chain_spec = ChainSpecBuilder::default()
            .chain(Chain::from_id(3151908))
            .genesis(genesis)
            .with_fork(EthereumHardfork::Shanghai, ForkCondition::Timestamp(GENESIS_TIME))
            .build();

        let fork_id = chain_spec.fork_id(&Head {
            hash: chain_spec.genesis_hash(),
            number: 0,
            timestamp: GENESIS_TIME,
            difficulty: U256::ZERO,
            total_difficulty: U256::ZERO,
        });

        let config = builder()
            .discovery_v5(reth_discv5::Config::builder((Ipv4Addr::LOCALHOST, 30303).into()))
            .build_with_noop_provider(Arc::new(chain_spec));

        let local_enr = build_local_enr(
            &config.secret_key,
            &config.discovery_v5_config.expect("should build config"),
        )
        .unwrap();

        let advertised_fork_id = *local_enr
            .get_decodable::<Vec<ForkId>>(NetworkStackId::ETH)
            .expect("should read 'eth'")
            .expect("should decode fork id list")
            .first()
            .expect("should be non-empty");

        assert_eq!(advertised_fork_id, fork_id);
    }
}
