//! Discovery v4 implementation: <https://github.com/ethereum/devp2p/blob/master/discv4.md>
//!
//! Discv4 employs a kademlia-like routing table to store and manage discovered peers and topics.
//! The protocol allows for external IP discovery in NAT environments through regular PING/PONG's
//! with discovered nodes. Nodes return the external IP address that they have received and a simple
//! majority is chosen as our external IP address. If an external IP address is updated, this is
//! produced as an event to notify the swarm (if one is used for this behaviour).
//!
//! This implementation consists of a [`Discv4`] and [`Discv4Service`] pair. The service manages the
//! state and drives the UDP socket. The (optional) [`Discv4`] serves as the frontend to interact
//! with the service via a channel. Whenever the underlying table changes service produces a
//! [`DiscoveryUpdate`] that listeners will receive.
//!
//! ## Feature Flags
//!
//! - `serde` (default): Enable serde support
//! - `test-utils`: Export utilities for testing

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

use crate::{
    error::{DecodePacketError, Discv4Error},
    proto::{FindNode, Message, Neighbours, NodeEndpoint, Packet, Ping, Pong},
};
use alloy_primitives::{bytes::Bytes, hex, B256};
use enr::Enr;
use itertools::Itertools;
use parking_lot::Mutex;
use proto::{EnrRequest, EnrResponse};
use reth_concurrency::{
    _async::{
        task::{JoinHandle, JoinSet},
        time::Interval,
    },
    sync::time::Instant,
};
use reth_ethereum_forks::ForkId;
use reth_net_kbucket::{
    BucketInsertResult, ConnectionDirection, ConnectionState, Distance, Entry as BucketEntry,
    InsertResult, KBucketsTable, Key, NodeStatus, MAX_NODES_PER_BUCKET,
};
use reth_network_peers::{pk2id, PeerId};
use secp256k1::SecretKey;
use std::{
    cell::RefCell,
    collections::{btree_map, hash_map::Entry, BTreeMap, HashMap, VecDeque},
    fmt, io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::{ready, Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::UdpSocket,
    sync::{
        mpsc::{self, error::TrySendError},
        oneshot::{self, Sender as OneshotSender},
    },
};
use tokio_stream::{wrappers::ReceiverStream, Stream, StreamExt};
use tracing::{debug, trace};

pub mod error;
pub mod proto;

mod config;
pub use config::{Discv4Config, Discv4ConfigBuilder};

mod node;
use node::{kad_key, NodeKey};

mod table;

// reexport NodeRecord primitive
pub use reth_network_peers::NodeRecord;

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;

use crate::table::PongTable;
use reth_net_nat::ResolveNatInterval;
/// reexport to get public ip.
pub use reth_net_nat::{external_ip, NatResolver};

/// The default address for discv4 via UDP
///
/// Note: the default TCP address is the same.
pub const DEFAULT_DISCOVERY_ADDR: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

/// The default port for discv4 via UDP
///
/// Note: the default TCP port is the same.
pub const DEFAULT_DISCOVERY_PORT: u16 = 30303;

/// The default address for discv4 via UDP: "0.0.0.0:30303"
///
/// Note: The default TCP address is the same.
pub const DEFAULT_DISCOVERY_ADDRESS: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, DEFAULT_DISCOVERY_PORT));

/// The maximum size of any packet is 1280 bytes.
const MAX_PACKET_SIZE: usize = 1280;

/// Length of the UDP datagram packet-header: Hash(32b) + Signature(65b) + Packet Type(1b)
const MIN_PACKET_SIZE: usize = 32 + 65 + 1;

/// Concurrency factor for `FindNode` requests to pick `ALPHA` closest nodes, <https://github.com/ethereum/devp2p/blob/master/discv4.md#recursive-lookup>
const ALPHA: usize = 3;

/// Maximum number of nodes to ping at concurrently.
///
/// This corresponds to 2 full `Neighbours` responses with 16 _new_ nodes. This will apply some
/// backpressure in recursive lookups.
const MAX_NODES_PING: usize = 2 * MAX_NODES_PER_BUCKET;

// Number of `MAX_NODES_PING` slots reserved for lookups and pings to proven endpoints, so unproven
// nodes that never answer our ping can't block lookups or bond renewals. Lookups may use only half,
// since their targets come unproven from `Neighbours`.
const RESERVED_PINGS: usize = MAX_NODES_PER_BUCKET / 2;

/// Maximum number of pings to keep queued.
///
/// If we are currently sending too many pings, any new pings will be queued. To prevent unbounded
/// growth of the queue, the queue has a maximum capacity, after which any additional pings will be
/// discarded.
///
/// This corresponds to 2 full `Neighbours` responses with 16 new nodes.
const MAX_QUEUED_PINGS: usize = 2 * MAX_NODES_PER_BUCKET;

/// The size of the datagram is limited [`MAX_PACKET_SIZE`], 16 nodes, as the discv4 specifies don't
/// fit in one datagram. The safe number of nodes that always fit in a datagram is 12, with worst
/// case all of them being IPv6 nodes. This is calculated by `(MAX_PACKET_SIZE - (header + expire +
/// rlp overhead) / size(rlp(Node_IPv6))`
/// Even in the best case where all nodes are IPv4, only 14 nodes fit into one packet.
const SAFE_MAX_DATAGRAM_NEIGHBOUR_RECORDS: usize = (MAX_PACKET_SIZE - 109) / 91;

/// The timeout used to identify expired nodes, 24h
///
/// Mirrors geth's `bondExpiration` of 24h
const ENDPOINT_PROOF_EXPIRATION: Duration = Duration::from_secs(24 * 60 * 60);

/// Duration used to expire nodes from the routing table 1hr
const EXPIRE_DURATION: Duration = Duration::from_secs(60 * 60);

// Restricts how many udp messages can be processed in a single [Discv4Service::poll] call.
//
// This will act as a manual yield point when draining the socket messages where the most CPU
// expensive part is handling outgoing messages: encoding and hashing the packet
const UDP_MESSAGE_POLL_LOOP_BUDGET: i32 = 4;

type EgressSender = mpsc::Sender<(Bytes, SocketAddr)>;
type EgressReceiver = mpsc::Receiver<(Bytes, SocketAddr)>;

pub(crate) type IngressSender = mpsc::Sender<IngressEvent>;
pub(crate) type IngressReceiver = mpsc::Receiver<IngressEvent>;

type NodeRecordSender = OneshotSender<Vec<NodeRecord>>;

/// The Discv4 frontend.
///
/// This is a cloneable type that communicates with the [`Discv4Service`] by sending commands over a
/// shared channel.
///
/// See also [`Discv4::spawn`]
#[derive(Debug, Clone)]
pub struct Discv4 {
    /// The address of the udp socket
    local_addr: SocketAddr,
    /// channel to send commands over to the service
    to_service: mpsc::UnboundedSender<Discv4Command>,
    /// Tracks the local node record.
    ///
    /// This includes the currently tracked external IP address of the node.
    node_record: Arc<Mutex<NodeRecord>>,
}

impl Discv4 {
    /// Same as [`Self::bind`] but also spawns the service onto a new task.
    ///
    /// See also: [`Discv4Service::spawn()`]
    pub async fn spawn(
        local_address: SocketAddr,
        local_enr: NodeRecord,
        secret_key: SecretKey,
        config: Discv4Config,
    ) -> io::Result<Self> {
        let (discv4, service) = Self::bind(local_address, local_enr, secret_key, config).await?;

        service.spawn();

        Ok(discv4)
    }

    /// Returns a new instance with the given channel directly
    ///
    /// NOTE: this is only intended for test setups.
    #[cfg(feature = "test-utils")]
    pub fn noop() -> Self {
        let (to_service, _rx) = mpsc::unbounded_channel();
        let local_addr =
            (IpAddr::from(std::net::Ipv4Addr::UNSPECIFIED), DEFAULT_DISCOVERY_PORT).into();
        Self {
            local_addr,
            to_service,
            node_record: Arc::new(Mutex::new(NodeRecord::new(
                "127.0.0.1:3030".parse().unwrap(),
                PeerId::random(),
            ))),
        }
    }

    /// Binds a new `UdpSocket` and creates the service
    ///
    /// ```
    /// use reth_discv4::{Discv4, Discv4Config};
    /// use reth_network_peers::{pk2id, NodeRecord, PeerId};
    /// use std::{net::SocketAddr, str::FromStr};
    /// # async fn t() -> std:: io::Result<()> {
    ///
    /// // generate a (random) keypair
    /// let (secret_key, pk) = secp256k1::generate_keypair(&mut rand::rng());
    /// let id = pk2id(&pk);
    ///
    /// let socket = SocketAddr::from_str("0.0.0.0:0").unwrap();
    /// let local_enr =
    ///     NodeRecord { address: socket.ip(), tcp_port: socket.port(), udp_port: socket.port(), id };
    /// let config = Discv4Config::default();
    ///
    /// let (discv4, mut service) = Discv4::bind(socket, local_enr, secret_key, config).await.unwrap();
    ///
    /// // get an update strea
    /// let updates = service.update_stream();
    ///
    /// let _handle = service.spawn();
    ///
    /// // lookup the local node in the DHT
    /// let _discovered = discv4.lookup_self().await.unwrap();
    ///
    /// # Ok(())
    /// # }
    /// ```
    pub async fn bind(
        local_address: SocketAddr,
        local_node_record: NodeRecord,
        secret_key: SecretKey,
        config: Discv4Config,
    ) -> io::Result<(Self, Discv4Service)> {
        let socket = Arc::new(UdpSocket::bind(local_address).await?);
        trace!(target: "discv4", local_addr=?socket.local_addr(), "opened UDP socket");
        let (tx, rx) = mpsc::channel(config.udp_ingress_message_buffer);

        Self::bind_with_socket(socket, None, Some(tx), rx, local_node_record, secret_key, config)
    }

    /// Creates a new `Discv4` instance using a pre-bound shared socket. No receive loop is
    /// spawned; instead returns an [`IngressHandler`] that should be used to forward raw packets
    /// received by the socket owner (e.g. discv5 unrecognized frames).
    ///
    /// An optional secondary socket of the opposite IP family (e.g. discv5's dual-stack sibling
    /// socket) makes the service answer peers of that family too: outgoing packets are routed to
    /// the socket matching the destination family, while ingress for both arrives via the
    /// returned [`IngressHandler`].
    pub fn bind_shared(
        socket: Arc<UdpSocket>,
        secondary_socket: Option<Arc<UdpSocket>>,
        local_node_record: NodeRecord,
        secret_key: SecretKey,
        config: Discv4Config,
    ) -> io::Result<(Self, Discv4Service, IngressHandler)> {
        let (tx, rx) = mpsc::channel(config.udp_ingress_message_buffer);
        let local_id = local_node_record.id;
        let (discv4, service) = Self::bind_with_socket(
            socket,
            secondary_socket,
            None,
            rx,
            local_node_record,
            secret_key,
            config,
        )?;

        let handler = IngressHandler::new(tx, local_id);

        Ok((discv4, service, handler))
    }

    fn bind_with_socket(
        socket: Arc<UdpSocket>,
        secondary_socket: Option<Arc<UdpSocket>>,
        ingress_tx: Option<IngressSender>,
        ingress_rx: IngressReceiver,
        mut local_node_record: NodeRecord,
        secret_key: SecretKey,
        config: Discv4Config,
    ) -> io::Result<(Self, Discv4Service)> {
        let local_addr = socket.local_addr()?;
        local_node_record.udp_port = local_addr.port();

        let mut service = Discv4Service::new(
            socket,
            secondary_socket,
            ingress_tx,
            ingress_rx,
            local_addr,
            local_node_record,
            secret_key,
            config,
        );

        // resolve the external address immediately
        service.resolve_external_ip();

        let discv4 = service.handle();
        Ok((discv4, service))
    }

    /// Returns the address of the UDP socket.
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the [`NodeRecord`] of the local node.
    ///
    /// This includes the currently tracked external IP address of the node.
    pub fn node_record(&self) -> NodeRecord {
        *self.node_record.lock()
    }

    /// Returns the currently tracked external IP of the node.
    pub fn external_ip(&self) -> IpAddr {
        self.node_record.lock().address
    }

    /// Sets the [Interval] used for periodically looking up targets over the network
    pub fn set_lookup_interval(&self, duration: Duration) {
        self.send_to_service(Discv4Command::SetLookupInterval(duration))
    }

    /// Starts a `FindNode` recursive lookup that locates the closest nodes to the given node id. See also: <https://github.com/ethereum/devp2p/blob/master/discv4.md#recursive-lookup>
    ///
    /// The lookup initiator starts by picking α closest nodes to the target it knows of. The
    /// initiator then sends concurrent `FindNode` packets to those nodes. α is a system-wide
    /// concurrency parameter, such as 3. In the recursive step, the initiator resends `FindNode` to
    /// nodes it has learned about from previous queries. Of the k nodes the initiator has heard of
    /// closest to the target, it picks α that it has not yet queried and resends `FindNode` to
    /// them. Nodes that fail to respond quickly are removed from consideration until and unless
    /// they do respond.
    //
    // If a round of FindNode queries fails to return a node any closer than the closest already
    // seen, the initiator resends the find node to all of the k closest nodes it has not already
    // queried. The lookup terminates when the initiator has queried and gotten responses from the k
    // closest nodes it has seen.
    pub async fn lookup_self(&self) -> Result<Vec<NodeRecord>, Discv4Error> {
        self.lookup_node(None).await
    }

    /// Looks up the given node id.
    ///
    /// Returning the closest nodes to the given node id.
    pub async fn lookup(&self, node_id: PeerId) -> Result<Vec<NodeRecord>, Discv4Error> {
        self.lookup_node(Some(node_id)).await
    }

    /// Performs a random lookup for node records.
    pub async fn lookup_random(&self) -> Result<Vec<NodeRecord>, Discv4Error> {
        let target = PeerId::random();
        self.lookup_node(Some(target)).await
    }

    /// Sends a message to the service to lookup the closest nodes
    pub fn send_lookup(&self, node_id: PeerId) {
        let cmd = Discv4Command::Lookup { node_id: Some(node_id), tx: None };
        self.send_to_service(cmd);
    }

    async fn lookup_node(&self, node_id: Option<PeerId>) -> Result<Vec<NodeRecord>, Discv4Error> {
        let (tx, rx) = oneshot::channel();
        let cmd = Discv4Command::Lookup { node_id, tx: Some(tx) };
        self.to_service.send(cmd)?;
        Ok(rx.await?)
    }

    /// Triggers a new self lookup without expecting a response
    pub fn send_lookup_self(&self) {
        let cmd = Discv4Command::Lookup { node_id: None, tx: None };
        self.send_to_service(cmd);
    }

    /// Removes the peer from the table, if it exists.
    pub fn remove_peer(&self, node_id: PeerId) {
        let cmd = Discv4Command::Remove(node_id);
        self.send_to_service(cmd);
    }

    /// Adds the node to the table, if it is not already present.
    pub fn add_node(&self, node_record: NodeRecord) {
        let cmd = Discv4Command::Add(node_record);
        self.send_to_service(cmd);
    }

    /// Adds the node as a bootnode.
    ///
    /// This registers the node in the configured bootstrap set and inserts it into the routing
    /// table, pinging it to establish the endpoint proof, same as the nodes provided at startup.
    pub fn add_boot_node(&self, node_record: NodeRecord) {
        let cmd = Discv4Command::AddBootNode(node_record);
        self.send_to_service(cmd);
    }

    /// Bans the peer and removes it and all nodes at the banned global IP from the table.
    pub fn ban(&self, node_id: PeerId, ip: IpAddr) {
        let cmd = Discv4Command::Ban(node_id, ip, None);
        self.send_to_service(cmd);
    }

    /// Bans a global IP and removes all nodes at that address from the table.
    pub fn ban_ip(&self, ip: IpAddr) {
        let cmd = Discv4Command::BanIp(ip, None);
        self.send_to_service(cmd);
    }

    /// Bans the peer and its global IP until the given timestamp and removes matching nodes.
    ///
    /// An existing ban is only extended. Expired bans are evicted periodically, so they may outlast
    /// `until` by up to an hour.
    pub fn ban_until(&self, node_id: PeerId, ip: IpAddr, until: Instant) {
        let cmd = Discv4Command::Ban(node_id, ip, Some(until));
        self.send_to_service(cmd);
    }

    /// Bans a global IP until the given timestamp and removes matching nodes from the table.
    ///
    /// An existing ban is only extended. Expired bans are evicted periodically, so they may outlast
    /// `until` by up to an hour.
    pub fn ban_ip_until(&self, ip: IpAddr, until: Instant) {
        let cmd = Discv4Command::BanIp(ip, Some(until));
        self.send_to_service(cmd);
    }

    /// Adds the peer to the ban list.
    ///
    /// This will prevent any future inclusion in the table
    pub fn ban_node(&self, node_id: PeerId) {
        let cmd = Discv4Command::BanPeer(node_id);
        self.send_to_service(cmd);
    }

    /// Sets the tcp port
    ///
    /// This will update our [`NodeRecord`]'s tcp port.
    pub fn set_tcp_port(&self, port: u16) {
        let cmd = Discv4Command::SetTcpPort(port);
        self.send_to_service(cmd);
    }

    /// Sets the pair in the EIP-868 [`Enr`] of the node.
    ///
    /// If the key already exists, this will update it.
    ///
    /// CAUTION: The value **must** be rlp encoded
    pub fn set_eip868_rlp_pair(&self, key: Vec<u8>, rlp: Bytes) {
        let cmd = Discv4Command::SetEIP868RLPPair { key, rlp };
        self.send_to_service(cmd);
    }

    /// Sets the pair in the EIP-868 [`Enr`] of the node.
    ///
    /// If the key already exists, this will update it.
    pub fn set_eip868_rlp(&self, key: Vec<u8>, value: impl alloy_rlp::Encodable) {
        self.set_eip868_rlp_pair(key, Bytes::from(alloy_rlp::encode(&value)))
    }

    #[inline]
    fn send_to_service(&self, cmd: Discv4Command) {
        let _ = self.to_service.send(cmd).map_err(|err| {
            debug!(
                target: "discv4",
                %err,
                "channel capacity reached, dropping command",
            )
        });
    }

    /// Returns the receiver half of new listener channel that streams [`DiscoveryUpdate`]s.
    pub async fn update_stream(&self) -> Result<ReceiverStream<DiscoveryUpdate>, Discv4Error> {
        let (tx, rx) = oneshot::channel();
        let cmd = Discv4Command::Updates(tx);
        self.to_service.send(cmd)?;
        Ok(rx.await?)
    }

    /// Terminates the spawned [`Discv4Service`].
    pub fn terminate(&self) {
        self.send_to_service(Discv4Command::Terminated);
    }
}

/// Manages discv4 peer discovery over UDP.
///
/// This is a [Stream] to handles incoming and outgoing discv4 messages and emits updates via:
/// [`Discv4Service::update_stream`].
///
/// This type maintains the discv Kademlia routing table and is responsible for performing lookups.
///
/// ## Lookups
///
/// See also [Recursive Lookups](https://github.com/ethereum/devp2p/blob/master/discv4.md#recursive-lookup).
/// Lookups are either triggered periodically or performaned on demand: [`Discv4::lookup`]
/// Newly discovered nodes are emitted as [`DiscoveryUpdate::Added`] event to all subscribers:
/// [`Discv4Service::update_stream`].
#[must_use = "Stream does nothing unless polled"]
pub struct Discv4Service {
    /// Local address of the UDP socket.
    local_address: SocketAddr,
    /// The local ENR for EIP-868 <https://eips.ethereum.org/EIPS/eip-868>
    local_eip_868_enr: Enr<SecretKey>,
    /// Local ENR of the server.
    local_node_record: NodeRecord,
    /// Keeps track of the node record of the local node.
    shared_node_record: Arc<Mutex<NodeRecord>>,
    /// The secret key used to sign payloads
    secret_key: SecretKey,
    /// The UDP socket for sending and receiving messages.
    _socket: Arc<UdpSocket>,
    /// The spawned UDP tasks.
    ///
    /// Note: If dropped, the spawned send+receive tasks are aborted.
    _tasks: JoinSet<()>,
    /// The routing table.
    ///
    /// Every node is inserted as disconnected, so no bucket ever holds a pending node and
    /// [`KBucketsTable::apply_pending`] is never called.
    kbuckets: KBucketsTable<NodeKey, NodeEntry>,
    /// Receiver for incoming messages
    ///
    /// Receives incoming messages from the UDP task.
    ingress: IngressReceiver,
    /// Sender for sending outgoing messages
    ///
    /// Sends outgoing messages to the UDP task.
    egress: EgressSender,
    /// Buffered pending pings to apply backpressure.
    ///
    /// Lookups behave like bursts of requests: Endpoint proof followed by `FindNode` request. [Recursive lookups](https://github.com/ethereum/devp2p/blob/master/discv4.md#recursive-lookup) can trigger multiple followup Pings+FindNode requests.
    /// A cap on concurrent `Ping` prevents escalation where: A large number of new nodes
    /// discovered via `FindNode` in a recursive lookup triggers a large number of `Ping`s, and
    /// followup `FindNode` requests.... Buffering them effectively prevents high `Ping` peaks.
    queued_pings: VecDeque<(NodeRecord, PingReason)>,
    /// Currently active pings to specific nodes.
    pending_pings: HashMap<PeerId, PingRequest>,
    /// Currently active endpoint proof verification lookups to specific nodes.
    ///
    /// Entries here means we've proven the peer's endpoint but haven't completed our end of the
    /// endpoint proof
    pending_lookup: HashMap<PeerId, (Instant, LookupContext)>,
    /// Currently active `FindNode` requests
    pending_find_nodes: HashMap<PeerId, FindNodeRequest>,
    /// Currently active ENR requests
    pending_enr_requests: HashMap<PeerId, EnrRequestState>,
    /// Copy of the sender half of the commands channel for [Discv4]
    to_service: mpsc::UnboundedSender<Discv4Command>,
    /// Receiver half of the commands channel for [Discv4]
    commands_rx: mpsc::UnboundedReceiver<Discv4Command>,
    /// All subscribers for table updates
    update_listeners: Vec<mpsc::Sender<DiscoveryUpdate>>,
    /// The interval when to trigger random lookups
    lookup_interval: Interval,
    /// Used to rotate targets to lookup
    lookup_rotator: LookupTargetRotator,
    /// Whether we still need to reset the lookup interval on the first bootnode pong.
    pending_lookup_reset: bool,
    /// Interval when to recheck active requests
    evict_expired_requests_interval: Interval,
    /// Interval when to resend pings.
    ping_interval: Interval,
    /// The interval at which to attempt resolving external IP again.
    resolve_external_ip_interval: Option<ResolveNatInterval>,
    /// How this services is configured
    config: Discv4Config,
    /// Buffered events populated during poll.
    queued_events: VecDeque<Discv4Event>,
    /// Keeps track of nodes from which we have received a `Pong` message.
    received_pongs: PongTable,
    /// Interval used to expire additionally tracked nodes
    expire_interval: Interval,
    /// Cached signed `FindNode` packet to avoid redundant ECDSA signing during lookups.
    cached_find_node: Option<CachedFindNode>,
}

impl Discv4Service {
    /// Create a new instance for a bound [`UdpSocket`].
    ///
    /// If `ingress_tx` is `Some`, the receive loop is spawned to read from the socket. If `None`,
    /// the caller feeds packets into `ingress_rx` externally (shared socket mode).
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        socket: Arc<UdpSocket>,
        secondary_socket: Option<Arc<UdpSocket>>,
        ingress_tx: Option<IngressSender>,
        ingress_rx: IngressReceiver,
        local_address: SocketAddr,
        local_node_record: NodeRecord,
        secret_key: SecretKey,
        mut config: Discv4Config,
    ) -> Self {
        // normalize once: only an opposite-family secondary socket can serve the advertisement
        config.secondary_advertised_ip = config.secondary_advertised_ip.filter(|ip| {
            secondary_socket.is_some() &&
                !ip.is_unspecified() &&
                ip.is_ipv4() != local_node_record.address.is_ipv4()
        });

        let (egress_tx, egress_rx) = mpsc::channel(config.udp_egress_message_buffer);
        let mut tasks = JoinSet::<()>::new();

        if let Some(ingress_tx) = ingress_tx {
            let udp = Arc::clone(&socket);
            tasks.spawn(receive_loop(udp, ingress_tx, local_node_record.id));
        }

        let udp = Arc::clone(&socket);
        tasks.spawn(send_loop(udp, secondary_socket, local_address.is_ipv4(), egress_rx));

        let kbuckets = KBucketsTable::new(
            NodeKey::from(&local_node_record).into(),
            Duration::from_secs(60),
            MAX_NODES_PER_BUCKET,
        );

        let self_lookup_interval = reth_concurrency::_async::time::interval(config.lookup_interval);

        // Wait `ping_interval` and then start pinging every `ping_interval` because we want to wait
        // for
        let ping_interval = reth_concurrency::_async::time::interval_at(
            reth_concurrency::_async::time::Instant::now() + config.ping_interval,
            config.ping_interval,
        );

        let evict_expired_requests_interval = reth_concurrency::_async::time::interval_at(
            reth_concurrency::_async::time::Instant::now() + config.request_timeout,
            config.request_timeout,
        );

        let lookup_rotator = if config.enable_dht_random_walk {
            LookupTargetRotator::default()
        } else {
            LookupTargetRotator::local_only()
        };

        // for EIP-868 construct an ENR
        let local_eip_868_enr = {
            let mut builder = Enr::builder();
            for ip in
                std::iter::once(local_node_record.address).chain(config.secondary_advertised_ip)
            {
                // Keep port keys for NAT resolution, but omit unspecified IP addresses.
                if !ip.is_unspecified() {
                    builder.ip(ip);
                }
                if ip.is_ipv4() {
                    builder.udp4(local_node_record.udp_port);
                    builder.tcp4(local_node_record.tcp_port);
                } else {
                    builder.udp6(local_node_record.udp_port);
                    builder.tcp6(local_node_record.tcp_port);
                }
            }

            for (key, val) in &config.additional_eip868_rlp_pairs {
                builder.add_value_rlp(key, val.clone());
            }
            builder.build(&secret_key).expect("v4 is set")
        };

        let (to_service, commands_rx) = mpsc::unbounded_channel();

        let shared_node_record = Arc::new(Mutex::new(local_node_record));

        Self {
            local_address,
            local_eip_868_enr,
            local_node_record,
            shared_node_record,
            _socket: socket,
            kbuckets,
            secret_key,
            _tasks: tasks,
            ingress: ingress_rx,
            egress: egress_tx,
            queued_pings: VecDeque::with_capacity(MAX_QUEUED_PINGS),
            pending_pings: Default::default(),
            pending_lookup: Default::default(),
            pending_find_nodes: Default::default(),
            pending_enr_requests: Default::default(),
            commands_rx,
            to_service,
            update_listeners: Vec::with_capacity(1),
            lookup_interval: self_lookup_interval,
            ping_interval,
            evict_expired_requests_interval,
            lookup_rotator,
            pending_lookup_reset: config.enable_lookup,
            resolve_external_ip_interval: config.resolve_external_ip_interval(),
            config,
            queued_events: Default::default(),
            received_pongs: Default::default(),
            expire_interval: reth_concurrency::_async::time::interval(EXPIRE_DURATION),
            cached_find_node: None,
        }
    }

    /// Returns the frontend handle that can communicate with the service via commands.
    pub fn handle(&self) -> Discv4 {
        Discv4 {
            local_addr: self.local_address,
            to_service: self.to_service.clone(),
            node_record: self.shared_node_record.clone(),
        }
    }

    /// Returns the current enr sequence of the local record.
    fn enr_seq(&self) -> Option<u64> {
        self.config.enable_eip868.then(|| self.local_eip_868_enr.seq())
    }

    /// Sets the [Interval] used for periodically looking up targets over the network
    pub fn set_lookup_interval(&mut self, duration: Duration) {
        self.lookup_interval = reth_concurrency::_async::time::interval(duration);
    }

    /// Sets the external Ip to the configured external IP if [`NatResolver::ExternalIp`] or
    /// [`NatResolver::ExternalAddr`]. In the case of [`NatResolver::ExternalAddr`], it will return
    /// the first IP address found for the domain associated with the discv4 UDP port.
    fn resolve_external_ip(&mut self) {
        if let Some(r) = &self.resolve_external_ip_interval &&
            let Some(external_ip) =
                r.resolver().clone().as_external_ip(self.local_node_record.udp_port)
        {
            self.set_external_ip_addr(external_ip);
        }
    }

    /// Sets the given ip address as the node's external IP in the node record announced in
    /// discovery
    pub fn set_external_ip_addr(&mut self, external_ip: IpAddr) {
        // an opposite-family resolution would overwrite the secondary ENR key and flip the
        // record's family, so a secondary advertisement pins the record's family
        if self.config.secondary_advertised_ip.is_some() &&
            external_ip.is_ipv4() != self.local_node_record.address.is_ipv4()
        {
            debug!(target: "discv4", ?external_ip, "Ignoring opposite-family external ip");
            return
        }
        if self.local_node_record.address != external_ip {
            debug!(target: "discv4", ?external_ip, "Updating external ip");
            self.local_node_record.address = external_ip;
            let _ = self.local_eip_868_enr.set_ip(external_ip, &self.secret_key);
            let mut lock = self.shared_node_record.lock();
            *lock = self.local_node_record;
            debug!(target: "discv4", enr=?self.local_eip_868_enr, "Updated local ENR");
        }
    }

    /// Returns the [`PeerId`] that identifies this node
    pub const fn local_peer_id(&self) -> &PeerId {
        &self.local_node_record.id
    }

    /// Returns the address of the UDP socket
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_address
    }

    /// Returns the ENR of this service.
    ///
    /// Note: this will include the external address if resolved.
    pub const fn local_enr(&self) -> NodeRecord {
        self.local_node_record
    }

    /// Returns mutable reference to ENR for testing.
    #[cfg(test)]
    pub const fn local_enr_mut(&mut self) -> &mut NodeRecord {
        &mut self.local_node_record
    }

    /// Returns true if the given `PeerId` is currently in the bucket
    pub fn contains_node(&self, id: PeerId) -> bool {
        let key = kad_key(id);
        self.kbuckets.get_index(&key).is_some()
    }

    /// Bootstraps the local node to join the DHT.
    ///
    /// Bootstrapping is a multi-step operation that starts with a lookup of the local node's
    /// own ID in the DHT. This introduces the local node to the other nodes
    /// in the DHT and populates its routing table with the closest proven neighbours.
    ///
    /// This inserts the configured bootnodes into the routing table and pings them. Once the
    /// endpoint proof succeeds (pong received), a [`DiscoveryUpdate::Added`] event is emitted,
    /// same as with [`Self::add_node`].
    ///
    /// **Note:** This is a noop if there are no bootnodes.
    pub fn bootstrap(&mut self) {
        for record in self.config.bootstrap_nodes.clone() {
            debug!(target: "discv4", ?record, "pinging boot node");
            let key = kad_key(record.id);
            let entry = NodeEntry::new(record);

            // insert the boot node in the table
            match self.kbuckets.insert_or_update(
                &key,
                entry,
                NodeStatus {
                    state: ConnectionState::Disconnected,
                    direction: ConnectionDirection::Outgoing,
                },
                Instant::now(),
            ) {
                InsertResult::Failed(_) => {}
                _ => {
                    self.try_ping(record, PingReason::InitialInsert);
                }
            }
        }
    }

    /// Adds the node to the bootstrap set and to the routing table.
    ///
    /// Behaves like [`Self::add_node`] but also registers the node in the configured bootstrap
    /// set so it is used for subsequent bootstrap attempts.
    pub fn add_boot_node(&mut self, record: NodeRecord) -> bool {
        self.config.bootstrap_nodes.insert(record);
        self.add_node(record)
    }

    /// Spawns this services onto a new task
    ///
    /// Note: requires a running tokio runtime
    pub fn spawn(mut self) -> JoinHandle<()> {
        reth_concurrency::_async::task::spawn(async move {
            self.bootstrap();

            while let Some(event) = self.next().await {
                trace!(target: "discv4", ?event, "processed");
            }
            trace!(target: "discv4", "service terminated");
        })
    }

    /// Creates a new bounded channel for [`DiscoveryUpdate`]s.
    pub fn update_stream(&mut self) -> ReceiverStream<DiscoveryUpdate> {
        let (tx, rx) = mpsc::channel(512);
        self.update_listeners.push(tx);
        ReceiverStream::new(rx)
    }

    /// Looks up the local node in the DHT.
    pub fn lookup_self(&mut self) {
        self.lookup(self.local_node_record.id)
    }

    /// Looks up the given node in the DHT
    ///
    /// A `FindNode` packet requests information about nodes close to target. The target is a
    /// 64-byte secp256k1 public key. When `FindNode` is received, the recipient should reply
    /// with Neighbors packets containing the closest 16 nodes to target found in its local
    /// table.
    //
    // To guard against traffic amplification attacks, Neighbors replies should only be sent if the
    // sender of FindNode has been verified by the endpoint proof procedure.
    pub fn lookup(&mut self, target: PeerId) {
        self.lookup_with(target, None)
    }

    /// Starts the recursive lookup process for the given target, <https://github.com/ethereum/devp2p/blob/master/discv4.md#recursive-lookup>.
    ///
    /// At first the `ALPHA` (==3, defined concurrency factor) nodes that are closest to the target
    /// in the underlying DHT are selected to seed the lookup via `FindNode` requests. In the
    /// recursive step, the initiator resends `FindNode` to nodes it has learned about from previous
    /// queries.
    ///
    /// This takes an optional Sender through which all successfully discovered nodes are sent once
    /// the request has finished.
    fn lookup_with(&mut self, target: PeerId, tx: Option<NodeRecordSender>) {
        trace!(target: "discv4", ?target, "Starting lookup");
        let target_key = kad_key(target);

        // Start a lookup context with the 16 (MAX_NODES_PER_BUCKET) closest nodes to which we have
        // a valid endpoint proof
        let ctx = LookupContext::new(
            target_key.clone(),
            self.kbuckets
                .closest_values(&target_key)
                .filter(|node| {
                    node.value.has_endpoint_proof &&
                        !self.pending_find_nodes.contains_key(&node.key.preimage().0)
                })
                .take(MAX_NODES_PER_BUCKET)
                .map(|n| (target_key.distance(&n.key), n.value.record)),
            tx,
        );

        // From those 16, pick the 3 closest to start the concurrent lookup.
        let closest = ctx.closest(ALPHA);

        if closest.is_empty() && self.pending_find_nodes.is_empty() {
            // no closest nodes, and no lookup in progress: table is empty.
            // This could happen if all records were deleted from the table due to missed pongs
            // (e.g. connectivity problems over a long period of time, or issues during initial
            // bootstrapping) so we attempt to bootstrap again
            self.bootstrap();
            return
        }

        trace!(target: "discv4", ?target, num = closest.len(), "Start lookup closest nodes");

        for node in closest {
            // here we still want to check against previous request failures and if necessary
            // re-establish a new endpoint proof because it can be the case that the other node lost
            // our entry and no longer has an endpoint proof on their end
            self.find_node_checked(&node, ctx.clone());
        }
    }

    /// Sends a new `FindNode` packet to the node with `target` as the lookup target.
    ///
    /// CAUTION: This expects there's a valid Endpoint proof to the given `node`.
    fn find_node(&mut self, node: &NodeRecord, ctx: LookupContext) {
        trace!(target: "discv4", ?node, lookup=?ctx.target(), "Sending FindNode");
        ctx.mark_queried(node.id);
        let (payload, hash) = self.find_node_packet(ctx.target());
        let to = node.udp_addr();
        trace!(target: "discv4", ?to, ?hash, "sending FindNode packet");
        let _ = self.egress.try_send((payload, to)).map_err(|err| {
            debug!(target: "discv4", %err, "dropped outgoing packet");
        });
        self.pending_find_nodes.insert(node.id, FindNodeRequest::new(ctx, to.ip()));
    }

    /// Sends a new `FindNode` packet to the node with `target` as the lookup target but checks
    /// whether we should send a new ping first to renew the endpoint proof by checking the
    /// previously failed findNode requests. It could be that the node is no longer reachable or
    /// lost our entry.
    fn find_node_checked(&mut self, node: &NodeRecord, ctx: LookupContext) {
        let max_failures = self.config.max_find_node_failures;
        let needs_ping = self
            .on_entry(node.id, |entry| entry.exceeds_find_node_failures(max_failures))
            .unwrap_or(true);
        if needs_ping {
            self.try_ping(*node, PingReason::Lookup(*node, ctx))
        } else {
            self.find_node(node, ctx)
        }
    }

    /// Notifies all listeners.
    ///
    /// Removes all listeners that are closed.
    fn notify(&mut self, update: DiscoveryUpdate) {
        self.update_listeners.retain_mut(|listener| match listener.try_send(update.clone()) {
            Ok(()) => true,
            Err(err) => match err {
                TrySendError::Full(_) => true,
                TrySendError::Closed(_) => false,
            },
        });
    }

    /// Bans a global IP indefinitely and removes all nodes at that address from the table.
    pub fn ban_ip(&mut self, ip: IpAddr) {
        self.ban_ip_with(ip, None);
    }

    /// Adds the peer to the ban list indefinitely.
    pub fn ban_node(&mut self, node_id: PeerId) {
        self.remove_node(node_id);
        self.config.ban_list.ban_peer(node_id);
    }

    /// Bans a global IP until the given timestamp and removes matching nodes from the table.
    pub fn ban_ip_until(&mut self, ip: IpAddr, until: Instant) {
        self.ban_ip_with(ip, Some(until));
    }

    // Bans the IP and, once the ban list holds it, removes every table entry at that address.
    // Non-global IPs are never banned, so their entries are kept.
    fn ban_ip_with(&mut self, ip: IpAddr, until: Option<Instant>) {
        let ip = ip.to_canonical();
        self.config.ban_list.ban_ip_with(ip, until);
        if !self.config.ban_list.is_banned_ip(&ip) {
            return
        }

        let keys = self
            .kbuckets
            .iter_ref()
            .filter(|entry| entry.node.value.record.address.to_canonical() == ip)
            .map(|entry| entry.node.key.clone())
            .collect::<Vec<_>>();
        for key in keys {
            self.remove_key(key.preimage().0, key);
        }
    }

    /// Adds the peer to the ban list and bans it until the given timestamp
    pub fn ban_node_until(&mut self, node_id: PeerId, until: Instant) {
        self.remove_node(node_id);
        self.config.ban_list.ban_peer_until(node_id, until);
    }

    /// Removes a `node_id` from the routing table.
    ///
    /// This allows applications, for whatever reason, to remove nodes from the local routing
    /// table. Returns `true` if the node was in the table and `false` otherwise.
    pub fn remove_node(&mut self, node_id: PeerId) -> bool {
        let key = kad_key(node_id);
        self.remove_key(node_id, key)
    }

    /// Removes a `node_id` from the routing table but only if there are enough other nodes in the
    /// bucket (bucket must be at least half full)
    ///
    /// Returns `true` if the node was removed
    pub fn soft_remove_node(&mut self, node_id: PeerId) -> bool {
        let key = kad_key(node_id);
        let Some(bucket) = self.kbuckets.get_bucket(&key) else { return false };
        if bucket.num_entries() < MAX_NODES_PER_BUCKET / 2 {
            // skip half empty bucket
            return false
        }
        self.remove_key(node_id, key)
    }

    fn remove_key(&mut self, node_id: PeerId, key: Key<NodeKey>) -> bool {
        let removed = self.kbuckets.remove(&key);
        if removed {
            trace!(target: "discv4", ?node_id, "removed node");
            self.notify(DiscoveryUpdate::Removed(node_id));
        }
        removed
    }

    /// Gets the number of entries that are considered connected.
    pub fn num_connected(&self) -> usize {
        self.kbuckets.buckets_iter().fold(0, |count, bucket| count + bucket.num_connected())
    }

    /// Check if the peer has an active bond.
    fn has_bond(&self, remote_id: PeerId, remote_ip: IpAddr) -> bool {
        if let Some(timestamp) = self.received_pongs.last_pong(remote_id, remote_ip) &&
            timestamp.elapsed() < self.config.bond_expiration
        {
            return true
        }
        false
    }

    /// Applies a closure on the pending or present [`NodeEntry`].
    fn on_entry<F, R>(&mut self, peer_id: PeerId, f: F) -> Option<R>
    where
        F: FnOnce(&NodeEntry) -> R,
    {
        let key = kad_key(peer_id);
        match self.kbuckets.entry(&key) {
            BucketEntry::Present(entry, _) => Some(f(entry.value())),
            BucketEntry::Pending(entry, _) => Some(f(entry.value())),
            _ => None,
        }
    }

    /// Update the entry on RE-ping.
    ///
    /// Invoked when we received the Pong to our [`PingReason::RePing`] ping.
    ///
    /// On re-ping we check for a changed `enr_seq` if eip868 is enabled and when it changed we sent
    /// a followup request to retrieve the updated ENR
    fn update_on_reping(&mut self, record: NodeRecord, mut last_enr_seq: Option<u64>) {
        if record.id == self.local_node_record.id {
            return
        }

        // If EIP868 extension is disabled then we want to ignore this
        if !self.config.enable_eip868 {
            last_enr_seq = None;
        }

        let key = kad_key(record.id);
        let old_enr = match self.kbuckets.entry(&key) {
            BucketEntry::Present(mut entry, _) => entry.value_mut().update_with_enr(last_enr_seq),
            BucketEntry::Pending(mut entry, _) => entry.value_mut().update_with_enr(last_enr_seq),
            _ => return,
        };

        // Check if ENR was updated
        match (last_enr_seq, old_enr) {
            (Some(new), Some(old)) if new > old => {
                self.send_enr_request(record);
            }
            (Some(_), None) => {
                // got an ENR
                self.send_enr_request(record);
            }
            _ => {}
        };
    }

    // A proven address can re-add a peer previously removed for an incompatible fork.
    fn notify_updated(&mut self, record: NodeRecord, fork_id: Option<ForkId>) {
        let update = DiscoveryUpdate::Updated(record);
        let Some(id) = fork_id else { return self.notify(update) };
        // A full channel must not drop just the fork check.
        self.update_listeners.retain(|listener| match listener.try_reserve_many(2) {
            Ok(permits) => {
                for (permit, event) in
                    permits.zip([update.clone(), DiscoveryUpdate::EnrForkId(record, id)])
                {
                    permit.send(event);
                }
                true
            }
            Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Closed(_)) => false,
        });
    }

    /// Callback invoked when we receive a pong from the peer.
    fn update_on_pong(&mut self, record: NodeRecord, mut last_enr_seq: Option<u64>) {
        if record.id == *self.local_peer_id() {
            return
        }

        // If EIP868 extension is disabled then we want to ignore this
        if !self.config.enable_eip868 {
            last_enr_seq = None;
        }

        // if the peer included a enr seq in the pong then we can try to request the ENR of that
        // node
        let has_enr_seq = last_enr_seq.is_some();

        let key = kad_key(record.id);
        let (announced, fork_id) = match self.kbuckets.entry(&key) {
            BucketEntry::Present(mut entry, old_status) => {
                let node = entry.value_mut();
                node.establish_proof();
                let old = node.update_with_enr(last_enr_seq);
                if old_status.is_connected() {
                    if last_enr_seq > old {
                        self.send_enr_request(record);
                    }
                    return
                }
                let info = (node.tcp_announced && node.record == record, node.fork_id);
                let _ = entry.update(ConnectionState::Connected, Some(old_status.direction));
                info
            }
            BucketEntry::Pending(mut entry, mut status) => {
                let node = entry.value_mut();
                node.establish_proof();
                let old = node.update_with_enr(last_enr_seq);
                if status.is_connected() {
                    if last_enr_seq > old {
                        self.send_enr_request(record);
                    }
                    return
                }
                let info = (node.tcp_announced && node.record == record, node.fork_id);
                status.state = ConnectionState::Connected;
                let _ = entry.update(status);
                info
            }
            _ => return,
        };
        trace!(target: "discv4", ?record, "added after successful endpoint proof");
        self.notify(DiscoveryUpdate::Added(record));
        if announced {
            self.notify_updated(record, fork_id);
        }
        if has_enr_seq {
            self.send_enr_request(record);
        }
    }

    // Announces a full-bucket node once its endpoint is proven, pinging it first unless it is
    // already bonded at the record's IP.
    fn on_discovered_at_capacity(&mut self, record: NodeRecord, from_ping: bool) {
        if self.has_bond(record.id, record.address) {
            trace!(target: "discv4", ?record, "discovered proven record but bucket is full");
            self.announce_at_capacity(record, from_ping);
        } else {
            // A referral may already have started the proof for this same endpoint.
            if from_ping && record.tcp_port != 0 {
                if let Some(request) = self.pending_pings.get_mut(&record.id) &&
                    request.node.udp_addr() == record.udp_addr() &&
                    matches!(request.reason, PingReason::AtCapacity { .. })
                {
                    request.node = record;
                    request.reason = PingReason::AtCapacity { from_ping: true };
                    return
                }
                if let Some(idx) = self.queued_ping_index(&record) &&
                    self.queued_pings[idx].0.udp_addr() == record.udp_addr() &&
                    matches!(self.queued_pings[idx].1, PingReason::AtCapacity { .. })
                {
                    self.queued_pings[idx] = (record, PingReason::AtCapacity { from_ping: true });
                    return
                }
            }
            self.try_ping(record, PingReason::AtCapacity { from_ping });
        }
    }

    fn announce_at_capacity(&mut self, record: NodeRecord, from_ping: bool) {
        self.notify(DiscoveryUpdate::DiscoveredAtCapacity(record));
        if from_ping && record.tcp_port != 0 {
            self.notify_updated(record, None);
        }
    }

    /// Adds all nodes
    ///
    /// See [`Self::add_node`]
    pub fn add_all_nodes(&mut self, records: impl IntoIterator<Item = NodeRecord>) {
        for record in records {
            self.add_node(record);
        }
    }

    /// If the node's not in the table yet, this will add it to the table and start the endpoint
    /// proof by sending a ping to the node.
    ///
    /// Returns `true` if the record was inserted, and `false` if the node is either already in the
    /// table or the record's bucket is full. The record is dropped again if it can't be pinged.
    pub fn add_node(&mut self, record: NodeRecord) -> bool {
        let key = kad_key(record.id);
        match self.kbuckets.entry(&key) {
            BucketEntry::Absent(entry) => {
                let node = NodeEntry::new(record);
                match entry.insert(
                    node,
                    NodeStatus {
                        direction: ConnectionDirection::Outgoing,
                        state: ConnectionState::Disconnected,
                    },
                    Instant::now(),
                ) {
                    BucketInsertResult::Inserted | BucketInsertResult::Pending { .. } => {
                        trace!(target: "discv4", ?record, "inserted new record");
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }

        // send the initial ping to the _new_ node
        self.try_ping(record, PingReason::InitialInsert);
        true
    }

    /// Encodes the packet, sends it and returns the hash.
    pub(crate) fn send_packet(&self, msg: Message, to: SocketAddr) -> B256 {
        let (payload, hash) = msg.encode(&self.secret_key);
        trace!(target: "discv4", r#type=?msg.msg_type(), ?to, ?hash, "sending packet");
        let _ = self.egress.try_send((payload, to)).map_err(|err| {
            debug!(
                target: "discv4",
                %err,
                "dropped outgoing packet",
            );
        });
        hash
    }

    /// Returns a signed `FindNode` packet for `target`, reusing a cached payload when possible.
    fn find_node_packet(&mut self, target: PeerId) -> (Bytes, B256) {
        let expire = self.find_node_expiration();
        let cache_ttl = self.config.request_timeout / 4;
        CachedFindNode::get_or_sign(
            &mut self.cached_find_node,
            target,
            cache_ttl,
            &self.secret_key,
            expire,
        )
    }

    /// Message handler for an incoming `Ping`
    fn on_ping(&mut self, ping: Ping, remote_addr: SocketAddr, remote_id: PeerId, hash: B256) {
        if self.is_expired(ping.expire) {
            // ping's expiration timestamp is in the past
            return
        }

        // create the record
        let record = NodeRecord {
            address: remote_addr.ip(),
            udp_port: remote_addr.port(),
            tcp_port: ping.from.tcp_port,
            id: remote_id,
        }
        .into_ipv4_mapped();

        let key = kad_key(record.id);

        // See also <https://github.com/ethereum/devp2p/blob/master/discv4.md#ping-packet-0x01>:
        // > If no communication with the sender of this ping has occurred within the last 12h, a
        // > ping should be sent in addition to pong in order to receive an endpoint proof.
        //
        let mut is_new_insert = false;
        let mut is_at_capacity = false;
        let mut needs_bond = !self.has_bond(record.id, record.address);
        let mut is_proven = false;
        let mut corrected_record = None;

        let mut update_node = |node: &mut NodeEntry| {
            if node.is_expired() {
                needs_bond = true;
            } else {
                is_proven = node.has_endpoint_proof;
            }
            let old = node.update_with_enr(ping.enr_sq);
            if needs_bond && ping.enr_sq > old {
                // Defer the ENR request until the pong proves the endpoint.
                node.last_enr_seq = None;
            }
            if is_proven {
                corrected_record =
                    node.update_tcp_port(&record).map(|record| (record, node.fork_id));
            }
            old
        };
        let old_enr = match self.kbuckets.entry(&key) {
            BucketEntry::Present(mut entry, _) => update_node(entry.value_mut()),
            BucketEntry::Pending(mut entry, _) => update_node(entry.value_mut()),
            BucketEntry::Absent(entry) => {
                let mut node = NodeEntry::new(record);
                node.tcp_announced = record.tcp_port != 0;
                node.last_enr_seq = ping.enr_sq;

                match entry.insert(
                    node,
                    NodeStatus {
                        direction: ConnectionDirection::Incoming,
                        // mark as disconnected until endpoint proof established on pong
                        state: ConnectionState::Disconnected,
                    },
                    Instant::now(),
                ) {
                    BucketInsertResult::Inserted | BucketInsertResult::Pending { .. } => {
                        // mark as new insert if insert was successful
                        is_new_insert = true;
                    }
                    BucketInsertResult::Full => {
                        // we received a ping but the corresponding bucket for the peer is already
                        // full, we can't add any additional peers to that bucket, but we still want
                        // to emit an event that we discovered the node
                        is_at_capacity = true;
                        needs_bond = true;
                    }
                    BucketInsertResult::TooManyIncoming | BucketInsertResult::NodeExists => {
                        needs_bond = true;
                        // insert unsuccessful but we still want to send the pong
                    }
                }

                None
            }
            BucketEntry::SelfEntry => return,
        };

        // Send the pong before any ping: a peer that pinged us for a lookup sends its FindNode
        // on our ping, but only once it has our pong.
        let pong = Message::Pong(Pong {
            // we use the actual address of the peer
            to: record.into(),
            echo: hash,
            expire: ping.expire,
            enr_sq: self.enr_seq(),
        });
        self.send_packet(pong, remote_addr);

        // Announce the node's own TCP port in place of the referred one.
        if let Some((record, fork_id)) = corrected_record {
            self.notify_updated(record, fork_id);
        }

        if is_at_capacity {
            self.on_discovered_at_capacity(record, true);
        }

        // if node was absent also send a ping to establish the endpoint proof from our end
        if is_new_insert {
            self.try_ping(record, PingReason::InitialInsert);
        } else if needs_bond {
            self.try_ping(record, PingReason::EstablishBond);
        } else {
            // if node has been proven, this means we've received a pong and verified its endpoint
            // proof. We've also sent a pong above to verify our endpoint proof, so we can now
            // send our find_nodes request if PingReason::Lookup
            if is_proven && let Some((_, ctx)) = self.pending_lookup.remove(&record.id) {
                if self.pending_find_nodes.contains_key(&record.id) {
                    // there's already another pending request, unmark it so the next round can
                    // try to send it
                    ctx.unmark_queried(record.id);
                } else {
                    // we just received a ping from that peer so we can send a find node request
                    // directly
                    self.find_node(&record, ctx);
                }
            }

            // Request ENR if included in the ping
            match (ping.enr_sq, old_enr) {
                (Some(new), Some(old)) if new > old => {
                    self.send_enr_request(record);
                }
                (Some(_), None) => {
                    self.send_enr_request(record);
                }
                _ => {}
            };
        }
    }

    // Guarding function for [`Self::send_ping`] that applies pre-checks
    fn try_ping(&mut self, node: NodeRecord, reason: PingReason) {
        if node.id == *self.local_peer_id() {
            // don't ping ourselves
            return
        }

        if self.pending_pings.get(&node.id).is_some_and(|ping| ping.node.address == node.address) {
            return
        }

        // Only a ping to the proven port replaces a queued ping to the same peer and IP, so a
        // lookup to a port advertised in `Neighbours` can't hold back a renewal.
        let queued = self.queued_ping_index(&node);
        if let Some(idx) = queued &&
            (self.queued_pings[idx].0.udp_port == node.udp_port ||
                !self.is_proven_endpoint(&node))
        {
            return
        }

        // While a request to the node is in flight, only a bond ping may wait in the queue.
        let is_busy = self.has_pending_request(&node.id);
        if is_busy && !matches!(reason, PingReason::EstablishBond) {
            return
        }

        if let Some(idx) = queued {
            self.queued_pings.remove(idx);
        }
        if !is_busy && self.pending_pings.len() < self.max_pending_pings(&node, &reason) {
            self.send_ping(node, reason);
        } else if self.queued_pings.len() < MAX_QUEUED_PINGS {
            self.queued_pings.push_back((node, reason));
        } else if !self.has_ping(&node.id) &&
            self.on_entry(node.id, |entry| !entry.has_endpoint_proof) == Some(true)
        {
            // Without the ping nothing would prove or evict the entry. It was never announced, so
            // no `Removed` update is sent.
            self.kbuckets.remove(&kad_key(node.id));
        }
    }

    // Returns whether a ping to the peer is in flight or queued, at any address.
    fn has_ping(&self, id: &PeerId) -> bool {
        self.pending_pings.contains_key(id) ||
            self.queued_pings.iter().any(|(node, _)| node.id == *id)
    }

    // Returns the index of the queued ping to the same peer and IP as `node`.
    fn queued_ping_index(&self, node: &NodeRecord) -> Option<usize> {
        self.queued_pings.iter().position(|(queued, _)| {
            queued.id == node.id && queued.address.to_canonical() == node.address.to_canonical()
        })
    }

    // Whether a ping or `FindNode` request to the node is in flight.
    fn has_pending_request(&self, id: &PeerId) -> bool {
        self.pending_pings.contains_key(id) || self.pending_find_nodes.contains_key(id)
    }

    // Returns how many pings may be in flight before a ping to `node` has to wait. Pings to an
    // endpoint the node already proved may use all `RESERVED_PINGS` slots, lookups only half.
    fn max_pending_pings(&mut self, node: &NodeRecord, reason: &PingReason) -> usize {
        if self.is_proven_endpoint(node) {
            MAX_NODES_PING
        } else if matches!(reason, PingReason::Lookup(..)) {
            MAX_NODES_PING - RESERVED_PINGS / 2
        } else {
            MAX_NODES_PING - RESERVED_PINGS
        }
    }

    // Whether the routing table has an endpoint proof for this node at its current UDP socket.
    fn is_proven_endpoint(&mut self, node: &NodeRecord) -> bool {
        self.on_entry(node.id, |entry| {
            entry.has_endpoint_proof &&
                entry.record.address.to_canonical() == node.address.to_canonical() &&
                entry.record.udp_port == node.udp_port
        })
        .unwrap_or_default()
    }

    /// Sends a ping message to the node's UDP address.
    ///
    /// Returns the echo hash of the ping message.
    pub(crate) fn send_ping(&mut self, node: NodeRecord, reason: PingReason) -> B256 {
        let remote_addr = node.udp_addr();
        let id = node.id;
        let mut from: NodeEndpoint = self.local_node_record.into();
        from.tcp_port = if node.address.is_ipv4() {
            self.local_eip_868_enr.tcp4()
        } else {
            self.local_eip_868_enr.tcp6()
        }
        .unwrap_or_default();
        let ping =
            Ping { from, to: node.into(), expire: self.ping_expiration(), enr_sq: self.enr_seq() };
        trace!(target: "discv4", ?ping, "sending ping");
        let echo_hash = self.send_packet(Message::Ping(ping), remote_addr);

        self.pending_pings
            .insert(id, PingRequest { sent_at: Instant::now(), node, echo_hash, reason });
        echo_hash
    }

    /// Sends an ENR request to the node's UDP address.
    pub(crate) fn send_enr_request(&mut self, node: NodeRecord) {
        if !self.config.enable_eip868 {
            return
        }
        let remote_addr = node.udp_addr();
        let enr_request = EnrRequest { expire: self.enr_request_expiration() };

        trace!(target: "discv4", ?enr_request, "sending enr request");
        let echo_hash = self.send_packet(Message::EnrRequest(enr_request), remote_addr);
        let destination = remote_addr.ip().to_canonical();

        self.pending_enr_requests
            .insert(node.id, EnrRequestState { sent_at: Instant::now(), echo_hash, destination });
    }

    /// Message handler for an incoming `Pong`.
    fn on_pong(&mut self, pong: Pong, remote_addr: SocketAddr, remote_id: PeerId) {
        if self.is_expired(pong.expire) {
            return
        }

        let PingRequest { node, reason, .. } = match self.pending_pings.entry(remote_id) {
            Entry::Occupied(entry) => {
                {
                    let request = entry.get();
                    if request.echo_hash != pong.echo {
                        trace!(target: "discv4", from=?remote_addr, expected=?request.echo_hash, echo_hash=?pong.echo,"Got unexpected Pong");
                        return
                    }
                    // The echo only proves reachability at the IP the ping was sent to.
                    if request.node.udp_addr().ip().to_canonical() !=
                        remote_addr.ip().to_canonical()
                    {
                        trace!(target: "discv4", from=?remote_addr, expected=?request.node.udp_addr(), "Ignoring Pong from unexpected IP");
                        return
                    }
                }
                entry.remove()
            }
            Entry::Vacant(_) => return,
        };

        // keep track of the pong
        self.received_pongs.on_pong(remote_id, remote_addr.ip());

        // A ping in flight can displace the initial ping for the same ID at another IP.
        // Keep the bond above, but verify the stored address before updating its entry.
        if !matches!(reason, PingReason::AtCapacity { .. }) &&
            let Some((stored, proven)) =
                self.on_entry(remote_id, |entry| (entry.record, entry.has_endpoint_proof)) &&
            stored.address.to_canonical() != node.address.to_canonical()
        {
            if !proven {
                if !matches!(reason, PingReason::RePing) {
                    self.notify(DiscoveryUpdate::Added(node));
                }
                self.try_ping(stored, PingReason::InitialInsert);
            }
            return
        }

        match reason {
            PingReason::InitialInsert => {
                self.update_on_pong(node, pong.enr_sq);
                // Reset the lookup interval so the next poll_tick fires immediately,
                // rather than waiting the full ~20s for the first lookup.
                if self.pending_lookup_reset && self.config.bootstrap_nodes.contains(&node) {
                    self.pending_lookup_reset = false;
                    self.lookup_interval.reset();
                }
            }
            PingReason::EstablishBond => {
                // no initial lookup needed here since the node was already in the table.
                self.update_on_pong(node, pong.enr_sq);
            }
            PingReason::RePing => {
                self.update_on_reping(node, pong.enr_sq);
            }
            PingReason::Lookup(node, ctx) => {
                self.update_on_pong(node, pong.enr_sq);
                // insert node and assoc. lookup_context into the pending_lookup table to complete
                // our side of the endpoint proof verification.
                // Start the lookup timer here - and evict accordingly. Note that this is a separate
                // timer than the ping_request timer.
                self.pending_lookup.insert(node.id, (Instant::now(), ctx));
            }
            PingReason::AtCapacity { from_ping } => {
                match self.on_entry(node.id, |entry| entry.record) {
                    // Inserted while the ping was pending, so this pong is its endpoint proof.
                    // The stored record carries the TCP port the node advertised itself.
                    Some(stored) if stored.udp_addr() == node.udp_addr() => {
                        self.update_on_pong(stored, pong.enr_sq)
                    }
                    // Inserted at another endpoint, whose own proof ping this ping displaced.
                    Some(stored) => self.try_ping(stored, PingReason::InitialInsert),
                    None => {
                        trace!(target: "discv4", ?node, "discovered proven record but bucket is full");
                        self.announce_at_capacity(node, from_ping);
                    }
                }
            }
        }
    }

    /// Handler for an incoming `FindNode` message
    fn on_find_node(&self, msg: FindNode, remote_addr: SocketAddr, node_id: PeerId) {
        if self.is_expired(msg.expire) {
            // expiration timestamp is in the past
            return
        }
        if node_id == *self.local_peer_id() {
            // ignore find node requests to ourselves
            return
        }

        if self.has_bond(node_id, remote_addr.ip()) {
            self.respond_closest(msg.id, remote_addr)
        }
    }

    /// Handler for incoming `EnrResponse` message
    fn on_enr_response(&mut self, msg: EnrResponse, remote_addr: SocketAddr, id: PeerId) {
        trace!(target: "discv4", ?remote_addr, ?msg, "received ENR response");
        let Some(request) = self.pending_enr_requests.get(&id) else { return };

        // The request hash does not bind the destination, and the UDP source can be spoofed.
        let ip = request.destination;
        if remote_addr.ip().to_canonical() != ip ||
            request.echo_hash != msg.request_hash ||
            id != pk2id(&msg.enr.public_key())
        {
            return
        }

        let bonded = self.has_bond(id, ip);
        let key = kad_key(id);
        let mut entry = self.kbuckets.entry(&key);
        let node = match &mut entry {
            BucketEntry::Present(entry, _) => entry.value_mut(),
            BucketEntry::Pending(entry, _) => entry.value_mut(),
            _ => return,
        };

        // A fork ID alone can admit the stored address. Check it before caching the fork ID
        // so a later response from the proven address is still announced.
        if node.record.address.to_canonical() != ip || !(node.has_endpoint_proof || bonded) {
            return
        }
        self.pending_enr_requests.remove(&id);

        let fork_id = msg.eth_fork_id();
        let proven_record = node.update_tcp_port_from_enr(&msg.enr, remote_addr);
        let old_fork_id = node.update_with_fork_id(fork_id);
        let record = node.record;

        // Announce the TCP port from the node's signed ENR, which may replace a referred one.
        if let Some(record) = proven_record {
            self.notify_updated(record, fork_id);
        } else if let Some(new) = fork_id &&
            old_fork_id != Some(new)
        {
            self.notify(DiscoveryUpdate::EnrForkId(record, new));
        }
    }

    /// Handler for incoming `EnrRequest` message
    fn on_enr_request(
        &self,
        msg: EnrRequest,
        remote_addr: SocketAddr,
        id: PeerId,
        request_hash: B256,
    ) {
        if !self.config.enable_eip868 || self.is_expired(msg.expire) {
            return
        }

        if self.has_bond(id, remote_addr.ip()) {
            self.send_packet(
                Message::EnrResponse(EnrResponse {
                    request_hash,
                    enr: self.local_eip_868_enr.clone(),
                }),
                remote_addr,
            );
        }
    }

    /// Handler for incoming `Neighbours` messages that are handled if they're responses to
    /// `FindNode` requests.
    fn on_neighbours(&mut self, msg: Neighbours, remote_addr: SocketAddr, node_id: PeerId) {
        if self.is_expired(msg.expire) {
            // response is expired
            return
        }
        // check if this request was expected
        let ctx = match self.pending_find_nodes.entry(node_id) {
            Entry::Occupied(mut entry) => {
                {
                    let request = entry.get_mut();
                    // `Neighbours` packets carry no request binding, so a validly signed packet
                    // from the queried node could be replayed from another address. Ignore it and
                    // keep the request armed for the genuine reply.
                    if !request.is_from_destination(remote_addr.ip()) {
                        trace!(target: "discv4", from=?remote_addr, expected=?request.destination, "Ignoring Neighbours from unexpected IP");
                        return
                    }
                    // Mark the request as answered
                    request.answered = true;
                    let total = request.response_count + msg.nodes.len();

                    // Neighbours response is exactly 1 bucket (16 entries).
                    if total <= MAX_NODES_PER_BUCKET {
                        request.response_count = total;
                    } else {
                        trace!(target: "discv4", total, from=?remote_addr, "Received neighbors packet entries exceeds max nodes per bucket");
                        return
                    }
                };

                if entry.get().response_count == MAX_NODES_PER_BUCKET {
                    // node responding with a full bucket of records
                    let ctx = entry.remove().lookup_context;
                    ctx.mark_responded(node_id);
                    ctx
                } else {
                    entry.get().lookup_context.clone()
                }
            }
            Entry::Vacant(_) => {
                // received neighbours response without requesting it
                trace!(target: "discv4", from=?remote_addr, "Received unsolicited Neighbours");
                return
            }
        };

        // log the peers we discovered
        trace!(target: "discv4",
            target=format!("{:#?}", node_id),
            peers_count=msg.nodes.len(),
            peers=format!("[{:#}]", msg.nodes.iter()
                .map(|node_rec| node_rec.id
            ).format(", ")),
            "Received peers from Neighbours packet"
        );

        // This is the recursive lookup step where we initiate new FindNode requests for new nodes
        // that were discovered.
        for node in msg.nodes.into_iter().map(NodeRecord::into_ipv4_mapped) {
            // prevent banned peers from being added to the context
            if self.config.ban_list.is_banned(&node.id, &node.address) {
                trace!(target: "discv4", peer_id=?node.id, ip=?node.address, "ignoring banned record");
                continue
            }

            ctx.add_node(node);
        }

        // get the next closest nodes, not yet queried nodes and start over.
        let closest = ctx.filter_closest(ALPHA, |node| {
            // Candidates added before a ban are skipped too.
            !self.pending_find_nodes.contains_key(&node.id) &&
                !self.config.ban_list.is_banned(&node.id, &node.address)
        });

        for closest in closest {
            let key = kad_key(closest.id);
            match self.kbuckets.entry(&key) {
                BucketEntry::Absent(entry) => {
                    // the node's endpoint is not proven yet, so we need to ping it first, on
                    // success, we will add the node to the pending_lookup table, and wait to send
                    // back a Pong before initiating a FindNode request.
                    // In order to prevent that this node is selected again on subsequent responses,
                    // while the ping is still active, we always mark it as queried.
                    ctx.mark_queried(closest.id);
                    let node = NodeEntry::new(closest);
                    match entry.insert(
                        node,
                        NodeStatus {
                            direction: ConnectionDirection::Outgoing,
                            state: ConnectionState::Disconnected,
                        },
                        Instant::now(),
                    ) {
                        BucketInsertResult::Inserted | BucketInsertResult::Pending { .. } => {
                            // only ping if the node was added to the table
                            self.try_ping(closest, PingReason::Lookup(closest, ctx.clone()))
                        }
                        BucketInsertResult::Full => {
                            // new node but the node's bucket is already full
                            self.on_discovered_at_capacity(closest, false)
                        }
                        _ => {}
                    }
                }
                BucketEntry::SelfEntry => {
                    // we received our own node entry
                }
                BucketEntry::Present(entry, _) => {
                    if entry.value().has_endpoint_proof {
                        if entry
                            .value()
                            .exceeds_find_node_failures(self.config.max_find_node_failures)
                        {
                            self.try_ping(closest, PingReason::Lookup(closest, ctx.clone()))
                        } else {
                            self.find_node(&closest, ctx.clone());
                        }
                    }
                }
                BucketEntry::Pending(entry, _) => {
                    if entry.value().has_endpoint_proof {
                        if entry
                            .value()
                            .exceeds_find_node_failures(self.config.max_find_node_failures)
                        {
                            self.try_ping(closest, PingReason::Lookup(closest, ctx.clone()))
                        } else {
                            self.find_node(&closest, ctx.clone());
                        }
                    }
                }
            }
        }
    }

    /// Sends a Neighbours packet for `target` to the given addr
    fn respond_closest(&self, target: PeerId, to: SocketAddr) {
        let key = kad_key(target);
        let expire = self.send_neighbours_expiration();

        let enforce_eip868 = self.config.enable_eip868 && self.config.enforce_eip868_neighbours;

        // get the MAX_NODES_PER_BUCKET closest nodes to the target that completed the endpoint
        // proof, optionally filtering out entries that have no EIP-868 fork ID
        let closest_nodes = self
            .kbuckets
            .closest_values(&key)
            .filter(|entry| entry.value.has_endpoint_proof)
            .filter(|entry| !enforce_eip868 || entry.value.fork_id.is_some())
            .take(MAX_NODES_PER_BUCKET)
            .collect::<Vec<_>>();

        if closest_nodes.is_empty() {
            // always respond so the requester does not treat this as a timeout
            let msg = Message::Neighbours(Neighbours { nodes: Vec::new(), expire });
            self.send_packet(msg, to);
            return;
        }

        for nodes in closest_nodes.chunks(SAFE_MAX_DATAGRAM_NEIGHBOUR_RECORDS) {
            let nodes = nodes.iter().map(|node| node.value.record).collect::<Vec<NodeRecord>>();
            trace!(target: "discv4", len = nodes.len(), to=?to,"Sent neighbours packet");
            let msg = Message::Neighbours(Neighbours { nodes, expire });
            self.send_packet(msg, to);
        }
    }

    fn evict_expired_requests(&mut self, now: Instant) {
        let mut failed_enr_requests = Vec::new();
        self.pending_enr_requests.retain(|node_id, enr_request| {
            if now.duration_since(enr_request.sent_at) < self.config.enr_expiration {
                return true
            }
            failed_enr_requests.push(*node_id);
            false
        });

        // forget the announced enr seq, so the next ping or pong requests the ENR again.
        for node_id in failed_enr_requests {
            match self.kbuckets.entry(&kad_key(node_id)) {
                BucketEntry::Present(mut entry, _) => entry.value_mut().last_enr_seq = None,
                BucketEntry::Pending(mut entry, _) => entry.value_mut().last_enr_seq = None,
                _ => {}
            }
        }

        let mut failed_pings = Vec::new();
        self.pending_pings.retain(|node_id, ping_request| {
            if now.duration_since(ping_request.sent_at) > self.config.ping_expiration {
                // An at-capacity ping was sent before the node had an entry, so it evicts nothing.
                if !matches!(ping_request.reason, PingReason::AtCapacity { .. }) {
                    failed_pings.push((*node_id, ping_request.node.udp_addr()));
                }
                return false
            }
            true
        });

        if !failed_pings.is_empty() {
            // remove nodes that failed to pong
            trace!(target: "discv4", num=%failed_pings.len(), "evicting nodes due to failed pong");
            for (node_id, pinged) in failed_pings {
                // A proven node is only evicted when its stored endpoint failed to pong. A failed
                // ping to any other endpoint revalidates the stored one instead.
                let proven_elsewhere = self
                    .on_entry(node_id, |entry| entry.has_endpoint_proof.then_some(entry.record))
                    .flatten()
                    .filter(|record| record.udp_addr() != pinged);
                if let Some(record) = proven_elsewhere {
                    self.try_ping(record, PingReason::RePing);
                } else {
                    self.remove_node(node_id);
                }
            }
        }

        let mut failed_lookups = Vec::new();
        self.pending_lookup.retain(|node_id, (lookup_sent_at, _)| {
            if now.duration_since(*lookup_sent_at) > self.config.request_timeout {
                failed_lookups.push(*node_id);
                return false
            }
            true
        });

        if !failed_lookups.is_empty() {
            // remove nodes that failed the e2e lookup process, so we can restart it
            trace!(target: "discv4", num=%failed_lookups.len(), "evicting nodes due to failed lookup");
            for node_id in failed_lookups {
                self.remove_node(node_id);
            }
        }

        self.evict_failed_find_nodes(now);
    }

    /// Handles failed responses to `FindNode`
    fn evict_failed_find_nodes(&mut self, now: Instant) {
        let mut failed_find_nodes = Vec::new();
        self.pending_find_nodes.retain(|node_id, find_node_request| {
            if now.duration_since(find_node_request.sent_at) > self.config.neighbours_expiration {
                if !find_node_request.answered {
                    // node actually responded but with fewer entries than expected, but we don't
                    // treat this as an hard error since it responded.
                    failed_find_nodes.push((*node_id, find_node_request.destination));
                }
                return false
            }
            true
        });

        if failed_find_nodes.is_empty() {
            return
        }

        trace!(target: "discv4", num=%failed_find_nodes.len(), "processing failed find nodes");

        for (node_id, destination) in failed_find_nodes {
            let key = kad_key(node_id);
            let failures = match self.kbuckets.entry(&key) {
                BucketEntry::Present(mut entry, _)
                    if entry.value().record.address.to_canonical() == destination =>
                {
                    entry.value_mut().inc_failed_request();
                    entry.value().find_node_failures
                }
                BucketEntry::Pending(mut entry, _)
                    if entry.value().record.address.to_canonical() == destination =>
                {
                    entry.value_mut().inc_failed_request();
                    entry.value().find_node_failures
                }
                // A request sent to another address is not the node's failure.
                _ => continue,
            };

            // if the node failed to respond anything useful multiple times, remove the node from
            // the table, but only if there are enough other nodes in the bucket (bucket must be at
            // least half full)
            if failures > self.config.max_find_node_failures {
                self.soft_remove_node(node_id);
            }
        }
    }

    /// Re-pings all nodes which endpoint proofs are considered expired: [`NodeEntry::is_expired`]
    ///
    /// This will send a `Ping` to the nodes, if a node fails to respond with a `Pong` to renew the
    /// endpoint proof it will be removed from the table.
    fn re_ping_oldest(&mut self) {
        let mut nodes = self
            .kbuckets
            .iter_ref()
            .filter(|entry| entry.node.value.is_expired())
            .map(|n| n.node.value)
            .collect::<Vec<_>>();
        nodes.sort_unstable_by_key(|a| a.last_seen);
        let to_ping = nodes.into_iter().map(|n| n.record).take(MAX_NODES_PING).collect::<Vec<_>>();
        for node in to_ping {
            self.try_ping(node, PingReason::RePing)
        }
    }

    /// Returns true if the expiration timestamp is in the past.
    fn is_expired(&self, expiration: u64) -> bool {
        self.ensure_not_expired(expiration).is_err()
    }

    /// Validate that given timestamp is not expired.
    ///
    /// Note: this accepts the timestamp as u64 because this is used by the wire protocol, but the
    /// UNIX timestamp (number of non-leap seconds since January 1, 1970 0:00:00 UTC) is supposed to
    /// be an i64.
    ///
    /// Returns an error if:
    ///  - invalid UNIX timestamp (larger than `i64::MAX`)
    ///  - timestamp is expired (lower than current local UNIX timestamp)
    fn ensure_not_expired(&self, timestamp: u64) -> Result<(), ()> {
        // ensure the timestamp is a valid UNIX timestamp
        let _ = i64::try_from(timestamp).map_err(drop)?;

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        if self.config.enforce_expiration_timestamps && timestamp < now {
            trace!(target: "discv4", "Expired packet");
            return Err(())
        }
        Ok(())
    }

    /// Pops buffered ping requests and sends them.
    ///
    /// While only reserved slots are free, pings that can't use them stay queued in place.
    fn ping_buffered(&mut self) {
        let mut idx = 0;
        for _ in 0..self.queued_pings.len() {
            if self.pending_pings.len() >= MAX_NODES_PING {
                break
            }
            let Some((node, reason)) = self.queued_pings.remove(idx) else { break };
            if self.pending_pings.len() < self.max_pending_pings(&node, &reason) {
                self.try_ping(node, reason);
            } else {
                self.queued_pings.insert(idx, (node, reason));
                idx += 1;
            }
        }
    }

    fn ping_expiration(&self) -> u64 {
        (SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + self.config.ping_expiration)
            .as_secs()
    }

    fn find_node_expiration(&self) -> u64 {
        (SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + self.config.request_timeout)
            .as_secs()
    }

    fn enr_request_expiration(&self) -> u64 {
        (SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + self.config.enr_expiration)
            .as_secs()
    }

    fn send_neighbours_expiration(&self) -> u64 {
        (SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + self.config.neighbours_expiration)
            .as_secs()
    }

    /// Polls the socket and advances the state.
    ///
    /// To prevent traffic amplification attacks, implementations must verify that the sender of a
    /// query participates in the discovery protocol. The sender of a packet is considered verified
    /// if it has sent a valid Pong response with matching ping hash within the last 12 hours.
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Discv4Event> {
        loop {
            // drain buffered events first
            if let Some(event) = self.queued_events.pop_front() {
                return Poll::Ready(event)
            }

            // trigger self lookup
            if self.config.enable_lookup {
                while self.lookup_interval.poll_tick(cx).is_ready() {
                    let target = self.lookup_rotator.next(&self.local_node_record.id);
                    self.lookup_with(target, None);
                }
            }

            // re-ping some peers
            while self.ping_interval.poll_tick(cx).is_ready() {
                self.re_ping_oldest();
            }

            if let Some(Poll::Ready(Some(ip))) =
                self.resolve_external_ip_interval.as_mut().map(|r| r.poll_tick(cx))
            {
                self.set_external_ip_addr(ip);
            }

            // drain all incoming `Discv4` commands, this channel can never close
            while let Poll::Ready(Some(cmd)) = self.commands_rx.poll_recv(cx) {
                match cmd {
                    Discv4Command::Add(enr) => {
                        self.add_node(enr);
                    }
                    Discv4Command::AddBootNode(record) => {
                        self.add_boot_node(record);
                    }
                    Discv4Command::Lookup { node_id, tx } => {
                        let node_id = node_id.unwrap_or(self.local_node_record.id);
                        self.lookup_with(node_id, tx);
                    }
                    Discv4Command::SetLookupInterval(duration) => {
                        self.set_lookup_interval(duration);
                    }
                    Discv4Command::Updates(tx) => {
                        let rx = self.update_stream();
                        let _ = tx.send(rx);
                    }
                    Discv4Command::BanPeer(node_id) => self.ban_node(node_id),
                    Discv4Command::Remove(node_id) => {
                        self.remove_node(node_id);
                    }
                    Discv4Command::Ban(node_id, ip, until) => {
                        self.remove_node(node_id);
                        self.config.ban_list.ban_peer_with(node_id, until);
                        self.ban_ip_with(ip, until);
                    }
                    Discv4Command::BanIp(ip, until) => self.ban_ip_with(ip, until),
                    Discv4Command::SetEIP868RLPPair { key, rlp } => {
                        debug!(target: "discv4", key=%String::from_utf8_lossy(&key), "Update EIP-868 extension pair");

                        let _ = self.local_eip_868_enr.insert_raw_rlp(key, rlp, &self.secret_key);
                    }
                    Discv4Command::SetTcpPort(port) => {
                        debug!(target: "discv4", %port, "Update tcp port");
                        self.local_node_record.tcp_port = port;
                        if self.local_node_record.address.is_ipv4() {
                            let _ = self.local_eip_868_enr.set_tcp4(port, &self.secret_key);
                        } else {
                            let _ = self.local_eip_868_enr.set_tcp6(port, &self.secret_key);
                        }
                        if let Some(ip) = self.config.secondary_advertised_ip {
                            if ip.is_ipv4() {
                                let _ = self.local_eip_868_enr.set_tcp4(port, &self.secret_key);
                            } else {
                                let _ = self.local_eip_868_enr.set_tcp6(port, &self.secret_key);
                            }
                        }
                    }

                    Discv4Command::Terminated => {
                        // terminate the service
                        self.queued_events.push_back(Discv4Event::Terminated);
                    }
                }
            }

            // restricts how many messages we process in a single poll before yielding back control
            let mut udp_message_budget = UDP_MESSAGE_POLL_LOOP_BUDGET;

            // process all incoming datagrams
            while let Poll::Ready(Some(event)) = self.ingress.poll_recv(cx) {
                match event {
                    IngressEvent::RecvError(err) => {
                        debug!(target: "discv4", %err, "failed to read datagram");
                    }
                    IngressEvent::BadPacket(from, err, data) => {
                        trace!(target: "discv4", ?from, %err, packet=?hex::encode(&data), "bad packet");
                    }
                    IngressEvent::Packet(remote_addr, Packet { msg, node_id, .. })
                        if self.config.ban_list.is_banned(&node_id, &remote_addr.ip()) =>
                    {
                        trace!(target: "discv4", r#type=?msg.msg_type(), from=?remote_addr, "dropped packet from banned peer");
                    }
                    IngressEvent::Packet(remote_addr, Packet { msg, node_id, hash }) => {
                        trace!(target: "discv4", r#type=?msg.msg_type(), from=?remote_addr,"received packet");
                        let event = match msg {
                            Message::Ping(ping) => {
                                self.on_ping(ping, remote_addr, node_id, hash);
                                Discv4Event::Ping
                            }
                            Message::Pong(pong) => {
                                self.on_pong(pong, remote_addr, node_id);
                                Discv4Event::Pong
                            }
                            Message::FindNode(msg) => {
                                self.on_find_node(msg, remote_addr, node_id);
                                Discv4Event::FindNode
                            }
                            Message::Neighbours(msg) => {
                                self.on_neighbours(msg, remote_addr, node_id);
                                Discv4Event::Neighbours
                            }
                            Message::EnrRequest(msg) => {
                                self.on_enr_request(msg, remote_addr, node_id, hash);
                                Discv4Event::EnrRequest
                            }
                            Message::EnrResponse(msg) => {
                                self.on_enr_response(msg, remote_addr, node_id);
                                Discv4Event::EnrResponse
                            }
                        };

                        self.queued_events.push_back(event);
                    }
                }

                udp_message_budget -= 1;
                if udp_message_budget < 0 {
                    trace!(target: "discv4", budget=UDP_MESSAGE_POLL_LOOP_BUDGET, "exhausted message poll budget");
                    if self.queued_events.is_empty() {
                        // we've exceeded the message budget and have no events to process
                        // this will make sure we're woken up again
                        cx.waker().wake_by_ref();
                    }
                    break
                }
            }

            // try resending buffered pings
            self.ping_buffered();

            // evict expired requests
            while self.evict_expired_requests_interval.poll_tick(cx).is_ready() {
                self.evict_expired_requests(Instant::now());
            }

            // evict expired nodes and bans
            while self.expire_interval.poll_tick(cx).is_ready() {
                let now = Instant::now();
                self.received_pongs.evict_expired(now, EXPIRE_DURATION);
                self.config.ban_list.evict(now);
            }

            if self.queued_events.is_empty() {
                return Poll::Pending
            }
        }
    }
}

/// Endless future impl
impl Stream for Discv4Service {
    type Item = Discv4Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // Poll the internal poll method
        match ready!(self.get_mut().poll(cx)) {
            // if the service is terminated, return None to terminate the stream
            Discv4Event::Terminated => Poll::Ready(None),
            // For any other event, return Poll::Ready(Some(event))
            ev => Poll::Ready(Some(ev)),
        }
    }
}

impl fmt::Debug for Discv4Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Discv4Service")
            .field("local_address", &self.local_address)
            .field("local_peer_id", &self.local_peer_id())
            .field("local_node_record", &self.local_node_record)
            .field("queued_pings", &self.queued_pings)
            .field("pending_lookup", &self.pending_lookup)
            .field("pending_find_nodes", &self.pending_find_nodes)
            .field("lookup_interval", &self.lookup_interval)
            .finish_non_exhaustive()
    }
}

/// The Event type the Service stream produces.
///
/// This is mainly used for testing purposes and represents messages the service processed
#[derive(Debug, Eq, PartialEq)]
pub enum Discv4Event {
    /// A `Ping` message was handled.
    Ping,
    /// A `Pong` message was handled.
    Pong,
    /// A `FindNode` message was handled.
    FindNode,
    /// A `Neighbours` message was handled.
    Neighbours,
    /// A `EnrRequest` message was handled.
    EnrRequest,
    /// A `EnrResponse` message was handled.
    EnrResponse,
    /// Service is being terminated
    Terminated,
}

/// Continuously reads new messages from the channel and writes them to the socket
pub(crate) async fn send_loop(
    udp: Arc<UdpSocket>,
    secondary_udp: Option<Arc<UdpSocket>>,
    primary_is_ipv4: bool,
    rx: EgressReceiver,
) {
    let mut stream = ReceiverStream::new(rx);
    while let Some((payload, to)) = stream.next().await {
        // a destination with no matching-family socket falls through to the primary, failing
        // in `send_to` like any other unreachable destination
        let socket = if to.is_ipv4() == primary_is_ipv4 {
            &udp
        } else {
            secondary_udp.as_ref().unwrap_or(&udp)
        };
        match socket.send_to(&payload, to).await {
            Ok(size) => {
                trace!(target: "discv4", ?to, ?size,"sent payload");
            }
            Err(err) => {
                debug!(target: "discv4", ?to, %err,"Failed to send datagram.");
            }
        }
    }
}

/// Rate limits the number of incoming packets from individual IPs to 1 packet/second
const MAX_INCOMING_PACKETS_PER_MINUTE_BY_IP: usize = 60usize;

/// Maximum number of IPs with a packet counter at the same time.
///
/// The UDP source address of a packet can be spoofed, so the counters must not grow with the
/// number of distinct IPs. At the limit, the counter of the least recently seen IP is dropped.
const MAX_TRACKED_INCOMING_IPS: u32 = 16_384;

/// Continuously awaits new incoming messages and sends them back through the channel.
///
/// The receive loop enforces primitive rate limiting for IPs to prevent message spams from
/// individual IPs.
pub(crate) async fn receive_loop(udp: Arc<UdpSocket>, tx: IngressSender, local_id: PeerId) {
    let mut handler = IngressHandler::new(tx, local_id);
    let mut buf = [0; MAX_PACKET_SIZE];
    loop {
        let res = udp.recv_from(&mut buf).await;
        match res {
            Err(err) => {
                debug!(target: "discv4", %err, "Failed to read datagram.");
                handler.send(IngressEvent::RecvError(err)).await;
            }
            Ok((read, remote_addr)) => {
                handler.handle_packet(&buf[..read], remote_addr).await;
            }
        }
    }
}

/// Handles decoding, rate-limiting, and deduplication of incoming discv4 packets.
///
/// Used by both the standalone receive loop and the shared-port mode via
/// [`Discv4::bind_shared`].
#[derive(Debug)]
pub struct IngressHandler {
    tx: IngressSender,
    local_id: PeerId,
    tick: usize,
    tick_interval: Duration,
    cache: ReceiveCache,
    last_tick: Instant,
}

impl IngressHandler {
    fn new(tx: IngressSender, local_id: PeerId) -> Self {
        let tick = MAX_INCOMING_PACKETS_PER_MINUTE_BY_IP / 2;
        Self {
            tx,
            local_id,
            tick,
            tick_interval: Duration::from_secs(tick as u64),
            cache: ReceiveCache::default(),
            last_tick: Instant::now(),
        }
    }

    async fn send(&self, event: IngressEvent) {
        let _ = self.tx.send(event).await.map_err(|err| {
            debug!(target: "discv4", %err, "failed send incoming packet");
        });
    }

    /// Handles an incoming raw packet: decodes, rate-limits, deduplicates, and forwards to the
    /// discv4 service. Used in shared-port mode to process unrecognized frames from discv5.
    pub async fn handle_packet(&mut self, data: &[u8], src: SocketAddr) {
        if self.last_tick.elapsed() >= self.tick_interval {
            self.cache.tick_ips(self.tick);
            self.last_tick = Instant::now();
        }

        // rate limit incoming packets by IP
        if self.cache.inc_ip(src.ip()) > MAX_INCOMING_PACKETS_PER_MINUTE_BY_IP {
            trace!(target: "discv4", ?src, "Too many incoming packets from IP.");
            return
        }

        // A packet starts with the hash of everything that follows it, and `Message::decode`
        // rejects any packet whose contents do not hash to it. A repeat of a packet we already
        // accepted from the same IP can therefore be recognised from those 32 bytes alone,
        // without decoding.
        // Decoding runs an ECDSA recovery, so checking here keeps a replayed packet from costing
        // a signature verification.
        if data.len() >= MIN_PACKET_SIZE &&
            self.cache.contains_packet(B256::from_slice(&data[..32]), src.ip())
        {
            trace!(target: "discv4", ?src, "Received duplicate packet.");
            return
        }

        let event = match Message::decode(data) {
            Ok(packet) => {
                if packet.node_id == self.local_id {
                    debug!(target: "discv4", ?src, "Received own packet.");
                    return
                }

                // Only packets that decoded are remembered, so a peer cannot suppress a packet we
                // have not seen yet by guessing its hash.
                self.cache.insert_packet(packet.hash, src.ip());

                IngressEvent::Packet(src, packet)
            }
            Err(err) => {
                trace!(target: "discv4", %err, "Failed to decode packet");
                IngressEvent::BadPacket(src, err, data.to_vec())
            }
        };

        self.send(event).await;
    }
}

/// A cache for received packets and their source address.
///
/// This is used to discard duplicated packets and rate limit messages from the same source.
#[derive(Debug)]
struct ReceiveCache {
    /// keeps track of how many messages we've received from a given IP address since the last
    /// tick.
    ///
    /// This is used to count the number of messages received from a given IP address within an
    /// interval.
    ip_messages: reth_lru::LruMap<IpAddr, usize>,
    /// Valid packet hashes paired with their canonical source IP.
    ///
    /// A replay from another IP must not suppress the genuine packet from the expected source.
    unique_packets: reth_lru::LruMap<(B256, IpAddr), ()>,
}

impl ReceiveCache {
    /// Updates the counter for each IP address and removes IPs that have exceeded the limit.
    ///
    /// This will decrement the counter for each IP address and remove IPs that have reached 0.
    fn tick_ips(&mut self, tick: usize) {
        self.ip_messages.retain(|_, count| {
            if let Some(reset) = count.checked_sub(tick) {
                *count = reset;
                true
            } else {
                false
            }
        });
    }

    /// Increases the counter for the given IP address and returns the new count.
    ///
    /// The count stops one past the limit, so dropped packets don't extend the lockout.
    fn inc_ip(&mut self, ip: IpAddr) -> usize {
        // `get_or_insert` returns `None` only for a map without capacity, which counts nothing.
        self.ip_messages.get_or_insert(ip, usize::default).map_or(1, |ctn| {
            *ctn = (*ctn + 1).min(MAX_INCOMING_PACKETS_PER_MINUTE_BY_IP + 1);
            *ctn
        })
    }

    /// Returns true if we previously received the packet from this IP.
    ///
    /// A hit refreshes the entry so that a packet being replayed repeatedly stays cached.
    fn contains_packet(&mut self, hash: B256, ip: IpAddr) -> bool {
        self.unique_packets.get(&(hash, ip.to_canonical())).is_some()
    }

    /// Remembers a packet we accepted.
    fn insert_packet(&mut self, hash: B256, ip: IpAddr) {
        self.unique_packets.insert((hash, ip.to_canonical()), ());
    }
}

impl Default for ReceiveCache {
    fn default() -> Self {
        Self {
            ip_messages: reth_lru::LruMap::new(MAX_TRACKED_INCOMING_IPS),
            unique_packets: reth_lru::LruMap::new(32),
        }
    }
}

/// The commands sent from the frontend [Discv4] to the service [`Discv4Service`].
enum Discv4Command {
    Add(NodeRecord),
    AddBootNode(NodeRecord),
    SetTcpPort(u16),
    SetEIP868RLPPair { key: Vec<u8>, rlp: Bytes },
    Ban(PeerId, IpAddr, Option<Instant>),
    BanPeer(PeerId),
    BanIp(IpAddr, Option<Instant>),
    Remove(PeerId),
    Lookup { node_id: Option<PeerId>, tx: Option<NodeRecordSender> },
    SetLookupInterval(Duration),
    Updates(OneshotSender<ReceiverStream<DiscoveryUpdate>>),
    Terminated,
}

/// Event type receiver produces
#[derive(Debug)]
pub(crate) enum IngressEvent {
    /// Encountered an error when reading a datagram message.
    RecvError(io::Error),
    /// Received a bad message
    BadPacket(SocketAddr, DecodePacketError, Vec<u8>),
    /// Received a datagram from an address.
    Packet(SocketAddr, Packet),
}

/// Tracks a sent ping
#[derive(Debug)]
struct PingRequest {
    // Timestamp when the request was sent.
    sent_at: Instant,
    // Node to which the request was sent.
    node: NodeRecord,
    // Hash sent in the Ping request
    echo_hash: B256,
    /// Why this ping was sent.
    reason: PingReason,
}

/// Rotates the `PeerId` that is periodically looked up.
///
/// By selecting different targets, the lookups will be seeded with different ALPHA seed nodes.
#[derive(Debug)]
struct LookupTargetRotator {
    interval: usize,
    counter: usize,
}

// === impl LookupTargetRotator ===

impl LookupTargetRotator {
    /// Returns a rotator that always returns the local target.
    const fn local_only() -> Self {
        Self { interval: 1, counter: 0 }
    }
}

impl Default for LookupTargetRotator {
    fn default() -> Self {
        Self {
            // every 4th lookup is our own node
            interval: 4,
            counter: 3,
        }
    }
}

impl LookupTargetRotator {
    /// This will return the next node id to lookup
    fn next(&mut self, local: &PeerId) -> PeerId {
        self.counter += 1;
        self.counter %= self.interval;
        if self.counter == 0 {
            return *local
        }
        PeerId::random()
    }
}

/// Tracks lookups across multiple `FindNode` requests.
///
/// If this type is dropped by all Clones, it will send all the discovered nodes to the listener, if
/// one is present.
#[derive(Clone, Debug)]
struct LookupContext {
    inner: Rc<LookupContextInner>,
}

impl LookupContext {
    /// Create new context for a recursive lookup
    fn new(
        target: Key<NodeKey>,
        nearest_nodes: impl IntoIterator<Item = (Distance, NodeRecord)>,
        listener: Option<NodeRecordSender>,
    ) -> Self {
        let closest_nodes = nearest_nodes
            .into_iter()
            .map(|(distance, record)| {
                (distance, QueryNode { record, queried: false, responded: false })
            })
            .collect();

        let inner = Rc::new(LookupContextInner {
            target,
            closest_nodes: RefCell::new(closest_nodes),
            listener,
        });
        Self { inner }
    }

    /// Returns the target of this lookup
    fn target(&self) -> PeerId {
        self.inner.target.preimage().0
    }

    fn closest(&self, num: usize) -> Vec<NodeRecord> {
        self.inner
            .closest_nodes
            .borrow()
            .iter()
            .filter(|(_, node)| !node.queried)
            .map(|(_, n)| n.record)
            .take(num)
            .collect()
    }

    /// Returns the closest nodes that have not been queried yet.
    fn filter_closest<P>(&self, num: usize, filter: P) -> Vec<NodeRecord>
    where
        P: FnMut(&NodeRecord) -> bool,
    {
        self.inner
            .closest_nodes
            .borrow()
            .iter()
            .filter(|(_, node)| !node.queried)
            .map(|(_, n)| n.record)
            .filter(filter)
            .take(num)
            .collect()
    }

    /// Inserts the node if it's missing
    fn add_node(&self, record: NodeRecord) {
        let distance = self.inner.target.distance(&kad_key(record.id));
        let mut closest = self.inner.closest_nodes.borrow_mut();
        if let btree_map::Entry::Vacant(entry) = closest.entry(distance) {
            entry.insert(QueryNode { record, queried: false, responded: false });
        }
    }

    fn set_queried(&self, id: PeerId, val: bool) {
        if let Some((_, node)) =
            self.inner.closest_nodes.borrow_mut().iter_mut().find(|(_, node)| node.record.id == id)
        {
            node.queried = val;
        }
    }

    /// Marks the node as queried
    fn mark_queried(&self, id: PeerId) {
        self.set_queried(id, true)
    }

    /// Marks the node as not queried
    fn unmark_queried(&self, id: PeerId) {
        self.set_queried(id, false)
    }

    /// Marks the node as responded
    fn mark_responded(&self, id: PeerId) {
        if let Some((_, node)) =
            self.inner.closest_nodes.borrow_mut().iter_mut().find(|(_, node)| node.record.id == id)
        {
            node.responded = true;
        }
    }
}

// SAFETY: The [`Discv4Service`] is intended to be spawned as task which requires `Send`.
// The `LookupContext` is shared by all active `FindNode` requests that are part of the lookup step.
// Which can modify the context. The shared context is only ever accessed mutably when a `Neighbour`
// response is processed and all Clones are stored inside [`Discv4Service`], in other words it is
// guaranteed that there's only 1 owner ([`Discv4Service`]) of all possible [`Rc`] clones of
// [`LookupContext`].
unsafe impl Send for LookupContext {}
#[derive(Debug)]
struct LookupContextInner {
    /// The target to lookup.
    target: Key<NodeKey>,
    /// The closest nodes
    closest_nodes: RefCell<BTreeMap<Distance, QueryNode>>,
    /// A listener for all the nodes retrieved in this lookup
    ///
    /// This is present if the lookup was triggered manually via [Discv4] and we want to return all
    /// the nodes once the lookup finishes.
    listener: Option<NodeRecordSender>,
}

impl Drop for LookupContextInner {
    fn drop(&mut self) {
        if let Some(tx) = self.listener.take() {
            // there's only 1 instance shared across `FindNode` requests, if this is dropped then
            // all requests finished, and we can send all results back
            let nodes = self
                .closest_nodes
                .take()
                .into_values()
                .filter(|node| node.responded)
                .map(|node| node.record)
                .collect();
            let _ = tx.send(nodes);
        }
    }
}

/// Tracks the state of a recursive lookup step
#[derive(Debug, Clone, Copy)]
struct QueryNode {
    record: NodeRecord,
    queried: bool,
    responded: bool,
}

#[derive(Debug)]
struct FindNodeRequest {
    // Timestamp when the request was sent.
    sent_at: Instant,
    // Number of items sent by the node
    response_count: usize,
    // Whether the request has been answered yet.
    answered: bool,
    /// Response buffer
    lookup_context: LookupContext,
    /// IP address the request was sent to, in canonical form.
    destination: IpAddr,
}

// === impl FindNodeRequest ===

impl FindNodeRequest {
    fn new(resp: LookupContext, destination: IpAddr) -> Self {
        Self {
            sent_at: Instant::now(),
            response_count: 0,
            answered: false,
            lookup_context: resp,
            destination: destination.to_canonical(),
        }
    }

    /// Returns `true` if `ip` is the address this request was sent to.
    ///
    /// Only the IP is compared, not the port, and IPv4-mapped IPv6 addresses are treated as their
    /// IPv4 counterparts because a dual-stack socket reports IPv4 peers as mapped addresses.
    fn is_from_destination(&self, ip: IpAddr) -> bool {
        self.destination == ip.to_canonical()
    }
}

/// Cached signed `FindNode` packet to avoid redundant ECDSA signing during Kademlia lookups.
#[derive(Debug)]
struct CachedFindNode {
    target: PeerId,
    payload: Bytes,
    hash: B256,
    cached_at: Instant,
}

impl CachedFindNode {
    /// Returns the cached `(payload, hash)` if the target matches and the cache is still fresh,
    /// or signs a new packet, updates the cache, and returns it.
    fn get_or_sign(
        cache: &mut Option<Self>,
        target: PeerId,
        ttl: Duration,
        secret_key: &secp256k1::SecretKey,
        expire: u64,
    ) -> (Bytes, B256) {
        if let Some(c) = cache.as_ref() &&
            c.target == target &&
            c.cached_at.elapsed() < ttl
        {
            return (c.payload.clone(), c.hash);
        }

        let msg = Message::FindNode(FindNode { id: target, expire });
        let (payload, hash) = msg.encode(secret_key);

        *cache = Some(Self { target, payload: payload.clone(), hash, cached_at: Instant::now() });

        (payload, hash)
    }
}

#[derive(Debug)]
struct EnrRequestState {
    // Timestamp when the request was sent.
    sent_at: Instant,
    // Hash of the ENR request.
    echo_hash: B256,
    // Canonical IP address the request was sent to.
    destination: IpAddr,
}

/// Stored node info.
#[derive(Debug, Clone, Eq, PartialEq)]
struct NodeEntry {
    /// Node record info.
    record: NodeRecord,
    /// Timestamp of last pong.
    last_seen: Instant,
    /// Last enr seq we retrieved via a ENR request.
    last_enr_seq: Option<u64>,
    /// `ForkId` if retrieved via ENR requests.
    fork_id: Option<ForkId>,
    /// Counter for failed _consecutive_ findNode requests.
    find_node_failures: u8,
    /// Whether the endpoint of the peer is proven.
    has_endpoint_proof: bool,
    /// Whether the node itself announced the stored TCP port.
    tcp_announced: bool,
}

// === impl NodeEntry ===

impl NodeEntry {
    /// Creates a new, unpopulated entry
    fn new(record: NodeRecord) -> Self {
        Self {
            record,
            last_seen: Instant::now(),
            last_enr_seq: None,
            fork_id: None,
            find_node_failures: 0,
            has_endpoint_proof: false,
            tcp_announced: false,
        }
    }

    #[cfg(test)]
    fn new_proven(record: NodeRecord) -> Self {
        let mut node = Self::new(record);
        node.has_endpoint_proof = true;
        node
    }

    /// Marks the entry with an established proof and resets the consecutive failure counter.
    const fn establish_proof(&mut self) {
        self.has_endpoint_proof = true;
        self.find_node_failures = 0;
    }

    /// Returns true if the tracked find node failures exceed the max amount
    const fn exceeds_find_node_failures(&self, max_failures: u8) -> bool {
        self.find_node_failures >= max_failures
    }

    /// Updates the last timestamp and sets the enr seq
    fn update_with_enr(&mut self, last_enr_seq: Option<u64>) -> Option<u64> {
        // A newer ENR can change the fork ID even when only the port appears to change.
        if last_enr_seq > self.last_enr_seq {
            self.fork_id = None;
        }
        self.update_now(|s| std::mem::replace(&mut s.last_enr_seq, last_enr_seq))
    }

    /// Increases the failed request counter
    const fn inc_failed_request(&mut self) {
        self.find_node_failures += 1;
    }

    /// Updates the last timestamp and sets the enr seq
    fn update_with_fork_id(&mut self, fork_id: Option<ForkId>) -> Option<ForkId> {
        self.update_now(|s| std::mem::replace(&mut s.fork_id, fork_id))
    }

    /// Updates the `last_seen` timestamp and calls the closure
    fn update_now<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.last_seen = Instant::now();
        f(self)
    }

    // Takes the TCP port from a ping sent from the stored endpoint of a node with a fresh endpoint
    // proof. Returns the record on first confirmation or change. Port 0 means the node doesn't
    // listen, so it's ignored.
    fn update_tcp_port(&mut self, ping: &NodeRecord) -> Option<NodeRecord> {
        // IPv4 and IPv4-mapped IPv6 addresses can represent the same UDP endpoint.
        let is_stored_endpoint = self.record.udp_port == ping.udp_port &&
            self.record.address.to_canonical() == ping.address.to_canonical();
        if !is_stored_endpoint ||
            ping.tcp_port == 0 ||
            (self.tcp_announced && self.record.tcp_port == ping.tcp_port)
        {
            return None
        }
        self.tcp_announced = true;
        self.record.tcp_port = ping.tcp_port;
        Some(self.record)
    }

    // Takes the TCP port for the stored IP family from the signed ENR of a node with an endpoint
    // proof, if the response came from the stored endpoint. The ENR proves the port only, not the
    // IP. Returns the record on first confirmation or change of a non-zero TCP port for that
    // family.
    fn update_tcp_port_from_enr(
        &mut self,
        enr: &Enr<SecretKey>,
        remote_addr: SocketAddr,
    ) -> Option<NodeRecord> {
        // IPv4 and IPv4-mapped IPv6 addresses can represent the same UDP endpoint.
        let is_stored_endpoint = self.record.udp_port == remote_addr.port() &&
            self.record.address.to_canonical() == remote_addr.ip().to_canonical();
        if !self.has_endpoint_proof || !is_stored_endpoint {
            return None
        }
        // The `tcp` key also applies to IPv6 when the ENR has no `tcp6` key.
        let tcp_port = if self.record.address.to_canonical().is_ipv4() {
            enr.tcp4()
        } else {
            enr.tcp6().or_else(|| enr.tcp4())
        }
        .filter(|port| *port != 0 && !(self.tcp_announced && self.record.tcp_port == *port))?;
        self.tcp_announced = true;
        self.record.tcp_port = tcp_port;
        Some(self.record)
    }
}

// === impl NodeEntry ===

impl NodeEntry {
    /// Returns true if the node should be re-pinged.
    fn is_expired(&self) -> bool {
        self.last_seen.elapsed() > (ENDPOINT_PROOF_EXPIRATION / 2)
    }
}

/// Represents why a ping is issued
#[derive(Debug)]
enum PingReason {
    /// Initial ping to a previously unknown peer that was inserted into the table.
    InitialInsert,
    /// A ping to a peer to establish a bond (endpoint proof).
    EstablishBond,
    /// Re-ping a peer.
    RePing,
    /// Part of a lookup to ensure endpoint is proven before we can send a `FindNode` request.
    Lookup(NodeRecord, LookupContext),
    /// Ping to a new peer whose bucket is full, announced as
    /// [`DiscoveryUpdate::DiscoveredAtCapacity`] once the pong proves its endpoint.
    AtCapacity { from_ping: bool },
}

/// Represents node related updates state changes in the underlying node table
#[derive(Debug, Clone)]
pub enum DiscoveryUpdate {
    /// A new node was discovered _and_ added to the table.
    Added(NodeRecord),
    /// A new node with a proven endpoint was discovered but _not_ added to the table because it
    /// is currently full.
    DiscoveredAtCapacity(NodeRecord),
    /// Received a [`ForkId`] via EIP-868 for the given [`NodeRecord`].
    EnrForkId(NodeRecord, ForkId),
    /// A proven node confirmed its TCP port in a ping from its stored endpoint or in its signed
    /// ENR.
    Updated(NodeRecord),
    /// Node that was removed from the table
    Removed(PeerId),
    /// A series of updates
    Batch(Vec<Self>),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{create_discv4, create_discv4_with_config, rng_endpoint, rng_record};
    use alloy_primitives::hex;
    use alloy_rlp::{Decodable, Encodable};
    use rand::Rng;
    use reth_ethereum_forks::{EnrForkIdEntry, ForkHash};
    use reth_net_banlist::BanList;
    use reth_network_peers::mainnet_nodes;
    use std::{future::poll_fn, net::Ipv6Addr};

    /// Fills the farthest bucket, which half of all ids map to, and returns a new id in it.
    fn full_bucket_peer(service: &mut Discv4Service) -> PeerId {
        loop {
            let id = PeerId::random();
            let key = kad_key(id);
            if service.kbuckets.get_index(&key) != Some(u8::MAX as usize) {
                continue
            }
            if service.kbuckets.get_bucket(&key).unwrap().num_entries() == MAX_NODES_PER_BUCKET {
                return id
            }
            insert_proven_node(service, NodeRecord::new("10.2.0.1:30303".parse().unwrap(), id));
        }
    }

    /// Removes a node from the farthest bucket, so that bucket has room for one more.
    fn free_farthest_bucket_slot(service: &mut Discv4Service) {
        let id = service
            .kbuckets
            .iter_ref()
            .map(|entry| entry.node.value.record.id)
            .find(|id| service.kbuckets.get_index(&kad_key(*id)) == Some(u8::MAX as usize))
            .unwrap();
        assert!(service.remove_node(id));
    }

    // Fills `pending` ping slots and the queue, first with a bond ping to another port of `proven`.
    fn queue_wrong_port_bond(service: &mut Discv4Service, proven: NodeRecord, pending: usize) {
        insert_proven_node(service, proven);
        for _ in 0..pending {
            insert_initial_ping(service, NodeRecord { id: PeerId::random(), ..proven });
        }
        service.try_ping(proven.with_udp_port(30304), PingReason::EstablishBond);
        for _ in 1..MAX_QUEUED_PINGS {
            service
                .try_ping(NodeRecord { id: PeerId::random(), ..proven }, PingReason::InitialInsert);
        }
        assert_eq!(service.queued_pings.len(), MAX_QUEUED_PINGS);
    }

    // Fills the ping slots that are not reserved for lookups and proven endpoints.
    fn fill_unreserved_pings(service: &mut Discv4Service) {
        for _ in 0..MAX_NODES_PING - RESERVED_PINGS {
            insert_initial_ping(service, rng_record(&mut rand::rng()));
        }
    }

    #[reth_concurrency::test]
    async fn test_duplicate_packet_rejected_without_decoding() {
        let secret_key = SecretKey::new(&mut rand::rng());
        let local_id = pk2id(&secret_key.public_key());
        let (tx, mut rx) = mpsc::channel(16);
        let mut handler = IngressHandler::new(tx, local_id);

        let remote_key = SecretKey::new(&mut rand::rng());
        let msg = Message::Ping(Ping {
            from: rng_endpoint(&mut rand::rng()),
            to: rng_endpoint(&mut rand::rng()),
            expire: u64::MAX,
            enr_sq: None,
        });
        let (packet, hash) = msg.encode(&remote_key);
        let src = SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1).to_ipv6_mapped(), 30303));

        handler.handle_packet(&packet, src).await;
        assert!(matches!(rx.try_recv(), Ok(IngressEvent::Packet(_, _))));

        // Replays from the same IP are dropped regardless of address representation or port.
        for duplicate_src in [src, SocketAddr::from(([10, 0, 0, 1], 40404))] {
            handler.handle_packet(&packet, duplicate_src).await;
            assert_matches::assert_matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        }
        assert!(handler.cache.contains_packet(hash, src.ip()));
    }

    #[reth_concurrency::test]
    async fn test_undecodable_packet_does_not_poison_cache() {
        let secret_key = SecretKey::new(&mut rand::rng());
        let local_id = pk2id(&secret_key.public_key());
        let (tx, mut rx) = mpsc::channel(16);
        let mut handler = IngressHandler::new(tx, local_id);

        let remote_key = SecretKey::new(&mut rand::rng());
        let msg = Message::Ping(Ping {
            from: rng_endpoint(&mut rand::rng()),
            to: rng_endpoint(&mut rand::rng()),
            expire: u64::MAX,
            enr_sq: None,
        });
        let (packet, hash) = msg.encode(&remote_key);
        let src = "10.0.0.1:30303".parse().unwrap();

        // a packet carrying the right hash prefix but a corrupt body must not be remembered,
        // otherwise it could be used to suppress the real packet
        let mut forged = packet.to_vec();
        let last = forged.len() - 1;
        forged[last] ^= 0xff;
        handler.handle_packet(&forged, src).await;
        assert!(matches!(rx.try_recv(), Ok(IngressEvent::BadPacket(..))));
        assert!(!handler.cache.contains_packet(hash, src.ip()));

        // so the genuine packet still gets through
        handler.handle_packet(&packet, src).await;
        assert!(matches!(rx.try_recv(), Ok(IngressEvent::Packet(_, _))));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_ip_counters_are_bounded() {
        let mut cache = ReceiveCache::default();
        let tick = MAX_INCOMING_PACKETS_PER_MINUTE_BY_IP / 2;
        let limit = MAX_TRACKED_INCOMING_IPS;
        let ip = |i: u32| IpAddr::from(Ipv4Addr::from(i));

        // one IP goes over the rate limit
        let busy = ip(0);
        for _ in 0..=MAX_INCOMING_PACKETS_PER_MINUTE_BY_IP {
            cache.inc_ip(busy);
        }

        // distinct IPs fill the cache up to the limit
        for i in 1..limit {
            assert_eq!(cache.inc_ip(ip(i)), 1);
        }
        assert_eq!(cache.ip_messages.len(), limit as usize);

        // a packet from the busy IP makes it the most recently seen one, so further distinct IPs
        // drop the counters of the oldest IPs and not the counter of the busy IP
        let busy_count = MAX_INCOMING_PACKETS_PER_MINUTE_BY_IP + 1;
        assert_eq!(cache.inc_ip(busy), busy_count);
        for i in limit..limit + 2 {
            assert_eq!(cache.inc_ip(ip(i)), 1);
        }
        assert_eq!(cache.ip_messages.len(), limit as usize);
        assert_eq!(cache.ip_messages.peek(&ip(1)), None);
        assert_eq!(cache.ip_messages.peek(&ip(2)), None);
        assert_eq!(cache.ip_messages.peek(&busy), Some(&busy_count));

        // a tick lowers the counters and forgets the IPs that sent less than a tick
        cache.tick_ips(tick);
        assert_eq!(cache.ip_messages.len(), 1);
        assert_eq!(cache.ip_messages.peek(&busy), Some(&(busy_count - tick)));

        // a tick keeps the order of the IPs that stay
        let other = ip(1);
        for _ in 0..tick {
            cache.inc_ip(other);
        }
        cache.inc_ip(busy);
        cache.tick_ips(tick);
        assert_eq!(cache.ip_messages.peek_oldest(), Some((&other, &0)));
        assert_eq!(cache.ip_messages.peek_newest(), Some((&busy, &(busy_count + 1 - 2 * tick))));
    }

    #[reth_concurrency::test]
    async fn test_configured_enr_forkid_entry() {
        let fork: ForkId = ForkId { hash: ForkHash([220, 233, 108, 45]), next: 0u64 };
        let mut disc_conf = Discv4Config::default();
        disc_conf.add_eip868_pair("eth", EnrForkIdEntry::from(fork));
        let (_discv4, service) = create_discv4_with_config(disc_conf).await;
        let eth = service.local_eip_868_enr.get_raw_rlp(b"eth").unwrap();
        let fork_entry_id = EnrForkIdEntry::decode(&mut &eth[..]).unwrap();

        let raw: [u8; 8] = [0xc7, 0xc6, 0x84, 0xdc, 0xe9, 0x6c, 0x2d, 0x80];
        let decoded = EnrForkIdEntry::decode(&mut &raw[..]).unwrap();
        let expected = EnrForkIdEntry {
            fork_id: ForkId { hash: ForkHash([0xdc, 0xe9, 0x6c, 0x2d]), next: 0 },
        };
        assert_eq!(expected, fork_entry_id);
        assert_eq!(expected, decoded);
    }

    #[reth_concurrency::test]
    async fn test_secondary_advertised_ip_in_enr() {
        let (Ok(secondary), Ok(secondary2)) =
            (UdpSocket::bind("[::1]:0").await, UdpSocket::bind("[::1]:0").await)
        else {
            // no IPv6 loopback on this host
            return;
        };
        let mut rng = rand::rng();
        let (secret_key, pk) = secp256k1::generate_keypair(&mut rng);
        let local_enr = NodeRecord {
            address: Ipv4Addr::LOCALHOST.into(),
            tcp_port: 30303,
            udp_port: 30303,
            id: pk2id(&pk),
        };

        let ip6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let config = Discv4Config::builder().secondary_advertised_ip(ip6.into()).build();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (_discv4, service, _ingress) =
            Discv4::bind_shared(socket, Some(Arc::new(secondary)), local_enr, secret_key, config)
                .unwrap();

        let enr = &service.local_eip_868_enr;
        assert_eq!(enr.ip6(), Some(ip6));
        assert_eq!(enr.udp6(), Some(service.local_node_record.udp_port));
        assert_eq!(enr.tcp6(), Some(service.local_node_record.tcp_port));

        // an unspecified secondary is normalized away even with a secondary socket
        let config =
            Discv4Config::builder().secondary_advertised_ip(Ipv6Addr::UNSPECIFIED.into()).build();
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let (_discv4, service, _ingress) =
            Discv4::bind_shared(socket, Some(Arc::new(secondary2)), local_enr, secret_key, config)
                .unwrap();

        let enr = &service.local_eip_868_enr;
        assert_eq!(enr.ip6(), None);
        assert_eq!(enr.udp6(), None);
        assert_eq!(enr.tcp6(), None);
    }

    #[reth_concurrency::test]
    async fn test_secondary_advertised_ip_requires_secondary_socket() {
        let ip6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let config = Discv4Config::builder().secondary_advertised_ip(ip6.into()).build();
        let (_discv4, service) = create_discv4_with_config(config).await;

        let enr = &service.local_eip_868_enr;
        assert_eq!(enr.ip6(), None);
        assert_eq!(enr.udp6(), None);
        assert_eq!(enr.tcp6(), None);
    }

    #[reth_concurrency::test]
    async fn test_external_ip_completes_unspecified_enr_endpoint() {
        let mut rng = rand::rng();
        let socket: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let (secret_key, pk) = secp256k1::generate_keypair(&mut rng);
        let local_enr = NodeRecord {
            address: Ipv4Addr::UNSPECIFIED.into(),
            tcp_port: 30303,
            udp_port: 30303,
            id: pk2id(&pk),
        };
        let (_discv4, mut service) =
            Discv4::bind(socket, local_enr, secret_key, Default::default()).await.unwrap();

        let udp_port = service.local_node_record.udp_port;
        let enr = &service.local_eip_868_enr;
        assert_eq!(enr.ip4(), None);
        assert_eq!(enr.udp4(), Some(udp_port));
        assert_eq!(enr.tcp4(), Some(30303));

        let external_ip: Ipv4Addr = "1.2.3.4".parse().unwrap();
        service.set_external_ip_addr(external_ip.into());

        let enr = &service.local_eip_868_enr;
        assert_eq!(enr.ip4(), Some(external_ip));
        assert_eq!(enr.udp4(), Some(udp_port));
        assert_eq!(enr.tcp4(), Some(30303));
    }

    #[reth_concurrency::test]
    async fn test_send_loop_routes_by_destination_family() {
        let (Ok(secondary), Ok(sink6)) =
            (UdpSocket::bind("[::1]:0").await, UdpSocket::bind("[::1]:0").await)
        else {
            // no IPv6 loopback on this host
            return;
        };
        let primary = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let sink4 = UdpSocket::bind("127.0.0.1:0").await.unwrap();

        let (tx, rx) = mpsc::channel(8);
        reth_concurrency::_async::spawn(send_loop(primary, Some(Arc::new(secondary)), true, rx));

        tx.send((Bytes::from_static(b"v4"), sink4.local_addr().unwrap())).await.unwrap();
        tx.send((Bytes::from_static(b"v6"), sink6.local_addr().unwrap())).await.unwrap();

        let mut buf = [0u8; 2];
        let (read, _) = reth_concurrency::_async::time::timeout(
            Duration::from_secs(5),
            sink4.recv_from(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&buf[..read], b"v4");
        let (read, _) = reth_concurrency::_async::time::timeout(
            Duration::from_secs(5),
            sink6.recv_from(&mut buf),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(&buf[..read], b"v6");
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_enr_forkid_entry_decode() {
        let raw: [u8; 8] = [0xc7, 0xc6, 0x84, 0xdc, 0xe9, 0x6c, 0x2d, 0x80];
        let decoded = EnrForkIdEntry::decode(&mut &raw[..]).unwrap();
        let expected = EnrForkIdEntry {
            fork_id: ForkId { hash: ForkHash([0xdc, 0xe9, 0x6c, 0x2d]), next: 0 },
        };
        assert_eq!(expected, decoded);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_enr_forkid_entry_encode() {
        let original = EnrForkIdEntry {
            fork_id: ForkId { hash: ForkHash([0xdc, 0xe9, 0x6c, 0x2d]), next: 0 },
        };
        let expected: [u8; 8] = [0xc7, 0xc6, 0x84, 0xdc, 0xe9, 0x6c, 0x2d, 0x80];
        let mut encoded = Vec::with_capacity(expected.len());
        original.encode(&mut encoded);
        assert_eq!(&expected[..], encoded.as_slice());
    }

    #[reth_concurrency::test]
    async fn test_request_enr_of_proven_node() {
        reth_tracing::init_test_tracing();
        let mut rng = rand::rng();
        let (_discv4, mut service) = create_discv4().await;

        let id = PeerId::random();
        let addr: SocketAddr = (Ipv4Addr::new(10, 0, 0, 1), DEFAULT_DISCOVERY_PORT).into();
        let mut entry = NodeEntry::new_proven(NodeRecord::new(addr, id));
        entry.last_enr_seq = Some(1);
        let _ = service.kbuckets.insert_or_update(
            &kad_key(id),
            entry,
            NodeStatus {
                direction: ConnectionDirection::Outgoing,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );
        service.received_pongs.on_pong(id, addr.ip());
        let ping = |service: &Discv4Service, rng: &mut rand::rngs::ThreadRng| Ping {
            from: rng_endpoint(rng),
            to: rng_endpoint(rng),
            expire: service.ping_expiration(),
            enr_sq: Some(2),
        };

        // the node announces a newer record.
        service.on_ping(ping(&service, &mut rng), addr, id, B256::random());
        assert!(service.pending_enr_requests.contains_key(&id));

        // the request goes unanswered, so the next ping has to ask again.
        service.evict_expired_requests(Instant::now() + service.config.enr_expiration * 2);
        assert!(!service.pending_enr_requests.contains_key(&id));
        service.on_ping(ping(&service, &mut rng), addr, id, B256::random());
        assert!(service.pending_enr_requests.contains_key(&id));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_local_rotator() {
        let id = PeerId::random();
        let mut rotator = LookupTargetRotator::local_only();
        assert_eq!(rotator.next(&id), id);
        assert_eq!(rotator.next(&id), id);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_rotator() {
        let id = PeerId::random();
        let mut rotator = LookupTargetRotator::default();
        assert_eq!(rotator.next(&id), id);
        assert_ne!(rotator.next(&id), id);
        assert_ne!(rotator.next(&id), id);
        assert_ne!(rotator.next(&id), id);
        assert_eq!(rotator.next(&id), id);
    }

    #[reth_concurrency::test]
    async fn test_ping_establishes_bond_per_ip() {
        for (primary, secondary) in
            [("127.0.0.1:30303", "[::1]:30303"), ("[::1]:30303", "127.0.0.1:30303")]
        {
            for initial_ping_pending in [false, true] {
                let (_, mut service) = create_discv4().await;
                let (egress, mut packets) = mpsc::channel(16);
                service.egress = egress;
                let primary = NodeRecord::new(primary.parse().unwrap(), PeerId::random());
                let secondary = NodeRecord::new(secondary.parse().unwrap(), primary.id);
                service.add_node(primary);
                let pong = Pong {
                    to: service.local_node_record.into(),
                    echo: service.pending_pings[&primary.id].echo_hash,
                    expire: service.ping_expiration(),
                    enr_sq: None,
                };
                if !initial_ping_pending {
                    service.on_pong(pong.clone(), primary.udp_addr(), primary.id);
                }

                let ping = Ping {
                    from: secondary.into(),
                    to: service.local_node_record.into(),
                    expire: service.ping_expiration(),
                    enr_sq: None,
                };
                service.on_ping(ping.clone(), secondary.udp_addr(), secondary.id, B256::random());
                if initial_ping_pending {
                    assert_eq!(service.queued_pings.len(), 1);
                    service.ping_buffered();
                    assert_eq!(service.queued_pings.len(), 1);
                    service.on_pong(pong, primary.udp_addr(), primary.id);
                    service.ping_buffered();
                }

                assert!(service.has_bond(primary.id, primary.address));
                assert!(!service.has_bond(secondary.id, secondary.address));
                let request = &service.pending_pings[&secondary.id];
                assert_eq!(request.node.address, secondary.address);
                assert!(matches!(request.reason, PingReason::EstablishBond));
                let pong = Pong {
                    to: service.local_node_record.into(),
                    echo: request.echo_hash,
                    expire: service.ping_expiration(),
                    enr_sq: None,
                };
                while packets.try_recv().is_ok() {}
                let find_node =
                    FindNode { id: PeerId::random(), expire: service.ping_expiration() };
                service.on_find_node(find_node, secondary.udp_addr(), secondary.id);
                assert!(packets.try_recv().is_err());

                service.on_pong(pong, secondary.udp_addr(), secondary.id);
                assert!(service.has_bond(primary.id, primary.address));
                assert!(service.has_bond(secondary.id, secondary.address));
                service.on_find_node(find_node, secondary.udp_addr(), secondary.id);
                let (packet, to) = packets.try_recv().unwrap();
                assert_eq!(to, secondary.udp_addr());
                assert!(matches!(Message::decode(&packet).unwrap().msg, Message::Neighbours(_)));

                service.on_ping(ping, secondary.udp_addr(), secondary.id, B256::random());
                assert!(service.pending_pings.is_empty());
                assert!(service.queued_pings.is_empty());
            }
        }
    }

    #[reth_concurrency::test]
    async fn test_neighbours_exclude_unproven_nodes() {
        let (_, mut service) = create_discv4().await;
        let (egress, mut packets) = mpsc::channel(16);
        service.egress = egress;
        let proven = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        insert_proven_node(&mut service, proven);

        // An incoming ping inserts its sender before the endpoint proof completes.
        let unproven = NodeRecord::new("127.0.0.2:30303".parse().unwrap(), PeerId::random());
        let ping = Ping {
            from: unproven.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: None,
        };
        service.on_ping(ping, unproven.udp_addr(), unproven.id, B256::random());
        assert_eq!(service.on_entry(unproven.id, |entry| entry.has_endpoint_proof), Some(false));
        while packets.try_recv().is_ok() {}

        let find_node = FindNode { id: unproven.id, expire: service.ping_expiration() };
        service.on_find_node(find_node, proven.udp_addr(), proven.id);
        let (packet, to) = packets.try_recv().unwrap();
        assert_eq!(to, proven.udp_addr());
        let Message::Neighbours(neighbours) = Message::decode(&packet).unwrap().msg else {
            panic!("expected a neighbours packet")
        };
        assert_eq!(neighbours.nodes, vec![proven]);
    }

    #[reth_concurrency::test]
    async fn test_ping_advertises_tcp_port_per_family() {
        let (_, mut service) = create_discv4().await;
        let (egress, mut packets) = mpsc::channel(16);
        service.egress = egress;
        service.local_node_record.tcp_port = 30303;
        service.local_eip_868_enr.set_tcp4(30303, &service.secret_key).unwrap();

        for (tcp6, expected_tcp6) in [(None, 0), (Some(30304), 30304), (Some(0), 0)] {
            if let Some(port) = tcp6 {
                service.local_eip_868_enr.set_tcp6(port, &service.secret_key).unwrap();
            }
            for (addr, expected) in [("127.0.0.1:30303", 30303), ("[::1]:30303", expected_tcp6)] {
                let record = NodeRecord::new(addr.parse().unwrap(), PeerId::random());
                service.send_ping(record, PingReason::InitialInsert);
                let (packet, to) = packets.try_recv().unwrap();
                assert_eq!(to, record.udp_addr());
                let Message::Ping(ping) = Message::decode(&packet).unwrap().msg else {
                    panic!("expected ping");
                };
                assert_eq!(ping.from.tcp_port, expected);
            }
        }
    }

    #[reth_concurrency::test]
    async fn proven_renewal_supersedes_queued_wrong_port() {
        let (_, mut service) = create_discv4().await;
        let proven = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        queue_wrong_port_bond(&mut service, proven, MAX_NODES_PING - RESERVED_PINGS);

        // The renewal takes a reserved slot and drops the queued wrong-port ping.
        service.try_ping(proven, PingReason::EstablishBond);
        assert_eq!(service.pending_pings[&proven.id].node, proven);
        assert_eq!(service.queued_pings.len(), MAX_QUEUED_PINGS - 1);
        assert!(service.queued_pings.iter().all(|(node, _)| node.id != proven.id));
    }

    #[reth_concurrency::test]
    async fn queued_proven_renewal_supersedes_wrong_port() {
        let (_, mut service) = create_discv4().await;
        let proven = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        queue_wrong_port_bond(&mut service, proven, MAX_NODES_PING);

        // Another port and a repeated renewal must leave the proven endpoint queued once.
        service.try_ping(proven, PingReason::EstablishBond);
        service.try_ping(proven.with_udp_port(30304), PingReason::EstablishBond);
        service.try_ping(proven, PingReason::EstablishBond);
        assert_eq!(service.queued_pings.len(), MAX_QUEUED_PINGS);

        let completed = *service.pending_pings.keys().next().unwrap();
        service.pending_pings.remove(&completed);
        service.ping_buffered();
        assert_eq!(service.pending_pings[&proven.id].node, proven);
        assert_eq!(service.queued_pings.len(), MAX_QUEUED_PINGS - 1);
        assert!(service.queued_pings.iter().all(|(node, _)| node.id != proven.id));
    }

    #[reth_concurrency::test]
    async fn test_pending_ping() {
        let (_, mut service) = create_discv4().await;
        let mut updates = service.update_stream().into_inner();

        let local_addr = service.local_addr();
        // Inserted first, so it is a bucket member and not the pending node.
        let proven = NodeRecord::new(local_addr, PeerId::random());
        insert_proven_node(&mut service, proven);

        let mut num_inserted = 0;
        loop {
            let node = NodeRecord::new(local_addr, PeerId::random());
            if service.add_node(node) {
                num_inserted += 1;
                assert!(service.pending_pings.contains_key(&node.id));
                assert_eq!(service.pending_pings.len(), num_inserted);
                if num_inserted == MAX_NODES_PING - RESERVED_PINGS {
                    break
                }
            }
        }

        // Unreserved slots are full, insert into `queued_pings`.
        num_inserted = 0;
        for _ in 0..MAX_NODES_PING {
            let node = NodeRecord::new(local_addr, PeerId::random());
            if service.add_node(node) {
                num_inserted += 1;
                assert!(!service.pending_pings.contains_key(&node.id));
                assert_eq!(service.pending_pings.len(), MAX_NODES_PING - RESERVED_PINGS);
                assert_eq!(service.queued_pings.len(), num_inserted);
            }
        }

        // With the queue full too, the ping is dropped and so is the unproven node.
        while service.queued_pings.len() < MAX_QUEUED_PINGS {
            service.add_node(NodeRecord::new(local_addr, PeerId::random()));
        }
        let node = loop {
            let node = NodeRecord::new(local_addr, PeerId::random());
            if service.add_node(node) {
                break node
            }
        };
        assert_eq!(service.queued_pings.len(), MAX_QUEUED_PINGS);
        assert_eq!(service.on_entry(node.id, |_| ()), None);

        let (queued, _) = service.queued_pings[0];
        service.try_ping(
            NodeRecord { address: Ipv6Addr::LOCALHOST.into(), ..queued },
            PingReason::EstablishBond,
        );
        assert!(service.on_entry(queued.id, |_| ()).is_some());

        while service.pending_pings.len() < MAX_NODES_PING {
            service.send_ping(rng_record(&mut rand::rng()), PingReason::InitialInsert);
        }
        service.try_ping(proven, PingReason::RePing);
        assert!(!service.has_ping(&proven.id));
        assert!(service.on_entry(proven.id, |_| ()).is_some());
        assert!(updates.try_recv().is_err());
    }

    #[reth_concurrency::test]
    async fn reserved_pings_admit_lookups() {
        let (_, mut service) = create_discv4().await;
        fill_unreserved_pings(&mut service);

        let lookup = NodeRecord::new("127.0.0.2:30303".parse().unwrap(), PeerId::random());
        let ctx = LookupContext::new(kad_key(PeerId::random()), [], None);
        service.try_ping(lookup, PingReason::Lookup(lookup, ctx));
        assert!(service.pending_pings.contains_key(&lookup.id));
    }

    #[reth_concurrency::test]
    async fn lookups_leave_reserved_pings_for_proven_renewals() {
        let (_, mut service) = create_discv4().await;
        let renewal = NodeRecord::new("127.0.0.3:30303".parse().unwrap(), PeerId::random());
        insert_proven_node(&mut service, renewal);
        fill_unreserved_pings(&mut service);

        // Lookup pings to unproven `Neighbours` records take only half the reserved slots.
        let ctx = LookupContext::new(kad_key(PeerId::random()), [], None);
        for _ in 0..RESERVED_PINGS {
            let lookup = rng_record(&mut rand::rng());
            service.try_ping(lookup, PingReason::Lookup(lookup, ctx.clone()));
        }
        assert_eq!(service.pending_pings.len(), MAX_NODES_PING - RESERVED_PINGS / 2);
        assert_eq!(service.queued_pings.len(), RESERVED_PINGS / 2);

        service.try_ping(renewal, PingReason::RePing);
        assert!(matches!(service.pending_pings[&renewal.id].reason, PingReason::RePing));
    }

    #[reth_concurrency::test]
    async fn proven_renewal_supersedes_queued_wrong_port_lookup() {
        let (_, mut service) = create_discv4().await;
        let renewal = NodeRecord::new("127.0.0.3:30303".parse().unwrap(), PeerId::random());
        insert_proven_node(&mut service, renewal);
        for _ in 0..MAX_NODES_PING - RESERVED_PINGS / 2 {
            insert_initial_ping(&mut service, rng_record(&mut rand::rng()));
        }

        // A `Neighbours` record advertises another port for the proven peer.
        let lookup = renewal.with_udp_port(30304);
        let ctx = LookupContext::new(kad_key(PeerId::random()), [], None);
        service.try_ping(lookup, PingReason::Lookup(lookup, ctx));
        assert_eq!(service.queued_pings.len(), 1);

        service.try_ping(renewal, PingReason::RePing);
        assert_eq!(service.pending_pings[&renewal.id].node, renewal);
        assert!(matches!(service.pending_pings[&renewal.id].reason, PingReason::RePing));
        assert!(service.queued_pings.is_empty());
    }

    #[reth_concurrency::test]
    async fn dropped_renewal_keeps_queued_bond_ping() {
        let (_, mut service) = create_discv4().await;
        let proven = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        queue_wrong_port_bond(&mut service, proven, MAX_NODES_PING);
        let ctx = LookupContext::new(kad_key(PeerId::random()), [], None);
        service.pending_find_nodes.insert(proven.id, FindNodeRequest::new(ctx, proven.address));

        // A `FindNode` is in flight, so the renewal is dropped and the bond ping stays queued.
        service.try_ping(proven, PingReason::RePing);
        assert_eq!(service.queued_pings.len(), MAX_QUEUED_PINGS);
        assert!(service.queued_pings.iter().any(|(node, reason)| {
            *node == proven.with_udp_port(30304) && matches!(reason, PingReason::EstablishBond)
        }));
    }

    #[reth_concurrency::test]
    async fn reserved_pings_admit_proven_renewals() {
        // The proven endpoint may be stored as IPv4-mapped IPv6.
        for stored in ["127.0.0.3:30303", "[::ffff:127.0.0.3]:30303"] {
            let (_, mut service) = create_discv4().await;
            let renewal = NodeRecord::new(stored.parse().unwrap(), PeerId::random());
            insert_proven_node(&mut service, renewal);
            fill_unreserved_pings(&mut service);

            // Its node id at an endpoint it never proved gets no reserved slot.
            let other = NodeRecord::new("127.0.0.4:30303".parse().unwrap(), renewal.id);
            service.try_ping(other, PingReason::EstablishBond);
            assert!(!service.pending_pings.contains_key(&renewal.id));

            // Its bond lapsed and it pings us from the endpoint it proved.
            service.received_pongs = PongTable::default();
            let ping = Ping {
                from: renewal.into(),
                to: service.local_node_record.into(),
                expire: service.ping_expiration(),
                enr_sq: None,
            };
            service.on_ping(ping, renewal.udp_addr(), renewal.id, B256::random());
            assert!(matches!(service.pending_pings[&renewal.id].reason, PingReason::EstablishBond));
        }
    }

    #[reth_concurrency::test]
    async fn ping_buffered_keeps_unreserved_pings_queued() {
        let (_, mut service) = create_discv4().await;
        fill_unreserved_pings(&mut service);
        for _ in 0..2 {
            service.try_ping(rng_record(&mut rand::rng()), PingReason::InitialInsert);
        }
        let queued = service.queued_pings.iter().map(|(node, _)| node.id).collect::<Vec<_>>();

        // Draining the queue sends a queued lookup and leaves the other pings queued in place.
        let lookup = NodeRecord::new("127.0.0.5:30303".parse().unwrap(), PeerId::random());
        let ctx = LookupContext::new(kad_key(PeerId::random()), [], None);
        service.queued_pings.insert(1, (lookup, PingReason::Lookup(lookup, ctx)));
        service.ping_buffered();
        assert!(service.pending_pings.contains_key(&lookup.id));
        assert_eq!(
            service.queued_pings.iter().map(|(node, _)| node.id).collect::<Vec<_>>(),
            queued
        );
    }

    // Bootstraps with mainnet boot nodes
    #[reth_concurrency::test(flavor = "multi_thread")]
    #[ignore]
    async fn test_mainnet_lookup() {
        reth_tracing::init_test_tracing();
        let fork_id = ForkId { hash: ForkHash(hex!("743f3d89")), next: 16191202 };

        let all_nodes = mainnet_nodes();
        let config = Discv4Config::builder()
            .add_boot_nodes(all_nodes)
            .lookup_interval(Duration::from_secs(1))
            .add_eip868_pair("eth", fork_id)
            .build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        let mut updates = service.update_stream();

        let _handle = service.spawn();

        let mut table = HashMap::new();
        while let Some(update) = updates.next().await {
            match update {
                DiscoveryUpdate::EnrForkId(record, fork_id) => {
                    println!("{record:?}, {fork_id:?}");
                }
                DiscoveryUpdate::Added(record) => {
                    table.insert(record.id, record);
                }
                DiscoveryUpdate::Removed(id) => {
                    table.remove(&id);
                }
                _ => {}
            }
            println!("total peers {}", table.len());
        }
    }

    #[reth_concurrency::test]
    async fn test_mapped_ipv4() {
        reth_tracing::init_test_tracing();
        let mut rng = rand::rng();
        let config = Discv4Config::builder().build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        let v4: Ipv4Addr = "0.0.0.0".parse().unwrap();
        let v6 = v4.to_ipv6_mapped();
        let addr: SocketAddr = (v6, DEFAULT_DISCOVERY_PORT).into();

        let ping = Ping {
            from: rng_endpoint(&mut rng),
            to: rng_endpoint(&mut rng),
            expire: service.ping_expiration(),
            enr_sq: Some(rng.random()),
        };

        let id = PeerId::random();
        service.on_ping(ping, addr, id, B256::random());

        let key = kad_key(id);
        match service.kbuckets.entry(&key) {
            BucketEntry::Present(entry, _) => {
                let node_addr = entry.value().record.address;
                assert!(node_addr.is_ipv4());
                assert_eq!(node_addr, IpAddr::from(v4));
            }
            _ => unreachable!(),
        };
    }

    #[reth_concurrency::test]
    async fn test_respect_ping_expiration() {
        reth_tracing::init_test_tracing();
        let mut rng = rand::rng();
        let config = Discv4Config::builder().build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        let v4: Ipv4Addr = "0.0.0.0".parse().unwrap();
        let v6 = v4.to_ipv6_mapped();
        let addr: SocketAddr = (v6, DEFAULT_DISCOVERY_PORT).into();

        let ping = Ping {
            from: rng_endpoint(&mut rng),
            to: rng_endpoint(&mut rng),
            expire: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 1,
            enr_sq: Some(rng.random()),
        };

        let id = PeerId::random();
        service.on_ping(ping, addr, id, B256::random());

        let key = kad_key(id);
        match service.kbuckets.entry(&key) {
            BucketEntry::Absent(_) => {}
            _ => unreachable!(),
        };
    }

    #[reth_concurrency::test]
    async fn test_single_lookups() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().build();
        let (_discv4, mut service) = create_discv4_with_config(config.clone()).await;

        let id = PeerId::random();
        let key = kad_key(id);
        let record = NodeRecord::new("0.0.0.0:0".parse().unwrap(), id);

        let _ = service.kbuckets.insert_or_update(
            &key,
            NodeEntry::new_proven(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );

        service.lookup_self();
        assert_eq!(service.pending_find_nodes.len(), 1);

        poll_fn(|cx| {
            let _ = service.poll(cx);
            assert_eq!(service.pending_find_nodes.len(), 1);

            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_on_neighbours_recursive_lookup() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().build();
        let (_discv4, mut service) = create_discv4_with_config(config.clone()).await;
        let (_discv4, mut service2) = create_discv4_with_config(config).await;

        let id = PeerId::random();
        let key = kad_key(id);
        let record = NodeRecord::new("0.0.0.0:0".parse().unwrap(), id);

        let _ = service.kbuckets.insert_or_update(
            &key,
            NodeEntry::new_proven(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );
        // Needed in this test to populate self.pending_find_nodes for as a prereq to a valid
        // on_neighbours request
        service.lookup_self();
        assert_eq!(service.pending_find_nodes.len(), 1);

        poll_fn(|cx| {
            let _ = service.poll(cx);
            assert_eq!(service.pending_find_nodes.len(), 1);

            Poll::Ready(())
        })
        .await;

        let expiry = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() +
            10000000000000;
        let msg = Neighbours { nodes: vec![service2.local_node_record], expire: expiry };
        service.on_neighbours(msg, record.tcp_addr(), id);
        // wait for the processed ping
        let event = poll_fn(|cx| service2.poll(cx)).await;
        assert_eq!(event, Discv4Event::Ping);
        // assert that no find_node req has been added here on top of the initial one, since both
        // sides of the endpoint proof is not completed here
        assert_eq!(service.pending_find_nodes.len(), 1);
        // we now wait for PONG
        let event = poll_fn(|cx| service.poll(cx)).await;
        assert_eq!(event, Discv4Event::Pong);
        // Ideally we want to assert against service.pending_lookup.len() here - but because the
        // service2 sends Pong and Ping consecutivley on_ping(), the pending_lookup table gets
        // drained almost immediately - and no way to grab the handle to its intermediary state here
        // :(
        let event = poll_fn(|cx| service.poll(cx)).await;
        assert_eq!(event, Discv4Event::Ping);
        // assert that we've added the find_node req here after both sides of the endpoint proof is
        // done
        assert_eq!(service.pending_find_nodes.len(), 2);
    }

    #[reth_concurrency::test]
    async fn test_no_local_in_closest() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        let target_key = kad_key(PeerId::random());

        let id = PeerId::random();
        let key = kad_key(id);
        let record = NodeRecord::new("0.0.0.0:0".parse().unwrap(), id);

        let _ = service.kbuckets.insert_or_update(
            &key,
            NodeEntry::new(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );

        let closest = service
            .kbuckets
            .closest_values(&target_key)
            .map(|n| n.value.record)
            .take(MAX_NODES_PER_BUCKET)
            .collect::<Vec<_>>();

        assert_eq!(closest.len(), 1);
        assert!(!closest.iter().any(|r| r.id == *service.local_peer_id()));
    }

    #[reth_concurrency::test]
    async fn test_random_lookup() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        let target = PeerId::random();

        let id = PeerId::random();
        let key = kad_key(id);
        let record = NodeRecord::new("0.0.0.0:0".parse().unwrap(), id);

        let _ = service.kbuckets.insert_or_update(
            &key,
            NodeEntry::new_proven(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );

        service.lookup(target);
        assert_eq!(service.pending_find_nodes.len(), 1);

        let ctx = service.pending_find_nodes.values().next().unwrap().lookup_context.clone();

        assert_eq!(ctx.target(), target);
        assert_eq!(ctx.inner.closest_nodes.borrow().len(), 1);

        ctx.add_node(record);
        assert_eq!(ctx.inner.closest_nodes.borrow().len(), 1);
    }

    #[reth_concurrency::test]
    async fn test_reping_on_find_node_failures() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        let target = PeerId::random();

        let id = PeerId::random();
        let key = kad_key(id);
        let record = NodeRecord::new("0.0.0.0:0".parse().unwrap(), id);

        let mut entry = NodeEntry::new_proven(record);
        entry.find_node_failures = u8::MAX;
        let _ = service.kbuckets.insert_or_update(
            &key,
            entry,
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );

        service.lookup(target);
        assert_eq!(service.pending_find_nodes.len(), 0);
        assert_eq!(service.pending_pings.len(), 1);

        service.update_on_pong(record, None);

        service
            .on_entry(record.id, |entry| {
                // reset on pong
                assert_eq!(entry.find_node_failures, 0);
                assert!(entry.has_endpoint_proof);
            })
            .unwrap();
    }

    #[reth_concurrency::test]
    async fn test_service_commands() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().build();
        let (discv4, mut service) = create_discv4_with_config(config).await;

        service.lookup_self();

        let _handle = service.spawn();
        discv4.send_lookup_self();
        let _ = discv4.lookup_self().await;
    }

    #[reth_concurrency::test]
    async fn test_requests_timeout() {
        reth_tracing::init_test_tracing();
        let fork_id = ForkId { hash: ForkHash(hex!("743f3d89")), next: 16191202 };

        let config = Discv4Config::builder()
            .request_timeout(Duration::from_millis(200))
            .ping_expiration(Duration::from_millis(200))
            .lookup_neighbours_expiration(Duration::from_millis(200))
            .add_eip868_pair("eth", fork_id)
            .build();
        let (_disv4, mut service) = create_discv4_with_config(config).await;

        let id = PeerId::random();
        let key = kad_key(id);
        let record = NodeRecord::new("0.0.0.0:0".parse().unwrap(), id);

        let _ = service.kbuckets.insert_or_update(
            &key,
            NodeEntry::new_proven(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );

        service.lookup_self();
        assert_eq!(service.pending_find_nodes.len(), 1);

        let ctx = service.pending_find_nodes.values().next().unwrap().lookup_context.clone();

        service.pending_lookup.insert(record.id, (Instant::now(), ctx));

        assert_eq!(service.pending_lookup.len(), 1);

        let ping = Ping {
            from: service.local_node_record.into(),
            to: record.into(),
            expire: service.ping_expiration(),
            enr_sq: service.enr_seq(),
        };
        let echo_hash = service.send_packet(Message::Ping(ping), record.udp_addr());
        let ping_request = PingRequest {
            sent_at: Instant::now(),
            node: record,
            echo_hash,
            reason: PingReason::InitialInsert,
        };
        service.pending_pings.insert(record.id, ping_request);

        assert_eq!(service.pending_pings.len(), 1);

        reth_concurrency::_async::time::sleep(Duration::from_secs(1)).await;

        poll_fn(|cx| {
            let _ = service.poll(cx);

            assert_eq!(service.pending_find_nodes.len(), 0);
            assert_eq!(service.pending_lookup.len(), 0);
            assert_eq!(service.pending_pings.len(), 0);

            Poll::Ready(())
        })
        .await;
    }

    // sends a PING packet with wrong 'to' field and expects a PONG response.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_check_wrong_to() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().external_ip_resolver(None).build();
        let (_discv4, mut service_1) = create_discv4_with_config(config.clone()).await;
        let (_discv4, mut service_2) = create_discv4_with_config(config).await;

        // ping node 2 with wrong to field
        let mut ping = Ping {
            from: service_1.local_node_record.into(),
            to: service_2.local_node_record.into(),
            expire: service_1.ping_expiration(),
            enr_sq: service_1.enr_seq(),
        };
        ping.to.address = "192.0.2.0".parse().unwrap();

        let echo_hash = service_1.send_packet(Message::Ping(ping), service_2.local_addr());
        let ping_request = PingRequest {
            sent_at: Instant::now(),
            node: service_2.local_node_record,
            echo_hash,
            reason: PingReason::InitialInsert,
        };
        service_1.pending_pings.insert(*service_2.local_peer_id(), ping_request);

        // wait for the processed ping
        let event = poll_fn(|cx| service_2.poll(cx)).await;
        assert_eq!(event, Discv4Event::Ping);

        // we now wait for PONG
        let event = poll_fn(|cx| service_1.poll(cx)).await;
        assert_eq!(event, Discv4Event::Pong);
        // followed by a ping
        let event = poll_fn(|cx| service_1.poll(cx)).await;
        assert_eq!(event, Discv4Event::Ping);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_check_ping_pong() {
        reth_tracing::init_test_tracing();

        let config = Discv4Config::builder().external_ip_resolver(None).build();
        let (_discv4, mut service_1) = create_discv4_with_config(config.clone()).await;
        let (_discv4, mut service_2) = create_discv4_with_config(config).await;

        // send ping from 1 -> 2
        service_1.add_node(service_2.local_node_record);

        // wait for the processed ping
        let event = poll_fn(|cx| service_2.poll(cx)).await;
        assert_eq!(event, Discv4Event::Ping);

        // node is now in the table but not connected yet
        let key1 = kad_key(*service_1.local_peer_id());
        match service_2.kbuckets.entry(&key1) {
            BucketEntry::Present(_entry, status) => {
                assert!(!status.is_connected());
            }
            _ => unreachable!(),
        }

        // we now wait for PONG
        let event = poll_fn(|cx| service_1.poll(cx)).await;
        assert_eq!(event, Discv4Event::Pong);

        // endpoint is proven
        let key2 = kad_key(*service_2.local_peer_id());
        match service_1.kbuckets.entry(&key2) {
            BucketEntry::Present(_entry, status) => {
                assert!(status.is_connected());
            }
            _ => unreachable!(),
        }

        // we now wait for the PING initiated by 2
        let event = poll_fn(|cx| service_1.poll(cx)).await;
        assert_eq!(event, Discv4Event::Ping);

        // Drain events from service_2 until we see the Pong. Intermediate EnrRequest and
        // FindNode events are expected: ENR requests come from the ping handshake, and FindNode
        // arrives because service_1 resets its lookup interval on the first bootnode pong.
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = poll_fn(|cx| service_2.poll(cx)).await;
                match event {
                    Discv4Event::Pong => break,
                    Discv4Event::EnrRequest | Discv4Event::FindNode => {}
                    ev => unreachable!("{ev:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for Pong from service_2");

        // endpoint is proven
        match service_2.kbuckets.entry(&key1) {
            BucketEntry::Present(_entry, status) => {
                assert!(status.is_connected());
            }
            ev => unreachable!("{ev:?}"),
        }
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn test_insert() {
        let local_node_record = rng_record(&mut rand::rng());
        let mut kbuckets: KBucketsTable<NodeKey, NodeEntry> = KBucketsTable::new(
            NodeKey::from(&local_node_record).into(),
            Duration::from_secs(60),
            MAX_NODES_PER_BUCKET,
        );

        let new_record = rng_record(&mut rand::rng());
        let key = kad_key(new_record.id);
        match kbuckets.entry(&key) {
            BucketEntry::Absent(entry) => {
                let node = NodeEntry::new(new_record);
                let _ = entry.insert(
                    node,
                    NodeStatus {
                        direction: ConnectionDirection::Outgoing,
                        state: ConnectionState::Disconnected,
                    },
                    Instant::now(),
                );
            }
            _ => {
                unreachable!()
            }
        };
        match kbuckets.entry(&key) {
            BucketEntry::Present(_, _) => {}
            _ => {
                unreachable!()
            }
        }
    }

    #[reth_concurrency::test]
    async fn test_bootnode_in_update_stream() {
        reth_tracing::init_test_tracing();
        let (_, service_1) = create_discv4().await;
        let peerid_1 = *service_1.local_peer_id();

        let config = Discv4Config::builder().add_boot_node(service_1.local_node_record).build();
        service_1.spawn();

        let (_, mut service_2) = create_discv4_with_config(config).await;

        let mut updates = service_2.update_stream();

        service_2.spawn();

        // Poll for events for a reasonable time
        let mut bootnode_appeared = false;
        let timeout = reth_concurrency::_async::time::sleep(Duration::from_secs(1));
        tokio::pin!(timeout);

        loop {
            reth_concurrency::_async::select! {
                Some(update) = updates.next() => {
                    if let DiscoveryUpdate::Added(record) = update
                        && record.id == peerid_1 {
                            bootnode_appeared = true;
                            break;
                        }
                }
                _ = &mut timeout => break,
            }
        }

        assert!(bootnode_appeared, "Bootnode should appear in update stream");
    }

    fn insert_proven_node(service: &mut Discv4Service, record: NodeRecord) {
        service.received_pongs.on_pong(record.id, record.address);
        let key = kad_key(record.id);
        let _ = service.kbuckets.insert_or_update(
            &key,
            NodeEntry::new_proven(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );
    }

    fn insert_initial_ping(service: &mut Discv4Service, record: NodeRecord) -> B256 {
        let echo_hash = B256::random();
        service.pending_pings.insert(
            record.id,
            PingRequest {
                sent_at: Instant::now(),
                node: record,
                echo_hash,
                reason: PingReason::InitialInsert,
            },
        );
        echo_hash
    }

    fn make_pong(service: &Discv4Service, echo_hash: B256) -> Pong {
        Pong {
            to: rng_endpoint(&mut rand::rng()),
            echo: echo_hash,
            expire: service.ping_expiration(),
            enr_sq: None,
        }
    }

    #[reth_concurrency::test]
    async fn test_pong_from_unpinged_ip_does_not_establish_bond() {
        let (_discv4, mut service) = create_discv4().await;
        let record = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        let echo_hash = insert_initial_ping(&mut service, record);
        let unexpected_addr = "127.0.0.2:30303".parse().unwrap();

        service.on_pong(make_pong(&service, echo_hash), unexpected_addr, record.id);

        assert!(service.pending_pings.contains_key(&record.id));
        assert!(!service.has_bond(record.id, unexpected_addr.ip()));

        let expected_addr = SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), 30304));
        service.on_pong(make_pong(&service, echo_hash), expected_addr, record.id);

        assert!(!service.pending_pings.contains_key(&record.id));
        assert!(service.has_bond(record.id, expected_addr.ip()));
    }

    #[reth_concurrency::test]
    async fn test_ping_at_capacity_announced_after_pong() {
        let (_discv4, mut service) = create_discv4().await;
        let (egress, mut packets) = mpsc::channel(16);
        service.egress = egress;
        let mut updates = service.update_stream().into_inner();
        let record =
            NodeRecord::new("10.1.0.1:30303".parse().unwrap(), full_bucket_peer(&mut service));
        let ping = Ping {
            from: record.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: Some(1),
        };

        service.on_ping(ping.clone(), record.udp_addr(), record.id, B256::random());
        assert!(updates.try_recv().is_err());
        let (packet, _) = packets.try_recv().unwrap();
        assert!(matches!(Message::decode(&packet).unwrap().msg, Message::Pong(_)));
        let (packet, _) = packets.try_recv().unwrap();
        assert!(matches!(Message::decode(&packet).unwrap().msg, Message::Ping(_)));
        assert!(!service.pending_enr_requests.contains_key(&record.id));
        let request = &service.pending_pings[&record.id];
        assert!(matches!(request.reason, PingReason::AtCapacity { .. }));
        let echo_hash = request.echo_hash;

        service.on_pong(make_pong(&service, echo_hash), record.udp_addr(), record.id);
        assert!(matches!(
            updates.try_recv(),
            Ok(DiscoveryUpdate::DiscoveredAtCapacity(announced)) if announced == record
        ));
        assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Updated(r)) if r == record));

        // Once bonded, the node is announced right away.
        service.on_ping(ping, record.udp_addr(), record.id, B256::random());
        assert!(matches!(
            updates.try_recv(),
            Ok(DiscoveryUpdate::DiscoveredAtCapacity(announced)) if announced == record
        ));
        assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Updated(r)) if r == record));

        // A signed ping can also arrive while a referral's proof is in flight.
        let other =
            NodeRecord::new("10.1.0.2:30305".parse().unwrap(), full_bucket_peer(&mut service));
        service.on_discovered_at_capacity(NodeRecord { tcp_port: 9, ..other }, false);
        let echo = service.pending_pings[&other.id].echo_hash;
        service.on_discovered_at_capacity(other, true);
        service.on_pong(make_pong(&service, echo), other.udp_addr(), other.id);
        assert!(
            matches!(updates.try_recv(), Ok(DiscoveryUpdate::DiscoveredAtCapacity(r)) if r == other)
        );
        assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Updated(r)) if r == other));
    }

    #[reth_concurrency::test]
    async fn test_at_capacity_pong_proves_node_inserted_meanwhile() {
        let (_discv4, mut service) = create_discv4().await;
        let record =
            NodeRecord::new("10.1.0.1:30303".parse().unwrap(), full_bucket_peer(&mut service));
        let ping = Ping {
            from: record.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: None,
        };
        service.on_ping(ping.clone(), record.udp_addr(), record.id, B256::random());
        let echo_hash = service.pending_pings[&record.id].echo_hash;

        // The next ping inserts the node, and the pending ping stands in for its initial ping.
        free_farthest_bucket_slot(&mut service);
        service.on_ping(ping, record.udp_addr(), record.id, B256::random());
        assert_eq!(service.on_entry(record.id, |entry| entry.has_endpoint_proof), Some(false));

        service.on_pong(make_pong(&service, echo_hash), record.udp_addr(), record.id);
        assert_eq!(service.on_entry(record.id, |entry| entry.has_endpoint_proof), Some(true));
    }

    #[reth_concurrency::test]
    async fn test_failed_ping_to_other_endpoint_revalidates_proven_node() {
        let (_discv4, mut service) = create_discv4().await;
        let expired = Instant::now() + service.config.ping_expiration * 2;

        // Neither another IP nor another UDP port on the stored IP is the stored endpoint.
        for other in ["127.0.0.2:30303", "127.0.0.1:30304"] {
            let record = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
            insert_proven_node(&mut service, record);
            let other = NodeRecord::new(other.parse().unwrap(), record.id);
            service.send_ping(other, PingReason::EstablishBond);
            service.evict_expired_requests(expired);

            assert!(service.on_entry(record.id, |_| ()).is_some());
            let request = &service.pending_pings[&record.id];
            assert_eq!(request.node, record);
            assert!(matches!(request.reason, PingReason::RePing));

            // The stored endpoint does not pong either.
            service.evict_expired_requests(expired);
            assert!(service.on_entry(record.id, |_| ()).is_none());
        }
    }

    #[reth_concurrency::test]
    async fn test_failed_ping_to_other_endpoint_evicts_unproven_node() {
        let (_discv4, mut service) = create_discv4().await;
        let record = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        let other = NodeRecord::new("127.0.0.2:30303".parse().unwrap(), record.id);

        // The pending ping to the other endpoint drops the initial ping to the new entry.
        service.send_ping(other, PingReason::EstablishBond);
        assert!(service.add_node(record));
        assert_eq!(service.pending_pings[&record.id].node, other);

        service.evict_expired_requests(Instant::now() + service.config.ping_expiration * 2);
        assert!(service.on_entry(record.id, |_| ()).is_none());
    }

    #[reth_concurrency::test]
    async fn test_find_node_timeout_counts_only_at_stored_address() {
        let (_discv4, mut service) = create_discv4().await;
        let record = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        insert_proven_node(&mut service, record);
        let other = NodeRecord::new("127.0.0.2:30303".parse().unwrap(), record.id);
        let ctx = LookupContext::new(kad_key(PeerId::random()), [], None);
        let expired = Instant::now() + service.config.neighbours_expiration * 2;

        for (destination, failures) in [(other, 0), (record, 1)] {
            service.find_node(&destination, ctx.clone());
            service.evict_failed_find_nodes(expired);
            assert_eq!(
                service.on_entry(record.id, |entry| entry.find_node_failures),
                Some(failures)
            );
        }
    }

    #[reth_concurrency::test]
    async fn test_lookup_reset_on_first_bootnode_pong() {
        let record = NodeRecord::new("0.0.0.0:0".parse().unwrap(), PeerId::random());
        let config = Discv4Config::builder().add_boot_node(record).build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        // 1. initial state
        assert!(service.pending_lookup_reset);

        // 2. setup: proven bootnode + pending InitialInsert ping
        insert_proven_node(&mut service, record);
        let echo_hash = insert_initial_ping(&mut service, record);

        // 3. input: pong arrives
        service.on_pong(make_pong(&service, echo_hash), record.udp_addr(), record.id);

        // 4. flag should be consumed — interval was reset
        assert!(!service.pending_lookup_reset, "flag should be consumed");
    }

    #[reth_concurrency::test]
    async fn test_lookup_reset_fires_only_once() {
        let records: Vec<_> = (0..2)
            .map(|_| NodeRecord::new("0.0.0.0:0".parse().unwrap(), PeerId::random()))
            .collect();
        let config = Discv4Config::builder().add_boot_nodes(records.clone()).build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        // 1. setup: two proven bootnodes with pending InitialInsert pings
        for &r in &records {
            insert_proven_node(&mut service, r);
        }
        let hashes: Vec<_> =
            records.iter().map(|r| insert_initial_ping(&mut service, *r)).collect();

        // 2. first pong -> consumes the flag (resets the interval)
        service.on_pong(make_pong(&service, hashes[0]), records[0].udp_addr(), records[0].id);
        assert!(!service.pending_lookup_reset);

        // 3. second pong -> flag already consumed, no second reset
        service.on_pong(make_pong(&service, hashes[1]), records[1].udp_addr(), records[1].id);
        assert!(!service.pending_lookup_reset);
    }

    #[reth_concurrency::test]
    async fn test_lookup_reset_not_triggered_by_non_bootnode() {
        let bootnode = NodeRecord::new("0.0.0.0:0".parse().unwrap(), PeerId::random());
        let config = Discv4Config::builder().add_boot_node(bootnode).build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;

        assert!(service.pending_lookup_reset);

        // a non-bootnode pong should not consume the flag
        let stranger = NodeRecord::new("0.0.0.0:0".parse().unwrap(), PeerId::random());
        insert_proven_node(&mut service, stranger);
        let echo_hash = insert_initial_ping(&mut service, stranger);
        service.on_pong(make_pong(&service, echo_hash), stranger.udp_addr(), stranger.id);

        assert!(service.pending_lookup_reset, "flag should not be consumed by non-bootnode");
    }

    #[reth_concurrency::test]
    async fn test_lookup_reset_disabled_when_lookup_disabled() {
        let config = Discv4Config::builder().enable_lookup(false).build();
        let (_discv4, service) = create_discv4_with_config(config).await;

        // flag should be false when lookups are disabled
        assert!(!service.pending_lookup_reset);
    }

    #[reth_concurrency::test]
    async fn test_enr_response_preserves_pending_request() {
        let fork_id = ForkId { hash: ForkHash([1, 2, 3, 4]), next: 0 };
        let mut config = Discv4Config::default();
        config.add_eip868_pair("eth", EnrForkIdEntry::from(fork_id));
        let (_remote, mut remote) = create_discv4_with_config(config).await;
        let (_discv4, mut service) = create_discv4().await;
        let record = remote.local_node_record;
        let id = record.id;
        let addr = record.udp_addr();
        insert_proven_node(&mut service, record);
        service.update_on_reping(record, remote.enr_seq());
        let old_enr = remote.local_eip_868_enr.clone();

        // Model a request sent in the previous second without waiting for the wall clock.
        let (_, old_hash) =
            Message::EnrRequest(EnrRequest { expire: service.enr_request_expiration() - 1 })
                .encode(&service.secret_key);
        service.pending_enr_requests.get_mut(&id).unwrap().echo_hash = old_hash;

        // A newer sequence replaces the pending request before its response arrives.
        remote.local_eip_868_enr.set_tcp4(30304, &remote.secret_key).unwrap();
        service.on_ping(
            Ping {
                from: record.into(),
                to: service.local_node_record.into(),
                expire: service.ping_expiration(),
                enr_sq: remote.enr_seq(),
            },
            addr,
            id,
            B256::random(),
        );
        let request_hash = service.pending_enr_requests[&id].echo_hash;
        assert_ne!(request_hash, old_hash);

        service.on_enr_response(EnrResponse { request_hash: old_hash, enr: old_enr }, addr, id);
        assert_eq!(service.pending_enr_requests[&id].echo_hash, request_hash);
        assert_eq!(service.on_entry(id, |entry| entry.fork_id), Some(None));

        // A response with the right hash but a different node identity is also ignored.
        service.on_enr_response(
            EnrResponse { request_hash, enr: service.local_eip_868_enr.clone() },
            addr,
            id,
        );
        assert_eq!(service.pending_enr_requests[&id].echo_hash, request_hash);
        assert_eq!(service.on_entry(id, |entry| entry.fork_id), Some(None));

        let mut updates = service.update_stream().into_inner();
        service.on_enr_response(
            EnrResponse { request_hash, enr: remote.local_eip_868_enr.clone() },
            addr,
            id,
        );
        assert!(!service.pending_enr_requests.contains_key(&id));
        assert_eq!(service.on_entry(id, |entry| entry.fork_id), Some(Some(fork_id)));
        let corrected = NodeRecord { tcp_port: 30304, ..record };
        assert_matches::assert_matches!(
            updates.try_recv().unwrap(),
            DiscoveryUpdate::Updated(found_record) => assert_eq!(found_record, corrected)
        );
        assert_matches::assert_matches!(
            updates.try_recv().unwrap(),
            DiscoveryUpdate::EnrForkId(found_record, found_fork_id) => {
                assert_eq!(found_record, corrected);
                assert_eq!(found_fork_id, fork_id);
            }
        );
    }

    #[reth_concurrency::test]
    async fn test_ping_new_enr_defers_fork_id_until_response() {
        let fork_id = ForkId { hash: ForkHash([1, 2, 3, 4]), next: 0 };
        let mut config = Discv4Config::default();
        config.add_eip868_pair("eth", EnrForkIdEntry::from(fork_id));
        let (_remote, mut remote) = create_discv4_with_config(config).await;
        let old_seq = remote.enr_seq();
        remote.local_eip_868_enr.set_tcp4(30303, &remote.secret_key).unwrap();
        for renew_bond in [false, true] {
            let (_discv4, mut service) = create_discv4().await;
            let record = NodeRecord { tcp_port: 30303, ..remote.local_node_record };
            let id = record.id;
            insert_proven_node(&mut service, NodeRecord { tcp_port: 9, ..record });
            if renew_bond {
                service.received_pongs = PongTable::default();
            }
            let key = kad_key(id);
            let BucketEntry::Present(mut entry, _) = service.kbuckets.entry(&key) else {
                panic!("missing proven node")
            };
            entry.value_mut().last_enr_seq = old_seq;
            entry.value_mut().fork_id = Some(fork_id);
            let mut updates = service.update_stream().into_inner();

            service.on_ping(
                Ping {
                    from: record.into(),
                    to: service.local_node_record.into(),
                    expire: service.ping_expiration(),
                    enr_sq: remote.enr_seq(),
                },
                record.udp_addr(),
                id,
                B256::random(),
            );
            assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Updated(r)) if r == record));
            assert!(updates.try_recv().is_err());
            assert_eq!(service.on_entry(id, |entry| entry.fork_id), Some(None));

            if renew_bond {
                assert!(!service.pending_enr_requests.contains_key(&id));
                let mut pong = make_pong(&service, service.pending_pings[&id].echo_hash);
                pong.enr_sq = remote.enr_seq();
                service.on_pong(pong, record.udp_addr(), id);
            }

            // Even an unchanged fork ID must be announced once the new ENR confirms it.
            let request_hash = service.pending_enr_requests[&id].echo_hash;
            service.on_enr_response(
                EnrResponse { request_hash, enr: remote.local_eip_868_enr.clone() },
                record.udp_addr(),
                id,
            );
            assert!(matches!(
                updates.try_recv(),
                Ok(DiscoveryUpdate::EnrForkId(r, fork)) if r == record && fork == fork_id
            ));
        }
    }

    #[reth_concurrency::test]
    async fn test_enr_from_old_ip_does_not_announce_unproven_address() {
        let (_, mut service) = create_discv4().await;
        let (egress, _packets) = mpsc::channel(8);
        service.egress = egress;
        let key = SecretKey::new(&mut rand::rng());
        let old = NodeRecord::from_secret_key("127.0.0.1:30303".parse().unwrap(), &key);
        let id = old.id;
        let new = NodeRecord::new("127.0.0.2:30303".parse().unwrap(), id);
        let fork = ForkId { hash: ForkHash([1, 2, 3, 4]), next: 0 };
        let enr = Enr::builder().add_value("eth", &EnrForkIdEntry::from(fork)).build(&key).unwrap();
        let reply = |service: &mut Discv4Service, from| {
            let mut updates = service.update_stream().into_inner();
            let request_hash = service.pending_enr_requests[&id].echo_hash;
            service.on_enr_response(EnrResponse { request_hash, enr: enr.clone() }, from, id);
            updates.try_recv().map(|event| {
                assert_matches::assert_matches!(event, DiscoveryUpdate::EnrForkId(r, f) => (r, f))
            })
        };
        let empty = Err(mpsc::error::TryRecvError::Empty);

        let to = service.local_node_record.into();
        let expire = service.ping_expiration();
        let enr_sq = Some(enr.seq());

        // A bond ping to the old IP displaces the initial ping to a new referral for the same ID.
        let echo = service.send_ping(old, PingReason::EstablishBond);
        assert!(service.add_node(new));
        let mut updates = service.update_stream().into_inner();
        service.on_pong(Pong { to, echo, expire, enr_sq }, old.udp_addr(), id);
        assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Added(r)) if r == old));
        assert!(service.has_bond(id, old.address));
        assert_eq!(service.on_entry(id, |node| node.has_endpoint_proof), Some(false));
        assert_eq!(service.pending_pings[&id].node, new);
        assert!(!service.pending_enr_requests.contains_key(&id));

        // An ENR request triggered by the old bond still goes to the old IP.
        let ping = Ping { from: old.into(), to, expire, enr_sq };
        service.on_ping(ping, old.udp_addr(), id, B256::random());
        assert_eq!(reply(&mut service, old.udp_addr()), empty);
        assert_eq!(reply(&mut service, new.udp_addr()), empty);

        // Even with the same hash, only the new IP can answer after its pong.
        let pong = Pong { to, echo: service.pending_pings[&id].echo_hash, expire, enr_sq };
        let mapped = "[::ffff:127.0.0.2]:30303".parse().unwrap();
        service.on_pong(pong, mapped, id);
        assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Added(r)) if r == new));
        assert_eq!(reply(&mut service, old.udp_addr()), empty);
        assert_eq!(reply(&mut service, mapped), Ok((new, fork)));

        // Even a bonded source cannot answer a request sent to another IP.
        assert!(service.remove_node(id));
        assert!(service.add_node(new));
        service.send_enr_request(old);
        assert_eq!(reply(&mut service, new.udp_addr()), empty);
        assert!(service.pending_enr_requests.contains_key(&id));
        assert_eq!(service.on_entry(id, |node| node.fork_id), Some(None));

        // A fresh IPv4 entry can reuse the mapped pong.
        service.send_enr_request(NodeRecord::new(mapped, id));
        assert_eq!(reply(&mut service, new.udp_addr()), Ok((new, fork)));
    }

    #[reth_concurrency::test]
    async fn test_enr_response_corrects_referred_tcp_port() {
        let fork_id = ForkId { hash: ForkHash([1, 2, 3, 4]), next: 0 };
        let mut config = Discv4Config::default();
        config.add_eip868_pair("eth", EnrForkIdEntry::from(fork_id));
        let (_remote, mut remote) = create_discv4_with_config(config).await;
        remote.local_eip_868_enr.set_tcp4(30303, &remote.secret_key).unwrap();
        let (_discv4, mut service) = create_discv4().await;
        // A referral named the node at its real UDP endpoint with a forged TCP port.
        let real = remote.local_node_record;
        let referred = NodeRecord { tcp_port: 9, ..real };
        insert_proven_node(&mut service, referred);
        // The peer manager must check the fork again even when only the port changed.
        let key = kad_key(real.id);
        let BucketEntry::Present(mut entry, _) = service.kbuckets.entry(&key) else {
            panic!("missing proven node")
        };
        entry.value_mut().fork_id = Some(fork_id);
        let (tx, mut limited) = mpsc::channel(1);
        service.update_listeners.push(tx);
        service.send_enr_request(referred);
        let request_hash = service.pending_enr_requests[&real.id].echo_hash;
        let mut updates = service.update_stream().into_inner();

        service.on_enr_response(
            EnrResponse { request_hash, enr: remote.local_eip_868_enr.clone() },
            real.udp_addr(),
            real.id,
        );

        assert!(limited.try_recv().is_err());
        // The port in the node's signed ENR replaces the referred one.
        let corrected = NodeRecord { tcp_port: 30303, ..referred };
        assert_eq!(service.on_entry(real.id, |entry| entry.record), Some(corrected));
        assert_matches::assert_matches!(
            updates.try_recv().unwrap(),
            DiscoveryUpdate::Updated(found_record) => assert_eq!(found_record, corrected)
        );
        assert_matches::assert_matches!(
            updates.try_recv().unwrap(),
            DiscoveryUpdate::EnrForkId(found_record, found_fork_id) => {
                assert_eq!(found_record, corrected);
                assert_eq!(found_fork_id, fork_id);
            }
        );

        // A repeat of the same port and fork ID is not announced again, so it can't re-add a peer
        // that the peer manager removed.
        service.send_enr_request(corrected);
        let request_hash = service.pending_enr_requests[&real.id].echo_hash;
        service.on_enr_response(
            EnrResponse { request_hash, enr: remote.local_eip_868_enr.clone() },
            real.udp_addr(),
            real.id,
        );
        assert!(updates.try_recv().is_err());
    }

    #[reth_concurrency::test]
    async fn test_enr_response_announces_confirmed_tcp_port() {
        let (_remote, mut remote) = create_discv4().await;
        remote.local_eip_868_enr.set_tcp4(30303, &remote.secret_key).unwrap();
        let (_discv4, mut service) = create_discv4().await;
        let record = NodeRecord { tcp_port: 30303, ..remote.local_node_record };
        insert_proven_node(&mut service, record);
        service.send_enr_request(record);
        let mut updates = service.update_stream().into_inner();

        // The ENR proves no endpoint if it comes from another address or the entry has no proof.
        let other = SocketAddr::new(Ipv4Addr::new(6, 6, 6, 6).into(), record.udp_port);
        for (proven, from) in [(true, other), (false, record.udp_addr())] {
            if let BucketEntry::Present(mut entry, _) = service.kbuckets.entry(&kad_key(record.id))
            {
                entry.value_mut().has_endpoint_proof = proven;
            }
            let request_hash = service.pending_enr_requests[&record.id].echo_hash;
            let enr = remote.local_eip_868_enr.clone();
            service.on_enr_response(EnrResponse { request_hash, enr }, from, record.id);
            assert!(updates.try_recv().is_err());
            service.send_enr_request(record);
        }
        let request_hash = service.pending_enr_requests[&record.id].echo_hash;
        if let BucketEntry::Present(mut entry, _) = service.kbuckets.entry(&kad_key(record.id)) {
            entry.value_mut().has_endpoint_proof = true;
        }

        service.on_enr_response(
            EnrResponse { request_hash, enr: remote.local_eip_868_enr.clone() },
            record.udp_addr(),
            record.id,
        );

        // The signed ENR proves the port even if the table already holds it.
        assert_matches::assert_matches!(
            updates.try_recv().unwrap(),
            DiscoveryUpdate::Updated(found_record) => assert_eq!(found_record, record)
        );

        // An IPv6 endpoint takes the `tcp` port when the ENR has no `tcp6` key.
        let v6 = NodeRecord { address: Ipv6Addr::LOCALHOST.into(), tcp_port: 9, ..record };
        let corrected = NodeEntry::new_proven(v6)
            .update_tcp_port_from_enr(&remote.local_eip_868_enr, v6.udp_addr());
        assert_eq!(corrected, Some(NodeRecord { tcp_port: 30303, ..v6 }));
    }

    /// Sets up a service with a pending `FindNode` request to a proven node at `node_addr`.
    async fn pending_find_node_service(node_addr: SocketAddr) -> (Discv4Service, NodeRecord) {
        let (_discv4, mut service) = create_discv4().await;

        let id = PeerId::random();
        let record = NodeRecord::new(node_addr, id);
        let _ = service.kbuckets.insert_or_update(
            &kad_key(id),
            NodeEntry::new_proven(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Connected,
            },
            Instant::now(),
        );

        service.lookup(PeerId::random());
        assert_eq!(service.pending_find_nodes.len(), 1);
        (service, record)
    }

    #[reth_concurrency::test]
    async fn test_neighbours_from_unexpected_ip_ignored() {
        reth_tracing::init_test_tracing();

        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let (mut service, record) = pending_find_node_service(node_addr).await;
        let ctx = service.pending_find_nodes[&record.id].lookup_context.clone();
        let lookup_nodes = ctx.inner.closest_nodes.borrow().len();

        let expire = service.find_node_expiration() + 1000;
        let discovered =
            NodeRecord::new(SocketAddr::from(([10, 0, 0, 9], 30303)), PeerId::random());
        let msg = Neighbours { nodes: vec![discovered], expire };

        // A validly signed packet from the queried node's id but from another IP is ignored, even
        // if only the port or the address family differs.
        for spoofed in [
            SocketAddr::from(([10, 0, 0, 2], 30303)),
            SocketAddr::from(([10, 0, 0, 2], 1)),
            SocketAddr::from((Ipv4Addr::new(10, 0, 0, 2).to_ipv6_mapped(), 30303)),
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 30303)),
        ] {
            service.on_neighbours(msg.clone(), spoofed, record.id);

            let request = &service.pending_find_nodes[&record.id];
            assert!(!request.answered);
            assert_eq!(request.response_count, 0);
            assert_eq!(ctx.inner.closest_nodes.borrow().len(), lookup_nodes);
            assert!(service.pending_pings.is_empty());
        }

        // The genuine reply from the queried IP is still accepted, regardless of the port.
        service.on_neighbours(msg, SocketAddr::from(([10, 0, 0, 1], 40404)), record.id);
        let request = &service.pending_find_nodes[&record.id];
        assert!(request.answered);
        assert_eq!(request.response_count, 1);
        assert_eq!(ctx.inner.closest_nodes.borrow().len(), lookup_nodes + 1);
    }

    #[reth_concurrency::test]
    async fn test_neighbours_skip_banned_lookup_candidates() {
        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let (mut service, record) = pending_find_node_service(node_addr).await;
        let candidate = NodeRecord::new(SocketAddr::from(([1, 1, 1, 1], 30303)), PeerId::random());
        service.pending_find_nodes[&record.id].lookup_context.add_node(candidate);
        service.ban_ip(candidate.address);

        let msg = Neighbours { nodes: vec![], expire: service.find_node_expiration() + 1000 };
        service.on_neighbours(msg, node_addr, record.id);
        assert_eq!(service.on_entry(candidate.id, |_| ()), None);
        assert!(!service.pending_pings.contains_key(&candidate.id));
    }

    #[reth_concurrency::test]
    async fn test_neighbours_at_capacity_announced_after_pong() {
        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let (mut service, record) = pending_find_node_service(node_addr).await;
        let mut updates = service.update_stream().into_inner();
        let discovered = NodeRecord::new(
            SocketAddr::from(([10, 0, 0, 9], 30303)),
            full_bucket_peer(&mut service),
        );

        let msg =
            Neighbours { nodes: vec![discovered], expire: service.find_node_expiration() + 1000 };
        service.on_neighbours(msg, node_addr, record.id);
        assert!(updates.try_recv().is_err());
        let request = &service.pending_pings[&discovered.id];
        assert!(matches!(request.reason, PingReason::AtCapacity { .. }));

        service.on_pong(
            make_pong(&service, request.echo_hash),
            discovered.udp_addr(),
            discovered.id,
        );
        assert!(matches!(
            updates.try_recv(),
            Ok(DiscoveryUpdate::DiscoveredAtCapacity(announced)) if announced == discovered
        ));
        assert!(updates.try_recv().is_err());
    }

    #[reth_concurrency::test]
    async fn test_neighbours_at_capacity_ping_timeout_keeps_node() {
        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let (mut service, record) = pending_find_node_service(node_addr).await;
        let id = full_bucket_peer(&mut service);
        let referral = NodeRecord::new(SocketAddr::from(([10, 0, 0, 9], 30303)), id);
        let msg =
            Neighbours { nodes: vec![referral], expire: service.find_node_expiration() + 1000 };
        service.on_neighbours(msg, node_addr, record.id);
        assert!(matches!(service.pending_pings[&id].reason, PingReason::AtCapacity { .. }));

        // The node itself is inserted from another endpoint while the referral ping is pending.
        free_farthest_bucket_slot(&mut service);
        let node = NodeRecord::new(SocketAddr::from(([10, 0, 0, 50], 30303)), id);
        let ping = Ping {
            from: node.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: None,
        };
        service.on_ping(ping, node.udp_addr(), id, B256::random());
        assert!(service.on_entry(id, |_| ()).is_some());

        service.evict_expired_requests(Instant::now() + service.config.ping_expiration * 2);
        assert!(!service.pending_pings.contains_key(&id));
        assert!(service.on_entry(id, |_| ()).is_some());
    }

    #[reth_concurrency::test]
    async fn test_at_capacity_pong_does_not_prove_node_at_other_endpoint() {
        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let (mut service, record) = pending_find_node_service(node_addr).await;
        let pinged = NodeRecord::new(
            SocketAddr::from(([10, 0, 0, 50], 30303)),
            full_bucket_peer(&mut service),
        );
        let ping = Ping {
            from: pinged.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: None,
        };
        service.on_ping(ping, pinged.udp_addr(), pinged.id, B256::random());
        let echo_hash = service.pending_pings[&pinged.id].echo_hash;

        // A referral inserts the node at another endpoint while the ping is pending.
        free_farthest_bucket_slot(&mut service);
        let referral = NodeRecord::new(SocketAddr::from(([10, 0, 0, 9], 30303)), pinged.id);
        let msg =
            Neighbours { nodes: vec![referral], expire: service.find_node_expiration() + 1000 };
        service.on_neighbours(msg, node_addr, record.id);
        assert_eq!(service.pending_pings[&pinged.id].node, pinged);

        service.on_pong(make_pong(&service, echo_hash), pinged.udp_addr(), pinged.id);
        assert_eq!(service.on_entry(pinged.id, |entry| entry.has_endpoint_proof), Some(false));
        let request = &service.pending_pings[&pinged.id];
        assert_eq!(request.node, referral);
        assert!(matches!(request.reason, PingReason::InitialInsert));
    }

    #[reth_concurrency::test]
    async fn test_at_capacity_pong_announces_stored_record() {
        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let (mut service, record) = pending_find_node_service(node_addr).await;
        let endpoint = SocketAddr::from(([10, 0, 0, 9], 30303));
        let referral =
            NodeRecord { tcp_port: 0, ..NodeRecord::new(endpoint, full_bucket_peer(&mut service)) };
        let msg =
            Neighbours { nodes: vec![referral], expire: service.find_node_expiration() + 1000 };
        service.on_neighbours(msg, node_addr, record.id);
        let echo_hash = service.pending_pings[&referral.id].echo_hash;

        // The node pings from the referral's endpoint and is inserted with its own TCP port.
        free_farthest_bucket_slot(&mut service);
        let node = NodeRecord::new(endpoint, referral.id);
        let mut ping = Ping {
            from: node.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: None,
        };
        service.on_ping(ping.clone(), endpoint, node.id, B256::random());

        let mut updates = service.update_stream().into_inner();
        service.on_pong(make_pong(&service, echo_hash), endpoint, node.id);
        let added =
            std::iter::from_fn(|| updates.try_recv().ok()).find_map(|update| match update {
                DiscoveryUpdate::Added(record) => Some(record),
                _ => None,
            });
        assert_eq!(added, Some(node));
        assert!(matches!(
            updates.try_recv(),
            Ok(DiscoveryUpdate::Updated(announced)) if announced == node
        ));

        // A pong for a ping to another endpoint does not prove the stored endpoint, so a later
        // ping from the stored endpoint does not announce it.
        assert!(service.remove_node(node.id));
        let other = NodeRecord::new(SocketAddr::from(([10, 0, 0, 10], 30303)), node.id);
        let echo_hash = service.send_ping(other, PingReason::EstablishBond);
        service.on_ping(ping.clone(), endpoint, node.id, B256::random());
        service.on_pong(make_pong(&service, echo_hash), other.udp_addr(), node.id);
        assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Removed(id)) if id == node.id));
        assert!(matches!(updates.try_recv(), Ok(DiscoveryUpdate::Added(r)) if r == other));
        ping.from.tcp_port = 30304;
        service.on_ping(ping, endpoint, node.id, B256::random());
        assert!(updates.try_recv().is_err());
    }

    #[reth_concurrency::test]
    async fn test_neighbours_ipv4_mapped_ip_accepted() {
        reth_tracing::init_test_tracing();

        // A dual-stack socket reports IPv4 peers as IPv4-mapped IPv6 addresses.
        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let (mut service, record) = pending_find_node_service(node_addr).await;

        let expire = service.find_node_expiration() + 1000;
        let msg = Neighbours { nodes: Vec::new(), expire };
        let mapped = SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1).to_ipv6_mapped(), 30303));
        service.on_neighbours(msg, mapped, record.id);

        let request = &service.pending_find_nodes[&record.id];
        assert!(request.answered);
    }

    #[reth_concurrency::test]
    async fn test_neighbours_wrong_ip_replay_does_not_poison_cache() {
        let (_discv4, mut service) = create_discv4().await;
        let remote_key = SecretKey::new(&mut rand::rng());
        let node_addr = SocketAddr::from(([10, 0, 0, 1], 30303));
        let record = NodeRecord::from_secret_key(node_addr, &remote_key);
        insert_proven_node(&mut service, record);
        service.lookup(PeerId::random());
        assert_eq!(service.pending_find_nodes.len(), 1);

        let ctx = service.pending_find_nodes[&record.id].lookup_context.clone();
        let lookup_nodes = ctx.inner.closest_nodes.borrow().len();
        let discovered =
            NodeRecord::new(SocketAddr::from(([10, 0, 0, 9], 30303)), PeerId::random());
        let msg = Message::Neighbours(Neighbours {
            nodes: vec![discovered],
            expire: service.find_node_expiration(),
        });
        let (packet, _) = msg.encode(&remote_key);
        let (tx, mut rx) = mpsc::channel(16);
        let mut handler = IngressHandler::new(tx, *service.local_peer_id());

        // A valid replay from another IP must not consume the request or suppress its reply.
        handler.handle_packet(&packet, SocketAddr::from(([10, 0, 0, 2], 30303))).await;
        let IngressEvent::Packet(src, Packet { msg: Message::Neighbours(msg), node_id, .. }) =
            rx.try_recv().unwrap()
        else {
            panic!("expected a decoded Neighbours packet");
        };
        service.on_neighbours(msg, src, node_id);
        let request = &service.pending_find_nodes[&record.id];
        assert!(!request.answered);
        assert_eq!(request.response_count, 0);
        assert_eq!(ctx.inner.closest_nodes.borrow().len(), lookup_nodes);
        assert!(service.pending_pings.is_empty());

        // The identical signed packet from the queried IP must still reach the service.
        handler.handle_packet(&packet, node_addr).await;
        let IngressEvent::Packet(src, Packet { msg: Message::Neighbours(msg), node_id, .. }) =
            rx.try_recv().expect("genuine reply was suppressed by the wrong-IP replay")
        else {
            panic!("expected a decoded Neighbours packet");
        };
        service.on_neighbours(msg, src, node_id);
        let request = &service.pending_find_nodes[&record.id];
        assert!(request.answered);
        assert_eq!(request.response_count, 1);
        assert_eq!(ctx.inner.closest_nodes.borrow().len(), lookup_nodes + 1);

        // A port change or mapped address must not bypass deduplication for the same IP.
        let mapped = SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1).to_ipv6_mapped(), 40404));
        handler.handle_packet(&packet, mapped).await;
        assert_matches::assert_matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty));
    }

    #[reth_concurrency::test]
    async fn test_ban_until_is_evicted() {
        let permanent_ip: IpAddr = [1, 1, 1, 1].into();
        let expired_ip: IpAddr = [2, 2, 2, 2].into();
        let expired_peer_ip: IpAddr = [3, 3, 3, 3].into();
        let active_ip: IpAddr = [4, 4, 4, 4].into();
        let active_peer_ip: IpAddr = [5, 5, 5, 5].into();
        let expired_peer = PeerId::random();
        let active_peer = PeerId::random();

        let config = Discv4Config::builder().ban_list(BanList::new([], [permanent_ip])).build();
        let (discv4, mut service) = create_discv4_with_config(config).await;

        // The combined ban must also remove other nodes sharing the banned IP.
        let by_ip = NodeRecord::new(SocketAddr::new(active_ip, 30303), PeerId::random());
        let shared = NodeRecord::new(SocketAddr::new(active_peer_ip, 30303), PeerId::random());
        for node in [by_ip, shared] {
            insert_proven_node(&mut service, node);
            assert_eq!(service.on_entry(node.id, |entry| entry.record), Some(node));
        }

        let expired = Instant::now() - Duration::from_millis(1);
        discv4.ban_ip_until(permanent_ip, expired);
        discv4.ban_ip_until(expired_ip, expired);
        discv4.ban_until(expired_peer, expired_peer_ip, expired);
        let active = Instant::now() + Duration::from_secs(3600);
        discv4.ban_ip_until(active_ip, active);
        discv4.ban_until(active_peer, active_peer_ip, active);

        // Drains the commands, then waits for the first expire interval tick to evict.
        reth_concurrency::_async::time::timeout(
            Duration::from_secs(5),
            poll_fn(|cx| {
                while service.poll(cx).is_ready() {}
                if service.config.ban_list.is_banned_ip(&expired_ip) {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            }),
        )
        .await
        .expect("expired ban was not evicted");

        for node in [by_ip, shared] {
            assert_eq!(service.on_entry(node.id, |_| ()), None);
            assert!(!service.config.ban_list.is_banned_peer(&node.id));
        }
        let bans = &service.config.ban_list;
        assert!(bans.is_banned_ip(&permanent_ip));
        assert!(bans.is_banned_ip(&active_ip));
        assert!(bans.is_banned_ip(&active_peer_ip));
        assert!(bans.is_banned_peer(&active_peer));
        assert!(!bans.is_banned_ip(&expired_ip));
        assert!(!bans.is_banned_ip(&expired_peer_ip));
        assert!(!bans.is_banned_peer(&expired_peer));
    }

    #[reth_concurrency::test]
    async fn test_ping_from_stored_endpoint_corrects_referred_tcp_port() {
        let (_, mut service) = create_discv4().await;
        let mut updates = service.update_stream().into_inner();
        // A referral named the node at its real UDP endpoint with a forged TCP port.
        let referred = NodeRecord {
            address: "127.0.0.1".parse().unwrap(),
            udp_port: 30303,
            tcp_port: 9,
            id: PeerId::random(),
        };
        insert_proven_node(&mut service, referred);
        let ping_with_tcp = |service: &Discv4Service, udp_port, tcp_port| Ping {
            from: NodeRecord { udp_port, tcp_port, ..referred }.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: None,
        };

        // A ping from another UDP port does not speak for the stored endpoint.
        let other = SocketAddr::new(referred.address, 30304);
        service.on_ping(ping_with_tcp(&service, 30304, 30304), other, referred.id, B256::random());
        assert_eq!(service.on_entry(referred.id, |entry| entry.record.tcp_port), Some(9));
        assert!(updates.try_recv().is_err());

        // Port 0 means the node doesn't listen, so it doesn't replace a known port.
        let ping = ping_with_tcp(&service, 30303, 0);
        service.on_ping(ping, referred.udp_addr(), referred.id, B256::random());
        assert_eq!(service.on_entry(referred.id, |entry| entry.record.tcp_port), Some(9));
        assert!(updates.try_recv().is_err());

        let ping = ping_with_tcp(&service, 30303, 30305);
        service.on_ping(ping, referred.udp_addr(), referred.id, B256::random());
        let corrected = NodeRecord { tcp_port: 30305, ..referred };
        assert_eq!(service.on_entry(referred.id, |entry| entry.record), Some(corrected));
        assert!(matches!(
            updates.try_recv(),
            Ok(DiscoveryUpdate::Updated(announced)) if announced == corrected
        ));
    }

    #[reth_concurrency::test]
    async fn test_ping_without_endpoint_proof_keeps_tcp_port() {
        let (_, mut service) = create_discv4().await;
        let mut updates = service.update_stream().into_inner();
        let record = NodeRecord {
            address: "127.0.0.1".parse().unwrap(),
            udp_port: 30303,
            tcp_port: 9,
            id: PeerId::random(),
        };
        let _ = service.kbuckets.insert_or_update(
            &kad_key(record.id),
            NodeEntry::new(record),
            NodeStatus {
                direction: ConnectionDirection::Incoming,
                state: ConnectionState::Disconnected,
            },
            Instant::now(),
        );

        // Without a fresh endpoint proof the ping can't correct the port yet.
        let ping = Ping {
            from: NodeRecord { tcp_port: 30305, ..record }.into(),
            to: service.local_node_record.into(),
            expire: service.ping_expiration(),
            enr_sq: None,
        };
        service.on_ping(ping, record.udp_addr(), record.id, B256::random());
        assert_eq!(service.on_entry(record.id, |entry| entry.record.tcp_port), Some(9));
        assert!(!matches!(updates.try_recv(), Ok(DiscoveryUpdate::Updated(_))));
    }

    #[reth_concurrency::test]
    async fn banned_node_packets_are_dropped() {
        let config = Discv4Config::builder().external_ip_resolver(None).build();
        let (_discv4, mut service) = create_discv4_with_config(config).await;
        let (tx, rx) = mpsc::channel(2);
        service.ingress = rx;
        let by_id = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        let by_ip = NodeRecord::new("[::ffff:1.1.1.1]:30303".parse().unwrap(), PeerId::random());
        service.ban_node(by_id.id);
        service.ban_ip([1, 1, 1, 1].into());
        assert!(!service.config.ban_list.is_banned_peer(&by_ip.id));

        for node in [by_id, by_ip] {
            let msg = Message::Ping(Ping {
                from: node.into(),
                to: service.local_node_record.into(),
                expire: service.ping_expiration(),
                enr_sq: None,
            });
            let packet = Packet { msg, node_id: node.id, hash: B256::random() };
            tx.try_send(IngressEvent::Packet(node.udp_addr(), packet)).unwrap();
        }

        poll_fn(|cx| {
            assert!(service.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(service.ingress.is_empty());
        for node in [by_id, by_ip] {
            assert_eq!(service.on_entry(node.id, |_| ()), None);
        }
    }

    #[reth_concurrency::test]
    async fn ip_ban_removes_only_matching_nodes() {
        let (_, mut service) = create_discv4().await;
        let mut updates = service.update_stream().into_inner();
        let ipv4 = NodeRecord::new("1.1.1.1:30303".parse().unwrap(), PeerId::random());
        let mapped = NodeRecord::new("[::ffff:1.1.1.1]:30304".parse().unwrap(), PeerId::random());
        let other = NodeRecord::new("2.2.2.2:30303".parse().unwrap(), PeerId::random());
        let local = NodeRecord::new("127.0.0.1:30303".parse().unwrap(), PeerId::random());
        for node in [ipv4, mapped, other, local] {
            insert_proven_node(&mut service, node);
            assert_eq!(service.on_entry(node.id, |entry| entry.record), Some(node));
        }

        service.ban_ip(local.address);
        service.ban_ip(other.address);
        service.ban_ip_until(mapped.address, Instant::now() + Duration::from_secs(60));

        assert_eq!(service.on_entry(local.id, |entry| entry.record), Some(local));
        for node in [ipv4, mapped, other] {
            assert_eq!(service.on_entry(node.id, |_| ()), None);
        }
        let DiscoveryUpdate::Removed(id) = updates.try_recv().unwrap() else {
            panic!("expected a removal");
        };
        assert_eq!(id, other.id);
        let removed = [(); 2].map(|_| {
            let DiscoveryUpdate::Removed(id) = updates.try_recv().unwrap() else {
                panic!("expected a removal");
            };
            id
        });
        assert!(removed == [ipv4.id, mapped.id] || removed == [mapped.id, ipv4.id]);
    }
}
