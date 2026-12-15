//! Discovery v5.1 node for reth.
//!
//! [`Discv5`] runs a native [discv5.1](https://github.com/ethereum/devp2p/blob/master/discv5/discv5.md)
//! node: the [`wire`] codec, the sans-IO [`service`] holding all protocol state, and a task that
//! connects it to the UDP sockets. On top of the node it filters discovered peers for `RLPx` and
//! keeps the routing table populated with periodic lookups.
//!
//! The node is based on [sigp/discv5](https://github.com/sigp/discv5) by Sigma Prime, the crate
//! reth ran before: its configuration, routing table rules, address votes and defaults are kept.
//! The protocol code is written against the spec, and the routing table is [`reth_net_kbucket`],
//! a port of that crate's `kbucket` module.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::{
    collections::HashSet,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{atomic::Ordering, Arc, Weak},
    time::Duration,
};

use alloy_primitives::bytes::Bytes;
use itertools::Itertools;
use rand::{Rng, RngCore};
use reth_concurrency::{_async::task, sync::time::Instant};
use reth_ethereum_forks::{EnrForkIdEntry, ForkId};
use reth_net_kbucket::{
    BucketInsertResult, ConnectionDirection, ConnectionState, Entry, FailureReason, NodeStatus,
};
use reth_network_peers::{id2pk, pk2id, NodeRecord, PeerId};
use secp256k1::SecretKey;
use service::{kbucket_key, subnet_has_room, Command, Service, Shared};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, trace, Instrument};

pub mod config;
pub mod error;
pub mod filter;
pub mod metrics;
pub mod network_stack_id;
pub mod service;
pub mod wire;

mod driver;

pub use enr::{Enr, NodeId};

pub use config::{
    BootNode, Config, ConfigBuilder, IpMode, ListenConfig, DEFAULT_AUTO_NAT_LISTEN_DURATION,
    DEFAULT_COUNT_BOOTSTRAP_LOOKUPS, DEFAULT_DISCOVERY_V5_ADDR, DEFAULT_DISCOVERY_V5_ADDR_IPV6,
    DEFAULT_DISCOVERY_V5_LISTEN_CONFIG, DEFAULT_DISCOVERY_V5_PORT,
    DEFAULT_SECONDS_BOOTSTRAP_LOOKUP_INTERVAL, DEFAULT_SECONDS_LOOKUP_INTERVAL,
};
pub use error::{Error, RequestError};
pub use filter::{FilterOutcome, MustNotIncludeKeys};
pub use network_stack_id::NetworkStackId;
pub use service::{Event, Pong, TalkRequest};

use metrics::Discv5Metrics;

/// Max kbucket index is 255.
///
/// This is the max log2distance for 32 byte [`NodeId`] - 1.
pub const MAX_KBUCKET_INDEX: usize = 255;

/// Default lowest kbucket index to attempt filling, in periodic look up query to populate kbuckets.
///
/// The peer at the 0th kbucket index is at log2distance 1 from the local node ID.
///
/// Default is 0th index.
pub const DEFAULT_MIN_TARGET_KBUCKET_INDEX: usize = 0;

/// Capacity of the event channel returned by [`Discv5::start`]. Events are dropped when it is
/// full.
const EVENT_CHANNEL_SIZE: usize = 1024;

/// Capacity of the command channel of the service.
const COMMAND_CHANNEL_SIZE: usize = 1024;

/// Handle to a running discv5 node.
///
/// The node runs until every clone of the handle is dropped, which also releases its sockets.
#[derive(Clone)]
pub struct Discv5 {
    inner: Arc<Inner>,
}

impl Discv5 {
    ////////////////////////////////////////////////////////////////////////////////////////////////
    // Minimal interface with `reth_network::discovery`
    ////////////////////////////////////////////////////////////////////////////////////////////////

    /// Adds the node to the table as disconnected, if it is not already present, and pings it.
    /// It counts as connected once it answers from the socket its record advertises.
    ///
    /// Returns [`Error::NotContactable`] if the record has no UDP socket the node can send to,
    /// [`Error::Banned`] for banned nodes, [`Error::SubnetLimit`] if the subnet of its address
    /// holds as many table nodes as allowed and [`Error::AddNodeFailed`] if its bucket is full.
    pub fn add_node(&self, node_record: Enr<SecretKey>) -> Result<(), Error> {
        let shared = &self.inner.shared;
        let Some(socket) = shared.ip_mode.get_contactable_addr(&node_record) else {
            return Err(Error::NotContactable)
        };
        let node_id = node_record.node_id();
        let now = Instant::now();
        let key = kbucket_key(node_id);
        let mut kbuckets = shared.kbuckets.write();
        // A ban is recorded before it clears the table, so it is checked under the table lock.
        {
            let bans = shared.bans.read();
            if bans.is_node_banned(&node_id, now) || bans.is_ip_banned(socket.ip(), now) {
                return Err(Error::Banned)
            }
        }
        let has_room = subnet_has_room(&kbuckets, shared.ip_mode, &key, socket.ip());
        let result = match kbuckets.entry(&key) {
            Entry::Absent(_) if !has_room => return Err(Error::SubnetLimit),
            Entry::Absent(entry) => entry.insert(
                node_record.clone(),
                NodeStatus {
                    direction: ConnectionDirection::Outgoing,
                    state: ConnectionState::Disconnected,
                },
                // A disconnected node never becomes pending, so `now` is never stored.
                now,
            ),
            Entry::Present(..) | Entry::Pending(..) | Entry::SelfEntry => return Ok(()),
        };
        drop(kbuckets);
        match result {
            BucketInsertResult::Inserted => {}
            BucketInsertResult::TooManyIncoming => {
                return Err(Error::AddNodeFailed(FailureReason::TooManyIncoming))
            }
            BucketInsertResult::Full | BucketInsertResult::Pending { .. } => {
                return Err(Error::AddNodeFailed(FailureReason::BucketFull))
            }
            BucketInsertResult::NodeExists => return Ok(()),
        }
        if let Err(err) =
            self.inner.commands.try_send(Command::Ping { enr: node_record, callback: None })
        {
            debug!(target: "net::discv5", %err, "failed to ping added node");
        }
        Ok(())
    }

    /// Sets the pair in the EIP-868 [`Enr`] of the node.
    ///
    /// If the key already exists, this will update it.
    ///
    /// CAUTION: The value **must** be rlp encoded
    pub fn set_eip868_in_local_enr(&self, key: Vec<u8>, rlp: Bytes) {
        let shared = &self.inner.shared;
        if let Err(err) = shared.local_enr.write().insert_raw_rlp(key, rlp, &shared.secret_key) {
            error!(target: "net::discv5",
                %err,
                "failed to update local enr"
            );
        }
    }

    /// Sets the pair in the EIP-868 [`Enr`] of the node.
    ///
    /// If the key already exists, this will update it.
    pub fn encode_and_set_eip868_in_local_enr(
        &self,
        key: Vec<u8>,
        value: impl alloy_rlp::Encodable,
    ) {
        self.set_eip868_in_local_enr(key, alloy_rlp::encode(value).into())
    }

    /// Adds the peer and id to the ban list.
    ///
    /// This will prevent any future inclusion in the table
    pub fn ban(&self, peer_id: PeerId, ip: IpAddr) {
        self.ban_with(peer_id, ip, None)
    }

    /// Adds the ip to the ban list and removes the nodes at that ip from the table.
    ///
    /// This will prevent any future inclusion in the table
    pub fn ban_ip(&self, ip: IpAddr) {
        self.ban_ip_with(ip, None)
    }

    /// Adds the peer and ip to the ban list for the given duration, or indefinitely if `None`,
    /// and removes the peer from the table.
    ///
    /// This replaces any existing ban of the peer or ip, including an indefinite one.
    pub fn ban_with(&self, peer_id: PeerId, ip: IpAddr, duration: Option<Duration>) {
        match id2pk(peer_id) {
            Ok(public_key) => {
                let node_id = NodeId::from(public_key);
                let shared = &self.inner.shared;
                shared.bans.write().ban_node(node_id, Instant::now(), duration);
                let key = kbucket_key(node_id);
                let mut kbuckets = shared.kbuckets.write();
                // A pending node would enter its bucket once its timeout has elapsed.
                if let Entry::Pending(entry, _) = kbuckets.entry(&key) {
                    entry.remove();
                } else {
                    kbuckets.remove(&key);
                }
                drop(kbuckets);
                self.ban_ip_with(ip, duration);
            }
            Err(err) => error!(target: "net::discv5",
                %err,
                "failed to ban peer"
            ),
        }
    }

    /// Adds the ip to the ban list for the given duration, or indefinitely if `None`, and removes
    /// the nodes at that ip from the table.
    ///
    /// This replaces any existing ban of the ip, including an indefinite one.
    pub fn ban_ip_with(&self, ip: IpAddr, duration: Option<Duration>) {
        let shared = &self.inner.shared;
        shared.bans.write().ban_ip(ip, Instant::now(), duration);
        let ip = ip.to_canonical();
        // Requests to a banned ip fail before they are sent, so no timeout would mark its nodes
        // disconnected, and a pending node would enter its bucket once its timeout has elapsed.
        shared.kbuckets.write().retain(|node| {
            shared.ip_mode.get_contactable_addr(&node.value).is_none_or(|socket| socket.ip() != ip)
        });
    }

    /// Returns the [`NodeRecord`] of the local node.
    ///
    /// This includes the currently tracked external IP address of the node.
    ///
    /// Returns `None` if the local ENR does not contain the required fields.
    pub fn node_record(&self) -> Option<NodeRecord> {
        NodeRecord::try_from(&*self.inner.shared.local_enr.read()).ok()
    }

    /// Returns the local [`Enr`] of the service.
    pub fn local_enr(&self) -> Enr<SecretKey> {
        self.inner.shared.local_enr.read().clone()
    }

    /// The port the discv5 service is listening on.
    pub fn local_port(&self) -> u16 {
        self.inner.local_port
    }

    /// Binds the sockets of `discv5_config`, starts the node and returns its handle and the
    /// receiver of its [`Event`]s.
    ///
    /// Adds the configured boot nodes and spawns the periodic lookups that populate the table. A
    /// periodic lookup that finds the table empty adds the boot nodes again.
    pub async fn start(
        sk: &SecretKey,
        mut discv5_config: Config,
    ) -> Result<(Self, mpsc::Receiver<Event>), Error> {
        //
        // 1. bind sockets and make local enr from the bound ports
        //
        let sockets = driver::Sockets::bind(&discv5_config.listen_config).await?;
        discv5_config.listen_config = sockets.listen_config();
        let enr = build_local_enr(sk, &discv5_config)?;
        let local_port = discv5_config.discovery_socket().port();
        let fork_key = discv5_config.fork.as_ref().map(|(key, _)| *key);

        trace!(target: "net::discv5", ?enr, "local ENR");

        //
        // 2. start the service
        //
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_SIZE);
        let (command_tx, command_rx) = mpsc::channel(COMMAND_CHANNEL_SIZE);
        let service = Service::new(*sk, enr, &discv5_config, event_tx, command_tx.downgrade());
        let shared = service.shared();
        task::spawn(driver::run(service, sockets, command_rx).in_current_span());

        let Config {
            bootstrap_nodes,
            lookup_interval,
            bootstrap_lookup_interval,
            bootstrap_lookup_countdown,
            discovered_peer_filter,
            ..
        } = discv5_config;

        let discv5 = Self {
            inner: Arc::new(Inner {
                commands: command_tx,
                shared,
                fork_key,
                discovered_peer_filter,
                bootstrap_nodes,
                metrics: Discv5Metrics::default(),
                local_port,
            }),
        };

        //
        // 3. add boot nodes
        //
        discv5.bootstrap()?;

        //
        // 4. start bg kbuckets maintenance
        //
        discv5.spawn_populate_kbuckets_bg(
            lookup_interval,
            bootstrap_lookup_interval,
            bootstrap_lookup_countdown,
        );

        Ok((discv5, event_rx))
    }

    /// Process an event from the node.
    pub fn on_discv5_update(&self, update: Event) -> Option<DiscoveredPeer> {
        let metrics = &self.inner.metrics;
        match update {
            // A dropped talk request is answered with an empty response.
            Event::SocketUpdated(_) | Event::TalkRequest(_) |
            // Unrecognized frames are handled separately by the discovery layer
            Event::UnrecognizedFrame { .. } => None,
            Event::NodeInserted { .. } => {

                // node has been inserted into kbuckets

                // `replaced` partly covers `reth_discv4::DiscoveryUpdate::Removed(_)`

                metrics.discovered_peers.increment_kbucket_insertions(1);

                None
            }
            Event::SessionEstablished(enr, remote_socket) => {
                // this branch is semantically similar to branches of
                // `reth_discv4::DiscoveryUpdate`: `DiscoveryUpdate::Added(_)` and
                // `DiscoveryUpdate::DiscoveredAtCapacity(_)

                // peer has been discovered as part of query, or, by incoming session (peer has
                // discovered us)

                metrics.discovered_peers.increment_established_sessions_raw(1);

                self.on_discovered_peer(&enr, remote_socket)
            }
            Event::UnverifiableEnr { enr, socket } => {
                // this branch is semantically similar to branches of
                // `reth_discv4::DiscoveryUpdate`: `DiscoveryUpdate::Added(_)` and
                // `DiscoveryUpdate::DiscoveredAtCapacity(_)

                // peer has been discovered as part of query, or, by an outgoing session (but peer
                // is behind NAT and responds from a different socket)

                // NOTE: the service won't initiate a session with any peer with an unverifiable
                // node record, for example one that advertises a reserved LAN IP address on a WAN
                // network. This is in order to prevent DoS attacks, where some malicious peers may
                // advertise a victim's socket. We will still try and connect to them over RLPx, to
                // be compatible with EL discv5 implementations that don't enforce this security
                // measure.

                trace!(target: "net::discv5",
                    ?enr,
                    %socket,
                    "discovered unverifiable enr, source socket doesn't match socket advertised in ENR"
                );

                metrics.discovered_peers.increment_unverifiable_enrs_raw_total(1);

                self.on_discovered_peer(&enr, socket)
            }
        }
    }

    /// Processes a discovered peer. Returns the peer if it passes the filters.
    pub fn on_discovered_peer(
        &self,
        enr: &Enr<SecretKey>,
        socket: SocketAddr,
    ) -> Option<DiscoveredPeer> {
        let metrics = &self.inner.metrics;
        metrics.discovered_peers_advertised_networks.increment_once_by_network_type(enr);

        let node_record = reachable_node_record(enr, socket);
        if let FilterOutcome::Ignore { reason } = self.filter_discovered_peer(enr) {
            trace!(target: "net::discv5",
                ?enr,
                reason,
                "filtered out discovered peer"
            );

            metrics.discovered_peers.increment_established_sessions_filtered(1);

            return None
        }

        let fork_id = self.get_fork_id(enr).ok();

        trace!(target: "net::discv5",
            ?fork_id,
            ?enr,
            "discovered peer"
        );

        Some(DiscoveredPeer { node_record, fork_id })
    }

    /// Applies filtering rules on an ENR. Returns [`Ok`](FilterOutcome::Ok) if peer should be
    /// passed up to app, and [`Ignore`](FilterOutcome::Ignore) if peer should instead be dropped.
    pub fn filter_discovered_peer(&self, enr: &Enr<SecretKey>) -> FilterOutcome {
        self.inner.discovered_peer_filter.filter(enr)
    }

    /// Returns the [`ForkId`] of the given [`Enr`] w.r.t. the local node's network stack, if field
    /// is set.
    pub fn get_fork_id(&self, enr: &Enr<SecretKey>) -> Result<ForkId, Error> {
        let Some(key) = self.inner.fork_key else { return Err(Error::NetworkStackIdNotConfigured) };
        let fork_id = enr
            .get_decodable::<EnrForkIdEntry>(key)
            .or_else(|| {
                (key != NetworkStackId::ETH)
                    .then(|| {
                        // Fallback: trying to get fork id from Enr with 'eth' as network stack id
                        trace!(target: "net::discv5",
                            key = %String::from_utf8_lossy(key),
                            "Fork id not found for key, trying 'eth'..."
                        );
                        enr.get_decodable::<EnrForkIdEntry>(NetworkStackId::ETH)
                    })
                    .flatten()
            })
            .ok_or_else(|| {
                trace!(target: "net::discv5", "Fork id not found for 'eth' network stack id");
                Error::ForkMissing(key)
            })?
            .map(Into::into)?;

        Ok(fork_id)
    }

    ////////////////////////////////////////////////////////////////////////////////////////////////
    // Node operations
    ////////////////////////////////////////////////////////////////////////////////////////////////

    /// Inserts the RLP encoding of `value` under `key` into the local ENR, re-signing it and
    /// incrementing its sequence number.
    pub fn enr_insert<T: alloy_rlp::Encodable>(&self, key: &str, value: &T) -> Result<(), Error> {
        let shared = &self.inner.shared;
        shared.local_enr.write().insert(key, value, &shared.secret_key)?;
        Ok(())
    }

    /// Looks up the nodes closest to `target`. Returns up to 16 records of the closest nodes that
    /// answered, closest first, or an empty list if the table has no node to start from.
    pub async fn find_node(&self, target: NodeId) -> Result<Vec<Enr<SecretKey>>, Error> {
        self.request(|callback| Command::FindNode { target, callback }).await
    }

    /// Requests the record of a node known only by its enode.
    pub async fn request_enr(&self, node_record: NodeRecord) -> Result<Enr<SecretKey>, Error> {
        let public_key = id2pk(node_record.id).map_err(|_| RequestError::InvalidResponse)?;
        self.request(|callback| Command::RequestEnr {
            node_id: public_key.into(),
            public_key,
            socket: node_record.udp_addr(),
            callback,
        })
        .await
    }

    /// Pings a node.
    pub async fn send_ping(&self, enr: Enr<SecretKey>) -> Result<Pong, Error> {
        self.request(|callback| Command::Ping { enr, callback: Some(callback) }).await
    }

    /// Sends a TALKREQ to a node and returns the payload of its TALKRESP.
    pub async fn talk_req(
        &self,
        enr: Enr<SecretKey>,
        protocol: Vec<u8>,
        request: Vec<u8>,
    ) -> Result<Vec<u8>, Error> {
        self.request(|callback| Command::TalkReq { enr, protocol, request, callback }).await
    }

    /// Returns the node ids of all routing table members.
    pub fn table_entries_id(&self) -> Vec<NodeId> {
        self.inner
            .shared
            .kbuckets
            .read()
            .iter_ref()
            .map(|entry| *entry.node.key.preimage())
            .collect()
    }

    /// Returns the number of connected routing table members.
    pub fn connected_peers(&self) -> usize {
        self.inner
            .shared
            .kbuckets
            .read()
            .iter_ref()
            .filter(|entry| entry.status.is_connected())
            .count()
    }

    /// Returns the number of sessions.
    pub fn active_sessions(&self) -> usize {
        self.inner.shared.active_sessions.load(Ordering::Relaxed)
    }

    ////////////////////////////////////////////////////////////////////////////////////////////////
    // Complementary
    ////////////////////////////////////////////////////////////////////////////////////////////////

    /// Returns the key to use to identify the [`ForkId`] kv-pair on the [`Enr`].
    pub fn fork_key(&self) -> Option<&[u8]> {
        self.inner.fork_key
    }

    /// Sends a command whose callback is built by `command` and waits for the result.
    async fn request<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T, RequestError>>) -> Command,
    ) -> Result<T, Error> {
        let (tx, rx) = oneshot::channel();
        self.inner.commands.send(command(tx)).await.map_err(|_| RequestError::ServiceStopped)?;
        Ok(rx.await.map_err(|_| RequestError::ServiceStopped)??)
    }

    /// Bootstraps the node with configured peers.
    ///
    /// Boot nodes given as an ENR are added to the kbuckets right away, skipping those whose subnet
    /// is full, see [`Error::SubnetLimit`]. Boot nodes given as an enode need their ENR requested
    /// over the wire first, which is driven in the background: an unreachable boot node only
    /// answers after the request timeout, and waiting for that would stall node startup. A boot
    /// node that answers enters the table like any node that answered a request.
    ///
    /// Runs at startup and again whenever a periodic lookup finds the table empty. Returns the
    /// first error other than a full subnet after trying every boot node.
    ///
    /// Must be called inside a runtime, because it may spawn a task to drive the ENR requests.
    fn bootstrap(&self) -> Result<(), Error> {
        let bootstrap_nodes = &self.inner.bootstrap_nodes;
        trace!(target: "net::discv5",
            ?bootstrap_nodes,
            "adding bootstrap nodes .."
        );

        let mut result = Ok(());
        let mut enr_requests = vec![];
        // Every boot node is tried, so that one that cannot be added, e.g. a banned one, does not
        // keep the others out.
        for node in bootstrap_nodes {
            match node {
                BootNode::Enr(node) => {
                    let node_id = node.node_id();
                    if let Err(err) = self.add_node(node.clone()) {
                        debug!(target: "net::discv5", %node_id, %err, "failed adding boot node");
                        if !matches!(err, Error::SubnetLimit) {
                            result = result.and(Err(err));
                        }
                    }
                }
                BootNode::Enode(enode) => {
                    let Ok(public_key) = id2pk(enode.id) else { continue };
                    let (callback, rx) = oneshot::channel();
                    let command = Command::RequestEnr {
                        node_id: public_key.into(),
                        public_key,
                        socket: enode.udp_addr(),
                        callback,
                    };
                    match self.inner.commands.try_send(command) {
                        Ok(()) => enr_requests.push((enode.clone(), rx)),
                        Err(err) => {
                            debug!(target: "net::discv5", ?enode, %err, "failed adding boot node")
                        }
                    }
                }
            }
        }

        // Only the result receivers move into the task, so it does not keep the node alive.
        if !enr_requests.is_empty() {
            task::spawn(
                async move {
                    for (enode, rx) in enr_requests {
                        match rx.await {
                            Ok(Ok(_)) => {}
                            Ok(Err(err)) => {
                                debug!(target: "net::discv5",
                                    ?enode,
                                    %err,
                                    "failed adding boot node"
                                )
                            }
                            Err(_) => return,
                        }
                    }
                }
                .in_current_span(),
            );
        }

        result
    }

    /// Backgrounds regular look up queries, in order to keep kbuckets populated.
    ///
    /// The task holds a weak reference to the node and stops once every handle is dropped.
    fn spawn_populate_kbuckets_bg(
        &self,
        lookup_interval: u64,
        bootstrap_lookup_interval: u64,
        bootstrap_lookup_countdown: u64,
    ) {
        let lookup_interval = Duration::from_secs(lookup_interval);
        let mut kbucket_index = MAX_KBUCKET_INDEX;
        let pulse_lookup_interval = Duration::from_secs(bootstrap_lookup_interval);
        let local_node_id = self.local_enr().node_id();
        let discv5 = Arc::downgrade(&self.inner);
        task::spawn(
            async move {
                // make many fast lookup queries at bootstrap, trying to fill kbuckets at furthest
                // log2distance from local node
                for i in (0..bootstrap_lookup_countdown).rev() {
                    let target = NodeId::random();

                    trace!(target: "net::discv5",
                        %target,
                        bootstrap_boost_runs_countdown=i,
                        lookup_interval=format!("{:#?}", pulse_lookup_interval),
                        "starting bootstrap boost lookup query"
                    );

                    if !lookup_weak(target, &discv5).await {
                        return
                    }

                    reth_concurrency::_async::time::sleep(pulse_lookup_interval).await;
                }

                // initiate regular lookups to populate kbuckets
                loop {
                    // make sure node is connected to each subtree in the network by target
                    // selection (ref kademlia)
                    let target = get_lookup_target(kbucket_index, local_node_id);

                    trace!(target: "net::discv5",
                        %target,
                        lookup_interval=format!("{:#?}", lookup_interval),
                        "starting periodic lookup query"
                    );

                    if !lookup_weak(target, &discv5).await {
                        return
                    }

                    if kbucket_index > DEFAULT_MIN_TARGET_KBUCKET_INDEX {
                        // try to populate bucket one step closer
                        kbucket_index -= 1
                    } else {
                        // start over with bucket furthest away
                        kbucket_index = MAX_KBUCKET_INDEX
                    }

                    reth_concurrency::_async::time::sleep(lookup_interval).await;
                }
            }
            .in_current_span(),
        );
    }

    /// Runs a lookup query.
    async fn lookup(&self, target: NodeId) {
        let metrics = &self.inner.metrics.discovered_peers;
        metrics.set_total_sessions(self.active_sessions());
        let kbucket_peers = self.inner.shared.kbuckets.read().iter_ref().count();
        metrics.set_total_kbucket_peers(kbucket_peers);

        // No boot node answered so far, or bans removed every member. A lookup has no node to
        // start from then, now or later, so the boot nodes are added again.
        if kbucket_peers == 0 &&
            let Err(err) = self.bootstrap()
        {
            debug!(target: "net::discv5", %err, "failed adding boot nodes to the empty table");
        }

        match self.find_node(target).await {
            Err(err) => trace!(target: "net::discv5",
                %err,
                "lookup query failed"
            ),
            Ok(peers) => trace!(target: "net::discv5",
                target=format!("{:#?}", target),
                peers_count=peers.len(),
                peers=format!("[{:#}]", peers.iter()
                    .map(|enr| enr.node_id()
                ).format(", ")),
                "peers returned by lookup query"
            ),
        }

        // `Discv5::connected_peers` can be subset of sessions, not all peers make it
        // into kbuckets, e.g. incoming sessions from peers with
        // unreachable enrs
        debug!(target: "net::discv5",
            connected_peers=self.connected_peers(),
            "connected peers in routing table"
        );
    }
}

impl fmt::Debug for Discv5 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        "{ .. }".fmt(f)
    }
}

/// State of the [`Discv5`] handle.
struct Inner {
    /// Command channel of the service. The service stops once every sender is dropped.
    commands: mpsc::Sender<Command>,
    /// State shared with the service.
    shared: Arc<Shared>,
    /// Key used in kv-pair to ID chain, e.g. 'opstack' or 'eth'.
    fork_key: Option<&'static [u8]>,
    /// Filter applied to a discovered peers before passing it up to app.
    discovered_peer_filter: MustNotIncludeKeys,
    /// Boot nodes, added again by a lookup that finds the table empty.
    bootstrap_nodes: HashSet<BootNode>,
    /// Metrics for the node and filtered discovered peers.
    metrics: Discv5Metrics,
    /// The UDP port the node listens on, the IPv6 one if it listens on both families.
    local_port: u16,
}

/// Result of successfully processing a peer discovered by [`Discv5`].
#[derive(Debug)]
pub struct DiscoveredPeer {
    /// A discovery v4 backwards compatible ENR.
    pub node_record: NodeRecord,
    /// [`ForkId`] extracted from ENR w.r.t. configured
    pub fork_id: Option<ForkId>,
}

/// Builds the local ENR with the supplied key.
///
/// Returns [`Error::Enr`] if the record exceeds the maximum record size, e.g. because of large
/// additional kv-pairs.
pub fn build_local_enr(sk: &SecretKey, config: &Config) -> Result<Enr<SecretKey>, Error> {
    let mut builder = Enr::builder();

    let Config {
        listen_config,
        fork,
        tcp_socket,
        advertised_ipv4,
        advertised_ipv6,
        other_enr_kv_pairs,
        ..
    } = config;

    let v4 = listen_config.ipv4();
    let v6 = listen_config.ipv6();

    // Prefer an explicit advertised IP for ENR IP fields. Listen sockets still supply UDP
    // ports and determine which address-family fields are emitted.
    if let Some(addr) = v4 {
        if let Some(ip) = advertised_ipv4 {
            builder.ip4(*ip);
        } else if *addr.ip() != Ipv4Addr::UNSPECIFIED {
            builder.ip4(*addr.ip());
        }
        builder.udp4(addr.port());
    }
    if let Some(addr) = v6 {
        if let Some(ip) = advertised_ipv6 {
            builder.ip6(*ip);
        } else if *addr.ip() != Ipv6Addr::UNSPECIFIED {
            builder.ip6(*addr.ip());
        }
        builder.udp6(addr.port());
    }
    // Advertise tcp4 when v4 is configured, else tcp6.
    if v4.is_some() {
        builder.tcp4(tcp_socket.port());
    } else if v6.is_some() {
        builder.tcp6(tcp_socket.port());
    }

    // identifies which network node is on
    if let Some((network_stack_id, fork_value)) = fork {
        builder.add_value_rlp(network_stack_id, alloy_rlp::encode(fork_value).into());
    }

    // add other data
    for (key, value) in other_enr_kv_pairs {
        builder.add_value_rlp(key, value.clone().into());
    }

    // enr v4 not to get confused with discv4, independent versioning enr and
    // discovery
    Ok(builder.build(sk)?)
}

/// Runs a lookup if the node is still running. Returns `false` once every handle is dropped.
async fn lookup_weak(target: NodeId, discv5: &Weak<Inner>) -> bool {
    let Some(inner) = discv5.upgrade() else { return false };
    Discv5 { inner }.lookup(target).await;
    true
}

/// Gets the next lookup target, based on which bucket is currently being targeted.
pub fn get_lookup_target(kbucket_index: usize, local_node_id: NodeId) -> NodeId {
    // init target
    let mut target = local_node_id.raw();

    // make sure target has a 'log2distance'-long suffix that differs from local node id
    let bit_offset = MAX_KBUCKET_INDEX.saturating_sub(kbucket_index);
    let (byte, bit) = (bit_offset / 8, bit_offset % 8);
    // Flip the target bit.
    target[byte] ^= 1 << (7 - bit);

    // Randomize the bits after the target.
    let mut rng = rand::rng();
    // Randomize remaining bits in the byte we modified.
    if bit < 7 {
        // Compute the mask of the bits that need to be randomized.
        let bits_to_randomize = 0xff >> (bit + 1);
        // Clear.
        target[byte] &= !bits_to_randomize;
        // Randomize.
        target[byte] |= rng.random::<u8>() & bits_to_randomize;
    }
    // Randomize remaining bytes.
    rng.fill_bytes(&mut target[byte + 1..]);

    target.into()
}

/// Builds the [`NodeRecord`] usable by `RLPx` from the [`Enr`] of a session and the socket
/// the session runs on, which may differ from the socket the record advertises, see
/// [`Event::UnverifiableEnr`].
///
/// NOTE: Fallback solution to be compatible with Geth which includes peers into the discv5
/// WAN topology which, for example, advertise in their ENR that localhost is their UDP IP
/// address. These peers are only discovered if they initiate a connection attempt, and we by
/// such means learn their reachable IP address. If we receive their ENR from any other peer
/// as part of a lookup query, we won't find a reachable IP address on which to dial them by
/// reading their ENR.
fn reachable_node_record(enr: &Enr<SecretKey>, socket: SocketAddr) -> NodeRecord {
    // Use the sender's address as received so discovery IP bans match source sockets.
    let address = socket.ip();
    let udp_port = socket.port();

    let id = pk2id(&enr.public_key());

    // The port must pair with the session socket's address, so select the
    // ENR field by the socket's address family, not by the local node's
    // RLPx listen family: an IPv4 session dials the `tcp` port, an IPv6
    // session the `tcp6` port (falling back to `tcp`).
    // Mapped IPv4 sessions use `tcp`, while the record retains the original socket address.
    let tcp_port = (match address.to_canonical() {
        IpAddr::V4(_) => enr.tcp4(),
        IpAddr::V6(_) => enr.tcp6().or_else(|| enr.tcp4()),
    })
    .unwrap_or(
        // tcp socket is missing from ENR for the session's address family.
        //
        // by default geth runs discv5 and discv4 behind the same udp port (the discv4 default
        // port 30303), so rlpx has a chance of successfully dialing the peer on its discv5
        // udp port if its running geth's p2p code.
        udp_port,
    );

    NodeRecord { address, tcp_port, udp_port, id }
}

#[cfg(test)]
mod test {
    use super::*;
    use alloy_primitives::B512;
    use rand::rng;
    use reth_chainspec::MAINNET;
    use reth_net_kbucket::{InsertResult, Key, MAX_NODES_PER_BUCKET};
    use service::{
        tests::{key_at_distance, start_service_shared},
        KBUCKET_PENDING_TIMEOUT, MAX_NODES_PER_SUBNET_BUCKET,
    };
    use std::net::UdpSocket;

    fn discv5_noop(fork_key: Option<&'static [u8]>) -> Discv5 {
        let (commands, _) = mpsc::channel(1);
        Discv5 {
            inner: Arc::new(Inner {
                commands,
                shared: start_service_shared(),
                fork_key,
                discovered_peer_filter: MustNotIncludeKeys::default(),
                bootstrap_nodes: HashSet::new(),
                metrics: Discv5Metrics::default(),
                local_port: 30303,
            }),
        }
    }

    fn local_config(udp_port: u16) -> Config {
        let discv5_addr: SocketAddr = (Ipv4Addr::LOCALHOST, udp_port).into();
        let rlpx_addr: SocketAddr = "127.0.0.1:30303".parse().unwrap();
        Config::builder(rlpx_addr).listen_config(ListenConfig::from(discv5_addr)).build()
    }

    fn unused_udp_port() -> u16 {
        UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    async fn wait_for_udp_port_release(port: u16, timeout: Duration) {
        let deadline = Instant::now() + timeout;

        loop {
            match UdpSocket::bind(("127.0.0.1", port)) {
                Ok(socket) => {
                    drop(socket);
                    return;
                }
                Err(err) if Instant::now() < deadline => {
                    trace!(target: "net::discv5::test", %port, %err, "waiting for discv5 port release");
                    reth_concurrency::_async::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => panic!("discv5 did not release port {port} before timeout: {err}"),
            }
        }
    }

    async fn next_event(events: &mut mpsc::Receiver<Event>, f: impl Fn(&Event) -> bool) -> Event {
        reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = events.recv().await.expect("event channel open");
                if f(&event) {
                    return event
                }
            }
        })
        .await
        .expect("event before timeout")
    }

    /// Returns one more record of 8.8.8.0/24 than fits the farthest bucket of `discv5`.
    fn full_subnet_records(discv5: &Discv5) -> Vec<Enr<SecretKey>> {
        let local = discv5.local_enr().node_id();
        (1..=MAX_NODES_PER_SUBNET_BUCKET as u8 + 1)
            .map(|host| {
                Enr::builder()
                    .ip4(Ipv4Addr::new(8, 8, 8, host))
                    .udp4(30303)
                    .build(&key_at_distance(local, 256))
                    .unwrap()
            })
            .collect()
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn discv5_releases_port_on_drop() {
        reth_tracing::init_test_tracing();

        let secret_key = SecretKey::new(&mut rng());
        let port = unused_udp_port();

        let (node, updates) =
            Discv5::start(&secret_key, local_config(port)).await.expect("should start discv5");
        drop(updates);
        drop(node);

        wait_for_udp_port_release(port, Duration::from_secs(1)).await;

        let restarted = Discv5::start(&secret_key, local_config(port)).await;
        assert!(restarted.is_ok(), "discv5 failed to rebind dropped port: {restarted:?}");
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn discv5() {
        reth_tracing::init_test_tracing();

        let (node_1, mut stream_1) =
            Discv5::start(&SecretKey::new(&mut rng()), local_config(0)).await.unwrap();
        let node_1_enr = node_1.local_enr();
        let (node_2, mut stream_2) =
            Discv5::start(&SecretKey::new(&mut rng()), local_config(0)).await.unwrap();
        let node_2_enr = node_2.local_enr();
        assert_ne!(node_1.local_port(), 0);
        assert_eq!(node_1_enr.udp4(), Some(node_1.local_port()));

        // add node_2 to node_1's table
        node_1.add_node(node_2_enr.clone()).unwrap();
        assert!(node_1.table_entries_id().contains(&node_2_enr.node_id()));

        // manually trigger connection from node_1 to node_2
        let pong = node_1.send_ping(node_2_enr.clone()).await.unwrap();
        assert_eq!(pong.recipient, node_1_enr.udp4_socket().unwrap().into());

        let event_1 =
            next_event(&mut stream_1, |e| matches!(e, Event::SessionEstablished(..))).await;
        assert!(matches!(
            event_1,
            Event::SessionEstablished(node, socket) if node == node_2_enr && socket == node_2_enr.udp4_socket().unwrap().into()
        ));

        // node_2 pings node_1 back and inserts it once it answers
        let event_2 = next_event(&mut stream_2, |e| matches!(e, Event::NodeInserted { .. })).await;
        assert!(matches!(
            event_2,
            Event::NodeInserted { node_id, replaced } if node_id == node_1_enr.node_id() && replaced.is_none()
        ));
        assert_eq!(node_2.connected_peers(), 1);
        assert_eq!(node_1.connected_peers(), 1);

        // both nodes find each other
        let found = node_2.find_node(NodeId::random()).await.unwrap();
        assert_eq!(found.iter().map(Enr::node_id).collect::<Vec<_>>(), [node_1_enr.node_id()]);
        assert_eq!(
            node_1.request_enr(NodeRecord::try_from(&node_2_enr).unwrap()).await.unwrap(),
            node_2_enr
        );
        // Without anyone handling node 2's events, its TALKREQ is dropped and answered empty.
        drop(stream_2);
        assert_eq!(
            node_1.talk_req(node_2_enr, b"proto".to_vec(), b"hi".to_vec()).await.unwrap(),
            b""
        );
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn unrecognized_frames_are_surfaced() {
        reth_tracing::init_test_tracing();

        let (node, mut events) =
            Discv5::start(&SecretKey::new(&mut rng()), local_config(0)).await.unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let frame = [0xab; 98];
        sender.send_to(&frame, ("127.0.0.1", node.local_port())).unwrap();

        let event = next_event(&mut events, |e| matches!(e, Event::UnrecognizedFrame { .. })).await;
        let Event::UnrecognizedFrame { src_address, packet } = event else { unreachable!() };
        assert_eq!(src_address, sender.local_addr().unwrap());
        assert_eq!(packet, frame);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn add_node_rejects_uncontactable_and_banned() {
        let discv5 = discv5_noop(None);
        let sk = SecretKey::new(&mut rng());
        let no_socket = Enr::builder().tcp4(30303).build(&sk).unwrap();
        assert!(matches!(discv5.add_node(no_socket), Err(Error::NotContactable)));

        let enr = Enr::builder().ip4(Ipv4Addr::new(1, 2, 3, 4)).udp4(30303).build(&sk).unwrap();
        discv5.ban_ip(Ipv4Addr::new(1, 2, 3, 4).into());
        assert!(matches!(discv5.add_node(enr.clone()), Err(Error::Banned)));

        let discv5 = discv5_noop(None);
        discv5.add_node(enr.clone()).unwrap();
        assert_eq!(discv5.table_entries_id(), [enr.node_id()]);
        assert_eq!(discv5.connected_peers(), 0);
        discv5.ban(pk2id(&enr.public_key()), Ipv4Addr::new(1, 2, 3, 4).into());
        assert!(discv5.table_entries_id().is_empty());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn ban_removes_a_pending_node() {
        let discv5 = discv5_noop(None);
        let local = discv5.local_enr().node_id();
        let record = |port: u16| {
            Enr::builder()
                .ip4(Ipv4Addr::LOCALHOST)
                .udp4(port)
                .build(&key_at_distance(local, 256))
                .unwrap()
        };
        let status = |state| NodeStatus { direction: ConnectionDirection::Outgoing, state };
        let mut kbuckets = discv5.inner.shared.kbuckets.write();
        for port in 1..=MAX_NODES_PER_BUCKET as u16 {
            let enr = record(port);
            let inserted = kbuckets.insert_or_update(
                &kbucket_key(enr.node_id()),
                enr,
                status(ConnectionState::Disconnected),
                Instant::now(),
            );
            assert_eq!(inserted, InsertResult::Inserted);
        }
        let pending = record(MAX_NODES_PER_BUCKET as u16 + 1);
        let key = kbucket_key(pending.node_id());
        let now = Instant::now();
        let inserted = kbuckets.insert_or_update(
            &key,
            pending.clone(),
            status(ConnectionState::Connected),
            now,
        );
        assert!(matches!(inserted, InsertResult::Pending { .. }));
        drop(kbuckets);

        discv5.ban(pk2id(&pending.public_key()), Ipv4Addr::LOCALHOST.into());

        let mut kbuckets = discv5.inner.shared.kbuckets.write();
        assert!(matches!(kbuckets.entry(&key), Entry::Absent(_)));
        assert!(kbuckets.apply_pending(now + KBUCKET_PENDING_TIMEOUT).is_empty());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn ban_ip_removes_members_and_pending_nodes() {
        let discv5 = discv5_noop(None);
        let local = discv5.local_enr().node_id();
        let record = |ip: Ipv4Addr, port: u16| {
            Enr::builder().ip4(ip).udp4(port).build(&key_at_distance(local, 256)).unwrap()
        };
        let status = |state| NodeStatus { direction: ConnectionDirection::Outgoing, state };
        let other_ip = record(Ipv4Addr::new(127, 0, 0, 2), 1);
        let mut kbuckets = discv5.inner.shared.kbuckets.write();
        for enr in (2..=MAX_NODES_PER_BUCKET as u16)
            .map(|port| record(Ipv4Addr::LOCALHOST, port))
            .chain([other_ip.clone()])
        {
            let inserted = kbuckets.insert_or_update(
                &kbucket_key(enr.node_id()),
                enr,
                status(ConnectionState::Disconnected),
                Instant::now(),
            );
            assert_eq!(inserted, InsertResult::Inserted);
        }
        let pending = record(Ipv4Addr::LOCALHOST, MAX_NODES_PER_BUCKET as u16 + 1);
        let pending_key = kbucket_key(pending.node_id());
        let now = Instant::now();
        let inserted = kbuckets.insert_or_update(
            &pending_key,
            pending,
            status(ConnectionState::Connected),
            now,
        );
        assert!(matches!(inserted, InsertResult::Pending { .. }));
        drop(kbuckets);

        discv5.ban_ip(Ipv4Addr::LOCALHOST.into());

        assert_eq!(discv5.table_entries_id(), [other_ip.node_id()]);
        let mut kbuckets = discv5.inner.shared.kbuckets.write();
        assert!(matches!(kbuckets.entry(&pending_key), Entry::Absent(_)));
        assert!(kbuckets.apply_pending(now + KBUCKET_PENDING_TIMEOUT).is_empty());
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn add_node_rejects_full_subnet() {
        let discv5 = discv5_noop(None);
        let records = full_subnet_records(&discv5);
        let (over, members) = records.split_last().unwrap();
        for enr in members {
            discv5.add_node(enr.clone()).unwrap();
        }
        assert!(matches!(discv5.add_node(over.clone()), Err(Error::SubnetLimit)));
        // Members are present already.
        discv5.add_node(members[0].clone()).unwrap();
        assert_eq!(
            discv5.table_entries_id().into_iter().collect::<HashSet<_>>(),
            members.iter().map(Enr::node_id).collect()
        );
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn bootstrap_skips_boot_nodes_of_full_subnets() {
        let mut discv5 = discv5_noop(None);
        let boot_nodes = full_subnet_records(&discv5).into_iter().map(BootNode::Enr).collect();
        Arc::get_mut(&mut discv5.inner).unwrap().bootstrap_nodes = boot_nodes;
        discv5.bootstrap().unwrap();
        assert_eq!(discv5.table_entries_id().len(), MAX_NODES_PER_SUBNET_BUCKET);

        // Other errors still abort startup.
        let no_socket = Enr::builder().tcp4(30303).build(&SecretKey::new(&mut rng())).unwrap();
        let boot_nodes = HashSet::from([BootNode::Enr(no_socket)]);
        Arc::get_mut(&mut discv5.inner).unwrap().bootstrap_nodes = boot_nodes;
        assert!(matches!(discv5.bootstrap(), Err(Error::NotContactable)));
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn bootstrap_tries_every_boot_node() {
        let mut discv5 = discv5_noop(None);
        let mut records = (0..=MAX_NODES_PER_BUCKET as u16)
            .map(|i| {
                Enr::builder()
                    .ip4(Ipv4Addr::LOCALHOST)
                    .udp4(40000 + i)
                    .build(&SecretKey::new(&mut rng()))
                    .unwrap()
            })
            .collect::<Vec<_>>();
        let banned = records.pop().unwrap();
        discv5.inner.shared.bans.write().ban_node(banned.node_id(), Instant::now(), None);
        let members = records.iter().map(Enr::node_id).collect::<HashSet<_>>();
        let boot_nodes = records.into_iter().chain([banned]).map(BootNode::Enr).collect();
        Arc::get_mut(&mut discv5.inner).unwrap().bootstrap_nodes = boot_nodes;

        assert!(matches!(discv5.bootstrap(), Err(Error::Banned)));
        assert_eq!(discv5.table_entries_id().into_iter().collect::<HashSet<_>>(), members);
        assert_eq!(members.len(), MAX_NODES_PER_BUCKET);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn lookup_adds_boot_nodes_to_an_empty_table() {
        let mut discv5 = discv5_noop(None);
        let boot_node = Enr::builder()
            .ip4(Ipv4Addr::LOCALHOST)
            .udp4(40000)
            .build(&SecretKey::new(&mut rng()))
            .unwrap();
        let boot_nodes = HashSet::from([BootNode::Enr(boot_node.clone())]);
        Arc::get_mut(&mut discv5.inner).unwrap().bootstrap_nodes = boot_nodes;
        discv5.bootstrap().unwrap();
        assert_eq!(discv5.table_entries_id(), [boot_node.node_id()]);

        // The ban removes the node and is over at once.
        discv5.ban_ip_with(Ipv4Addr::LOCALHOST.into(), Some(Duration::ZERO));
        assert!(discv5.table_entries_id().is_empty());

        discv5.lookup(NodeId::random()).await;
        assert_eq!(discv5.table_entries_id(), [boot_node.node_id()]);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn eip868_value_is_stored_as_rlp() {
        let discv5 = discv5_noop(None);
        let fork_id = MAINNET.latest_fork_id();
        let seq = discv5.local_enr().seq();
        discv5.encode_and_set_eip868_in_local_enr(
            NetworkStackId::ETH.to_vec(),
            EnrForkIdEntry::from(fork_id),
        );
        let enr = discv5.local_enr();
        assert_eq!(enr.seq(), seq + 1);
        assert!(enr.verify());
        let decoded: ForkId =
            enr.get_decodable::<EnrForkIdEntry>(NetworkStackId::ETH).unwrap().unwrap().into();
        assert_eq!(decoded, fork_id);

        discv5.enr_insert("ip", &Ipv4Addr::new(5, 6, 7, 8)).unwrap();
        assert_eq!(discv5.local_enr().ip4(), Some(Ipv4Addr::new(5, 6, 7, 8)));
    }

    #[test]
    fn discovered_enr_disc_socket_missing() {
        reth_tracing::init_test_tracing();

        // rig test
        const REMOTE_RLPX_PORT: u16 = 30303;
        let remote_socket = "104.28.44.25:9000".parse().unwrap();
        let remote_key = SecretKey::new(&mut rng());
        let remote_enr = Enr::builder().tcp4(REMOTE_RLPX_PORT).build(&remote_key).unwrap();

        let discv5 = discv5_noop(None);

        // test
        let filtered_peer = discv5.on_discovered_peer(&remote_enr, remote_socket);

        assert_eq!(
            NodeRecord {
                address: remote_socket.ip(),
                udp_port: remote_socket.port(),
                tcp_port: REMOTE_RLPX_PORT,
                id: pk2id(&remote_enr.public_key()),
            },
            filtered_peer.unwrap().node_record
        )
    }

    #[test]
    fn unverifiable_enr_dials_the_session_socket() {
        let discv5 = discv5_noop(None);
        let socket: SocketAddr = "104.28.44.25:9000".parse().unwrap();
        let enr = Enr::builder()
            .ip4(Ipv4Addr::new(203, 0, 113, 7))
            .udp4(30303)
            .tcp4(30303)
            .build(&SecretKey::new(&mut rng()))
            .unwrap();

        // A peer behind NAT still gets its session socket as the dial address.
        let nat = Event::UnverifiableEnr { enr: enr.clone(), socket };
        assert_eq!(
            discv5.on_discv5_update(nat).unwrap().node_record,
            NodeRecord {
                address: socket.ip(),
                udp_port: socket.port(),
                tcp_port: 30303,
                id: pk2id(&enr.public_key()),
            }
        );
    }

    #[test]
    fn reachable_tcp_port_follows_session_address_family() {
        // Regression test for https://github.com/paradigmxyz/reth/issues/27734:
        // the TCP port paired with the session socket's IP must come from the
        // ENR field of the *session's* address family, not the local node's
        // RLPx listen family.
        const TCP4_PORT: u16 = 30304;
        const TCP6_PORT: u16 = 30306;
        let remote_key = SecretKey::new(&mut rng());
        let remote_enr = Enr::builder().tcp4(TCP4_PORT).tcp6(TCP6_PORT).build(&remote_key).unwrap();

        let v4_socket: SocketAddr = "127.0.0.1:30305".parse().unwrap();
        let v6_socket: SocketAddr = "[::1]:30307".parse().unwrap();

        let record = reachable_node_record(&remote_enr, v4_socket);
        assert_eq!(record.tcp_port, TCP4_PORT, "v4 session must dial the tcp4 port");
        assert_eq!(record.address, v4_socket.ip());
        assert_eq!(record.udp_port, v4_socket.port());

        let record = reachable_node_record(&remote_enr, v6_socket);
        assert_eq!(record.tcp_port, TCP6_PORT, "v6 session must dial the tcp6 port");
        assert_eq!(record.address, v6_socket.ip());
        assert_eq!(record.udp_port, v6_socket.port());
    }

    #[test]
    fn reachable_ipv4_mapped_session_uses_tcp4() {
        const TCP4_PORT: u16 = 30304;
        const TCP6_PORT: u16 = 30306;
        let remote_key = SecretKey::new(&mut rng());
        let remote_enr = Enr::builder().tcp4(TCP4_PORT).tcp6(TCP6_PORT).build(&remote_key).unwrap();
        let mapped_socket: SocketAddr = "[::ffff:104.28.44.25]:9000".parse().unwrap();

        let discv5 = discv5_noop(None);

        let record = reachable_node_record(&remote_enr, mapped_socket);
        assert_eq!(record.tcp_port, TCP4_PORT);
        assert_eq!(record.address, mapped_socket.ip());
        assert_eq!(record.udp_port, mapped_socket.port());

        let peer = discv5.on_discovered_peer(&remote_enr, mapped_socket).unwrap();
        assert_eq!(peer.node_record, record);
    }

    #[test]
    fn reachable_tcp_port_v6_session_falls_back_to_tcp4() {
        // A v6 session whose ENR carries only a `tcp` (v4) port uses that port
        // rather than the session's UDP port.
        const TCP4_PORT: u16 = 30304;
        let remote_key = SecretKey::new(&mut rng());
        let remote_enr = Enr::builder().tcp4(TCP4_PORT).build(&remote_key).unwrap();

        let v6_socket: SocketAddr = "[::1]:30307".parse().unwrap();

        let record = reachable_node_record(&remote_enr, v6_socket);
        assert_eq!(record.tcp_port, TCP4_PORT);
    }

    #[test]
    fn reachable_tcp_port_missing_falls_back_to_udp_port() {
        // No TCP port in the ENR at all: keep the long-standing fallback to
        // the session's UDP port, for either session family.
        let remote_key = SecretKey::new(&mut rng());
        let remote_enr = Enr::builder().build(&remote_key).unwrap();

        let v4_socket: SocketAddr = "127.0.0.1:30305".parse().unwrap();
        assert_eq!(reachable_node_record(&remote_enr, v4_socket).tcp_port, 30305);
        let v6_socket: SocketAddr = "[::1]:30307".parse().unwrap();
        assert_eq!(reachable_node_record(&remote_enr, v6_socket).tcp_port, 30307);
    }

    #[test]
    fn select_lookup_target() {
        for bucket_index in 0..=MAX_KBUCKET_INDEX {
            let local_node_id = NodeId::random();
            let target = get_lookup_target(bucket_index, local_node_id);

            let local_node_id = Key::new_raw(local_node_id, local_node_id.raw());
            let target = Key::new_raw(target, target.raw());

            assert_eq!(local_node_id.log2_distance(&target), Some(bucket_index as u64 + 1));
        }
    }

    #[test]
    fn build_enr_from_config() {
        const TCP_PORT: u16 = 30303;
        let fork_id = MAINNET.latest_fork_id();

        let config = Config::builder((Ipv4Addr::UNSPECIFIED, TCP_PORT).into())
            .fork(NetworkStackId::ETH, fork_id)
            .build();

        let sk = SecretKey::new(&mut rng());
        let enr = build_local_enr(&sk, &config).unwrap();

        let decoded_fork_id = enr
            .get_decodable::<EnrForkIdEntry>(NetworkStackId::ETH)
            .unwrap()
            .map(Into::into)
            .unwrap();

        assert_eq!(fork_id, decoded_fork_id);
        assert_eq!(TCP_PORT, enr.tcp4().unwrap()); // listen config is defaulting to ip mode ipv4
    }

    #[test]
    fn build_enr_rejects_oversized_record() {
        let config = Config::builder((Ipv4Addr::UNSPECIFIED, 30303).into())
            .add_enr_kv_pair(b"big", alloy_rlp::encode(B512::ZERO.repeat(5)).into())
            .build();
        let sk = SecretKey::new(&mut rng());
        assert!(matches!(
            build_local_enr(&sk, &config),
            Err(Error::Enr(::enr::Error::ExceedsMaxSize))
        ));
    }

    #[test]
    fn get_fork_id_with_different_network_stack_ids() {
        let fork_id = MAINNET.latest_fork_id();
        let sk = SecretKey::new(&mut rng());

        // Test 1: ENR with OPEL fork ID, Discv5 configured for OPEL
        let enr_with_opel = Enr::builder()
            .add_value_rlp(
                NetworkStackId::OPEL,
                alloy_rlp::encode(EnrForkIdEntry::from(fork_id)).into(),
            )
            .build(&sk)
            .unwrap();

        let discv5 = discv5_noop(Some(NetworkStackId::OPEL));
        assert_eq!(discv5.get_fork_id(&enr_with_opel).unwrap(), fork_id);

        // Test 2: ENR with ETH fork ID, Discv5 configured for OPEL (fallback to ETH)
        let enr_with_eth = Enr::builder()
            .add_value_rlp(
                NetworkStackId::ETH,
                alloy_rlp::encode(EnrForkIdEntry::from(fork_id)).into(),
            )
            .build(&sk)
            .unwrap();

        assert_eq!(discv5.get_fork_id(&enr_with_eth).unwrap(), fork_id);

        // Test 3: ENR with neither OPEL nor ETH fork ID (should fail)
        let enr_without_network_stack_id = Enr::empty(&sk).unwrap();
        assert!(matches!(
            discv5.get_fork_id(&enr_without_network_stack_id),
            Err(Error::ForkMissing(NetworkStackId::OPEL))
        ));

        // Test 4: discv5 without network stack id configured (should fail)
        let discv5 = discv5_noop(None);
        assert!(matches!(
            discv5.get_fork_id(&enr_without_network_stack_id),
            Err(Error::NetworkStackIdNotConfigured)
        ));
    }
}
