//! Discovery support for the network.

use crate::{
    cache::LruMap,
    error::{NetworkError, ServiceKind},
};
use enr::Enr;
use futures::{FutureExt, StreamExt};
use reth_concurrency::{_async::task::JoinHandle, sync::time::Instant};
use reth_discv4::{DiscoveryUpdate, Discv4, Discv4Config};
use reth_discv5::{DiscoveredPeer, Discv5, ListenConfig};
use reth_dns_discovery::{
    DnsDiscoveryConfig, DnsDiscoveryHandle, DnsDiscoveryService, DnsNodeRecordUpdate, DnsResolver,
};
use reth_ethereum_forks::{EnrForkIdEntry, ForkId};
use reth_net_nat::{NatResolver, ResolveNatInterval};
use reth_network_api::{DiscoveredEvent, DiscoveryEvent};
use reth_network_peers::{NodeRecord, PeerId};
use reth_network_types::PeerAddr;
use secp256k1::SecretKey;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::{net::UdpSocket, sync::mpsc};
use tokio_stream::{wrappers::ReceiverStream, Stream};
use tracing::{debug, trace};

/// Default max capacity for cache of discovered peers.
///
/// Default is 10 000 peers.
pub const DEFAULT_MAX_CAPACITY_DISCOVERED_PEERS_CACHE: u32 = 10_000;

/// How often discv5-only nodes refresh their external IP.
///
/// Matches the default interval of discv4.
const RESOLVE_EXTERNAL_IP_INTERVAL: Duration = Duration::from_secs(60 * 5);

/// An abstraction over the configured discovery protocol.
///
/// Listens for new discovered nodes and emits events for discovered nodes and their
/// address.
#[derive(Debug)]
pub struct Discovery {
    /// All nodes discovered via discovery protocol.
    ///
    /// These nodes can be ephemeral and are updated via the discovery protocol.
    discovered_nodes: LruMap<PeerId, (PeerAddr, AddrTrust)>,
    /// Local ENR of the discovery v4 service (discv5 ENR has same [`PeerId`]).
    local_enr: NodeRecord,
    /// Handler to interact with the Discovery v4 service
    discv4: Option<Discv4>,
    /// All KAD table updates from the discv4 service.
    discv4_updates: Option<ReceiverStream<DiscoveryUpdate>>,
    /// The handle to the spawned discv4 service
    _discv4_service: Option<JoinHandle<()>>,
    /// Handler to interact with the Discovery v5 service
    discv5: Option<Discv5>,
    /// All KAD table updates from the discv5 service.
    discv5_updates: Option<ReceiverStream<reth_discv5::Event>>,
    /// Background task that, in shared-port mode, drains `UnrecognizedFrame`s from discv5 and
    /// feeds them into the discv4 ingress so packets advance without polling `Discovery`.
    #[cfg_attr(
        all(feature = "fuzz", dst),
        expect(
            clippy::disallowed_types,
            reason = "The discv5 UDP relay runs on the native service runtime, outside DST."
        )
    )]
    _discv5_forwarder: Option<tokio::task::JoinHandle<()>>,
    /// Handler to interact with the DNS discovery service
    _dns_discovery: Option<DnsDiscoveryHandle>,
    /// Updates from the DNS discovery service.
    dns_discovery_updates: Option<ReceiverStream<DnsNodeRecordUpdate>>,
    /// The handle to the spawned DNS discovery service
    _dns_disc_service: Option<JoinHandle<()>>,
    /// Events buffered until polled.
    queued_events: VecDeque<QueuedDiscoveryEvent>,
    /// List of listeners subscribed to discovery events.
    discovery_listeners: Vec<mpsc::UnboundedSender<DiscoveryEvent>>,
    /// Resolves the external IP for discv5 when discv4 is disabled.
    nat_resolver: Option<ResolveNatInterval>,
}

impl Discovery {
    /// Spawns the discovery service.
    ///
    /// This will spawn the [`reth_discv4::Discv4Service`] onto a new task and establish a listener
    /// channel to receive all discovered nodes. When only discv5 is enabled, `nat` periodically
    /// resolves its advertised external IP without waiting for peer votes. When ENR updates are
    /// disabled or discv5 checks inbound connectivity, only explicit `extip` or `extaddr` settings
    /// are applied.
    #[cfg_attr(
        all(feature = "fuzz", dst),
        expect(
            clippy::disallowed_methods,
            clippy::disallowed_types,
            reason = "The pre-existing discv5 UDP relay belongs to the native external service, not DST."
        )
    )]
    pub async fn new(
        tcp_addr: SocketAddr,
        discovery_v4_addr: SocketAddr,
        sk: SecretKey,
        discv4_config: Option<Discv4Config>,
        mut discv5_config: Option<reth_discv5::Config>, // contains discv5 listen address
        dns_discovery_config: Option<DnsDiscoveryConfig>,
        nat: Option<NatResolver>,
    ) -> Result<Self, NetworkError> {
        // setup discv4 with the discovery address and tcp port
        let local_enr =
            NodeRecord::from_secret_key(discovery_v4_addr, &sk).with_tcp_port(tcp_addr.port());

        // For IPv6 we set IPV6_V6ONLY=true so an IPv4 sibling socket on the same port doesn't
        // clash with the IPv6 one (Linux's default of V6ONLY=0 has IPv6 also claim the IPv4
        // port via mapped addresses), matching how discv5 binds its `DualStack` sockets.
        let bind_socket = async |addr: SocketAddr| {
            let result = match addr {
                SocketAddr::V4(_) => UdpSocket::bind(addr).await,
                SocketAddr::V6(_) => (|| {
                    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
                    socket.set_only_v6(true)?;
                    socket.set_nonblocking(true)?;
                    socket.bind(&addr.into())?;
                    UdpSocket::from_std(socket.into())
                })(),
            };
            result
                .map(Arc::new)
                .map_err(|err| NetworkError::from_io_error(err, ServiceKind::Discovery(addr)))
        };

        // In shared-port mode, bind the shared socket and start discv4 without its own receive
        // loop. Unrecognized frames from discv5 will be forwarded to the ingress handler, and
        // discv5's opposite-family sibling socket doubles as discv4's secondary-family egress.
        // The sibling binds at the shared port that discv4 advertises for both families, not at
        // discv5's configured opposite-family port, and serves egress and replies only. Node
        // config has no second-family external IP source, so the discv4 ENR advertises only the
        // discovery address family. The discv5 ENR carries the dual-stack advertisement.
        let (discv4, discv4_updates, _discv4_service, discv4_ingress, shared_sockets) =
            if let Some(mut config) = discv4_config {
                if let Some(discv5_config) = &mut discv5_config &&
                    discv5_config.has_matching_socket(discovery_v4_addr)
                {
                    let socket = bind_socket(discovery_v4_addr).await?;
                    let shared_port = socket
                        .local_addr()
                        .map_err(|err| {
                            NetworkError::from_io_error(
                                err,
                                ServiceKind::Discovery(discovery_v4_addr),
                            )
                        })?
                        .port();

                    let secondary_addr =
                        discv5_config.listen_config().sibling_addr(discovery_v4_addr, shared_port);
                    let secondary_socket = match secondary_addr {
                        Some(addr) => Some(bind_socket(addr).await?),
                        None => None,
                    };

                    if secondary_socket.is_some() {
                        // The TCP listener's family can differ from the primary discovery socket.
                        let (tcp4, tcp6) = if tcp_addr.is_ipv4() {
                            (tcp_addr.port(), 0)
                        } else {
                            (0, tcp_addr.port())
                        };
                        config.add_eip868_pair("tcp", tcp4);
                        config.add_eip868_pair("tcp6", tcp6);
                    }

                    let (discv4, mut discv4_service, ingress) = Discv4::bind_shared(
                        socket.clone(),
                        secondary_socket.clone(),
                        local_enr,
                        sk,
                        config,
                    )
                    .map_err(|err| {
                        NetworkError::from_io_error(err, ServiceKind::Discovery(discovery_v4_addr))
                    })?;

                    let discv4_updates = discv4_service.update_stream();
                    let discv4_service = discv4_service.spawn();
                    debug!(target:"net", ?discovery_v4_addr, "started discovery v4 (shared port)");
                    (
                        Some(discv4),
                        Some(discv4_updates),
                        Some(discv4_service),
                        Some(ingress),
                        Some((socket, secondary_socket)),
                    )
                } else {
                    let (discv4, mut discv4_service) =
                        Discv4::bind(discovery_v4_addr, local_enr, sk, config).await.map_err(
                            |err| {
                                NetworkError::from_io_error(
                                    err,
                                    ServiceKind::Discovery(discovery_v4_addr),
                                )
                            },
                        )?;
                    let discv4_updates = discv4_service.update_stream();
                    // spawn the service
                    let discv4_service = discv4_service.spawn();

                    debug!(target:"net", ?discovery_v4_addr, "started discovery v4");

                    (Some(discv4), Some(discv4_updates), Some(discv4_service), None, None)
                }
            } else {
                (None, None, None, None, None)
            };

        // Discv4 resolves its own external IP when enabled.
        let nat_resolver = if discv4.is_none() &&
            let Some(config) = &mut discv5_config
        {
            nat.filter(|nat| match nat {
                NatResolver::None => false,
                // Use the address or hostname explicitly configured by the operator.
                NatResolver::ExternalIp(_) | NatResolver::ExternalAddr(_) => true,
                // Preserve manual addresses and let discv5 handle reachability checks. Its check
                // for incoming connections starts when peer votes change the advertised address.
                _ => config.enr_update() && config.auto_nat_listen_duration().is_none(),
            })
            .map(|nat| ResolveNatInterval::interval(nat, RESOLVE_EXTERNAL_IP_INTERVAL))
        } else {
            None
        };

        // Start discv5, wiring in the shared socket if in shared-port mode.
        let (discv5, discv5_updates) = if let Some(mut config) = discv5_config {
            // Set OS-assigned advertised RLPx ports to the bound listener port.
            set_bound_rlpx_port_if_unset(&mut config, tcp_addr.port());

            if let Some((primary, secondary)) = shared_sockets {
                let (ipv4, ipv6) = if discovery_v4_addr.is_ipv4() {
                    (Some(primary), secondary)
                } else {
                    (secondary, Some(primary))
                };
                *config.listen_config_mut() = ListenConfig::FromSockets { ipv4, ipv6 };
            }

            let (discv5, discv5_updates) = Discv5::start(&sk, config).await?;
            debug!(target:"net", discovery_v5_enr=?discv5.local_enr(), "started discovery v5");
            (Some(discv5), Some(discv5_updates))
        } else {
            (None, None)
        };

        // In shared-port mode, spawn a task that peels `UnrecognizedFrame` events off the discv5
        // update stream and feeds them into discv4's ingress. Other events are forwarded through
        // a new channel that `Discovery::poll` reads. This keeps both protocols moving without
        // requiring the main `Discovery::poll` loop to be driven for packets to be routed.
        let (discv5_updates, _discv5_forwarder) = match (discv4_ingress, discv5_updates) {
            (Some(mut ingress), Some(mut updates)) => {
                let (tx, rx) = mpsc::channel(updates.max_capacity());
                let handle = tokio::spawn(
                    async move {
                        while let Some(event) = updates.recv().await {
                            if let reth_discv5::Event::UnrecognizedFrame { src_address, packet } =
                                &event
                            {
                                ingress.handle_packet(packet, *src_address).await;
                                continue;
                            }
                            if tx.send(event).await.is_err() {
                                break;
                            }
                        }
                    }
                    .boxed(),
                );
                (Some(ReceiverStream::new(rx)), Some(handle))
            }
            (_, updates) => (updates.map(ReceiverStream::new), None),
        };

        // setup DNS discovery
        let (_dns_discovery, dns_discovery_updates, _dns_disc_service) =
            if let Some(dns_config) = dns_discovery_config {
                let (mut service, dns_disc) = DnsDiscoveryService::new_pair(
                    Arc::new(DnsResolver::from_system_conf()?),
                    dns_config,
                );
                let dns_discovery_updates = service.node_record_stream();
                let dns_disc_service = service.spawn();
                (Some(dns_disc), Some(dns_discovery_updates), Some(dns_disc_service))
            } else {
                (None, None, None)
            };

        Ok(Self {
            discovery_listeners: Default::default(),
            local_enr,
            discv4,
            discv4_updates,
            _discv4_service,
            discv5,
            discv5_updates,
            _discv5_forwarder,
            discovered_nodes: LruMap::new(DEFAULT_MAX_CAPACITY_DISCOVERED_PEERS_CACHE),
            queued_events: Default::default(),
            _dns_disc_service,
            _dns_discovery,
            dns_discovery_updates,
            nat_resolver,
        })
    }

    /// Registers a listener for receiving [`DiscoveryEvent`] updates.
    pub(crate) fn add_listener(&mut self, tx: mpsc::UnboundedSender<DiscoveryEvent>) {
        self.discovery_listeners.push(tx);
    }

    /// Notifies all registered listeners with the provided `event`.
    #[inline]
    fn notify_listeners(&mut self, event: &DiscoveryEvent) {
        self.discovery_listeners.retain_mut(|listener| listener.send(event.clone()).is_ok());
    }

    /// Updates the `eth:ForkId` field in discv4/discv5.
    pub(crate) fn update_fork_id(&self, fork_id: ForkId) {
        if let Some(discv4) = &self.discv4 {
            // use forward-compatible forkid entry
            discv4.set_eip868_rlp(b"eth".to_vec(), EnrForkIdEntry::from(fork_id))
        }
        if let Some(discv5) = &self.discv5 {
            discv5
                .encode_and_set_eip868_in_local_enr(b"eth".to_vec(), EnrForkIdEntry::from(fork_id))
        }
    }

    /// Bans the [`IpAddr`] in the discovery service for the given duration.
    pub(crate) fn ban_ip(&self, ip: IpAddr, duration: Duration) {
        if let Some(discv4) = &self.discv4 {
            discv4.ban_ip_until(ip, Instant::now() + duration)
        }
        if let Some(discv5) = &self.discv5 {
            discv5.ban_ip_with(ip, Some(duration))
        }
    }

    /// Bans the [`PeerId`] and [`IpAddr`] in the discovery service for the given duration.
    pub(crate) fn ban(&self, peer_id: PeerId, ip: IpAddr, duration: Duration) {
        if let Some(discv4) = &self.discv4 {
            discv4.ban_until(peer_id, ip, Instant::now() + duration)
        }
        if let Some(discv5) = &self.discv5 {
            discv5.ban_with(peer_id, ip, Some(duration))
        }
    }

    /// Returns a shared reference to the discv4.
    pub fn discv4(&self) -> Option<Discv4> {
        self.discv4.clone()
    }

    /// Returns the id with which the local node identifies itself in the network
    pub(crate) const fn local_id(&self) -> PeerId {
        self.local_enr.id // local discv4 and discv5 have same id, since signed with same secret key
    }

    /// Add a node to the discv4 table.
    pub(crate) fn add_discv4_node(&self, node: NodeRecord) {
        if let Some(discv4) = &self.discv4 {
            discv4.add_node(node);
        }
    }

    /// Returns discv5 handle.
    pub fn discv5(&self) -> Option<Discv5> {
        self.discv5.clone()
    }

    /// Add a node to the discv4 table.
    pub(crate) fn add_discv5_node(&self, enr: Enr<SecretKey>) -> Result<(), NetworkError> {
        if let Some(discv5) = &self.discv5 {
            discv5.add_node(enr).map_err(NetworkError::Discv5Error)?;
        }

        Ok(())
    }

    /// Processes an incoming [`NodeRecord`] update from a discovery service
    fn on_node_record_update(
        &mut self,
        record: NodeRecord,
        fork_id: Option<ForkId>,
        trust: AddrTrust,
    ) {
        let peer_id = record.id;
        let tcp_addr = record.tcp_addr();
        if tcp_addr.port() == 0 {
            // useless peer for p2p
            return
        }
        let udp_addr = record.udp_addr();
        let addr = PeerAddr::new(tcp_addr, Some(udp_addr));
        // Forward again only if the TCP endpoint changed, not just the UDP port, or if it is now
        // trusted more, because the peers manager may have ignored it before.
        if let Some((known, known_trust)) = self.discovered_nodes.get(&peer_id) &&
            trust <= *known_trust &&
            known.tcp().port() == tcp_addr.port() &&
            known.tcp().ip().to_canonical() == tcp_addr.ip().to_canonical()
        {
            return
        }
        self.discovered_nodes.insert(peer_id, (addr, trust));
        self.queued_events.push_back(QueuedDiscoveryEvent {
            event: DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued { peer_id, addr, fork_id }),
            trust,
        });
    }

    /// Forwards a referred discv4 [`NodeRecord`] only for unknown nodes, as its TCP port may be
    /// forged. The peers manager also keeps the address of a peer it already knows.
    fn on_referred_node_record(&mut self, record: NodeRecord) {
        if self.discovered_nodes.get(&record.id).is_none() {
            self.on_node_record_update(record, None, AddrTrust::Referred);
        }
    }

    fn on_discv4_update(&mut self, update: DiscoveryUpdate) {
        match update {
            DiscoveryUpdate::Added(record) | DiscoveryUpdate::DiscoveredAtCapacity(record) => {
                self.on_referred_node_record(record);
            }
            DiscoveryUpdate::Updated(record) => {
                self.on_node_record_update(record, None, AddrTrust::Port);
            }
            DiscoveryUpdate::EnrForkId(node, fork_id) => {
                self.queued_events.push_back(QueuedDiscoveryEvent {
                    event: DiscoveryEvent::EnrForkId(node, fork_id),
                    trust: AddrTrust::Referred,
                })
            }
            DiscoveryUpdate::Removed(peer_id) => {
                self.discovered_nodes.remove(&peer_id);
            }
            DiscoveryUpdate::Batch(updates) => {
                for update in updates {
                    self.on_discv4_update(update);
                }
            }
        }
    }

    /// Forwards the last discovered address of a removed peer again, unless it is `failed_addr`.
    ///
    /// The peers manager ignores a new discv4 IP while the dials of a peer work.
    pub(crate) fn retry_discovered(
        &mut self,
        peer_id: PeerId,
        failed_addr: SocketAddr,
        fork_id: Option<ForkId>,
    ) {
        if let Some(&(addr, trust)) = self.discovered_nodes.peek(&peer_id) &&
            (addr.tcp().port() != failed_addr.port() ||
                addr.tcp().ip().to_canonical() != failed_addr.ip().to_canonical())
        {
            self.queued_events.push_back(QueuedDiscoveryEvent {
                event: DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued {
                    peer_id,
                    addr,
                    fork_id,
                }),
                trust,
            });
        }
    }

    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<QueuedDiscoveryEvent> {
        loop {
            // Drain all buffered events first
            if let Some(event) = self.queued_events.pop_front() {
                self.notify_listeners(&event.event);
                return Poll::Ready(event)
            }

            // drain the discv4 update stream
            while let Some(Poll::Ready(Some(update))) =
                self.discv4_updates.as_mut().map(|updates| updates.poll_next_unpin(cx))
            {
                self.on_discv4_update(update)
            }

            // drain the discv5 update stream
            while let Some(Poll::Ready(Some(update))) =
                self.discv5_updates.as_mut().map(|updates| updates.poll_next_unpin(cx))
            {
                if let Some(discv5) = self.discv5.as_mut() &&
                    let Some(DiscoveredPeer { node_record, fork_id }) =
                        discv5.on_discv5_update(update)
                {
                    self.on_node_record_update(node_record, fork_id, AddrTrust::Endpoint);
                }
            }

            // drain the dns update stream
            while let Some(Poll::Ready(Some(update))) =
                self.dns_discovery_updates.as_mut().map(|updates| updates.poll_next_unpin(cx))
            {
                self.add_discv4_node(update.node_record);
                if let Err(err) = self.add_discv5_node(update.enr) {
                    trace!(target: "net::discovery",
                        %err,
                        "failed adding node discovered by dns to discv5"
                    );
                }
                self.on_node_record_update(update.node_record, update.fork_id, AddrTrust::Endpoint);
            }

            while let Some(Poll::Ready(ip)) =
                self.nat_resolver.as_mut().map(|resolver| resolver.poll_tick(cx))
            {
                if let Some(ip) = ip {
                    self.on_external_ip(ip);
                }
            }

            if self.queued_events.is_empty() {
                return Poll::Pending
            }
        }
    }

    /// Updates discv5's advertised IP without changing ports or address families.
    ///
    /// Discv4 owns its NAT resolution and updates its own node record and ENR, so only
    /// discv5 needs an update here.
    fn on_external_ip(&self, external_ip: IpAddr) {
        let Some(discv5) = &self.discv5 else { return };
        let enr = discv5.local_enr();
        // TCP and UDP share the ENR IP fields. Preserve their ports, including ports learned
        // from peer votes, and only update address families the service is listening on.
        let result = match external_ip {
            IpAddr::V4(ip) if enr.udp4().is_some() && enr.ip4() != Some(ip) => {
                discv5.enr_insert("ip", &ip)
            }
            IpAddr::V6(ip) if enr.udp6().is_some() && enr.ip6() != Some(ip) => {
                discv5.enr_insert("ip6", &ip)
            }
            _ => return,
        };
        match result {
            Ok(()) => debug!(target: "net::discovery", ?external_ip, "Updated external IP"),
            Err(err) => {
                debug!(target: "net::discovery", ?external_ip, %err, "Failed to update external IP");
            }
        }
    }
}

const fn set_bound_rlpx_port_if_unset(config: &mut reth_discv5::Config, port: u16) {
    if config.rlpx_socket().port() == 0 {
        config.set_rlpx_port(port);
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        if let Some(discv4) = &self.discv4 {
            discv4.terminate();
        }
        if let Some(handle) = self._discv4_service.take() {
            handle.abort();
        }
        if let Some(handle) = self._discv5_forwarder.take() {
            handle.abort();
        }
        if let Some(handle) = self._dns_disc_service.take() {
            handle.abort();
        }
    }
}

impl Stream for Discovery {
    type Item = DiscoveryEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(Some(ready!(self.get_mut().poll(cx)).event))
    }
}

/// A [`DiscoveryEvent`] buffered until polled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueuedDiscoveryEvent {
    /// The event.
    pub(crate) event: DiscoveryEvent,
    /// How much of the event's address may replace the one of a known peer.
    pub(crate) trust: AddrTrust,
}

/// How much of a discovered address may replace the one of a known peer, from least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AddrTrust {
    /// Nothing, because the TCP port may come from a discv4 referral and be forged.
    Referred,
    /// The ports, which the node confirmed over discv4. Another host can relay the node's signed
    /// packets, so they don't prove its IP.
    Port,
    /// The IP and the ports, from a discv5 session or a signed DNS record.
    Endpoint,
}

#[cfg(test)]
impl Discovery {
    /// Returns a [`Self::noop`] instance that already forwarded `node`.
    pub(crate) fn noop_with_node(node: NodeRecord, trust: AddrTrust) -> Self {
        let mut discovery = Self::noop();
        discovery.discovered_nodes = LruMap::new(1);
        discovery.on_node_record_update(node, None, trust);
        discovery.queued_events.clear();
        discovery
    }

    /// Returns a Discovery instance that does nothing and is intended for testing purposes.
    ///
    /// NOTE: This instance does nothing
    pub(crate) fn noop() -> Self {
        let (_discovery_listeners, _): (mpsc::UnboundedSender<DiscoveryEvent>, _) =
            mpsc::unbounded_channel();

        Self {
            discovered_nodes: LruMap::new(0),
            local_enr: NodeRecord {
                address: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
                tcp_port: 0,
                udp_port: 0,
                id: PeerId::random(),
            },
            discv4: Default::default(),
            discv4_updates: Default::default(),
            _discv4_service: Default::default(),
            _discv5_forwarder: None,
            discv5: None,
            discv5_updates: None,
            queued_events: Default::default(),
            _dns_discovery: None,
            dns_discovery_updates: None,
            _dns_disc_service: None,
            discovery_listeners: Default::default(),
            nat_resolver: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_ethereum_forks::ForkHash;
    use std::{
        net::{Ipv4Addr, Ipv6Addr, SocketAddrV4},
        time::Duration,
    };

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_discovery_setup() {
        let (secret_key, _) = secp256k1::generate_keypair(&mut rand::rng());
        let discovery_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
        let _discovery = Discovery::new(
            discovery_addr,
            discovery_addr,
            secret_key,
            Default::default(),
            None,
            Default::default(),
            None,
        )
        .await
        .unwrap();
    }

    use reth_discv4::Discv4ConfigBuilder;
    use reth_network_peers::pk2id;
    use tracing::trace;

    async fn start_discovery_node(udp_port_discv4: u16, udp_port_discv5: u16) -> Discovery {
        let secret_key = SecretKey::new(&mut rand::rng());

        let discv4_addr = format!("127.0.0.1:{udp_port_discv4}").parse().unwrap();
        let discv5_addr: SocketAddr = format!("127.0.0.1:{udp_port_discv5}").parse().unwrap();

        // disable `NatResolver`
        let discv4_config = Discv4ConfigBuilder::default().external_ip_resolver(None).build();

        let discv5_config = reth_discv5::Config::builder(discv5_addr)
            .listen_config(ListenConfig::from(discv5_addr))
            .build();

        Discovery::new(
            discv4_addr,
            discv4_addr,
            secret_key,
            Some(discv4_config),
            Some(discv5_config),
            None,
            None,
        )
        .await
        .expect("should build discv5 with discv4 downgrade")
    }

    async fn start_discv5_only(config: reth_discv5::Config, nat: Option<NatResolver>) -> Discovery {
        let secret_key = SecretKey::new(&mut rand::rng());
        Discovery::new(
            "127.0.0.1:30303".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            secret_key,
            None,
            Some(config),
            None,
            nat,
        )
        .await
        .expect("should start discv5")
    }

    #[reth_concurrency::test]
    async fn discv5_only_advertises_resolved_external_ip() {
        let socket = Arc::new(UdpSocket::bind("0.0.0.0:0").await.unwrap());
        let udp_port = socket.local_addr().unwrap().port();
        let external_ip = "203.0.113.7".parse().unwrap();
        // The advertised TCP port may differ from the listener port behind NAT.
        // Explicit NAT addresses still apply when peer-driven ENR updates are disabled.
        let mut config = reth_discv5::Config::builder("127.0.0.1:30309".parse().unwrap())
            .disable_enr_update()
            .build();
        // Install pre-bound sockets after the builder normalizes its listen addresses.
        *config.listen_config_mut() = ListenConfig::FromSockets { ipv4: Some(socket), ipv6: None };
        let mut discovery =
            start_discv5_only(config, Some(NatResolver::ExternalIp(external_ip))).await;
        let discv5 = discovery.discv5().unwrap();
        assert!(discv5.local_enr().ip4().is_none());

        reth_concurrency::_async::time::timeout(
            Duration::from_secs(5),
            futures::future::poll_fn(|cx| {
                let _ = discovery.poll(cx);
                if discv5.node_record().is_some_and(|record| record.address == external_ip) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .expect("external IP should be advertised");

        let record = discv5.node_record().unwrap();
        assert_eq!(record.address, external_ip);
        assert_eq!(record.udp_port, udp_port);
        assert_eq!(record.tcp_port, 30309);

        let seq = discv5.local_enr().seq();
        discovery.on_external_ip(external_ip);
        assert_eq!(discv5.local_enr().seq(), seq);
        discovery.on_external_ip("2001:db8::7".parse().unwrap());
        assert_eq!(discv5.local_enr().seq(), seq);

        // Peer votes can change the address and mapped UDP port between NAT resolutions.
        discv5.enr_insert("ip", &Ipv4Addr::LOCALHOST).unwrap();
        discv5.enr_insert("udp", &30310u16).unwrap();
        discovery.on_external_ip(external_ip);
        assert_eq!(discv5.node_record().unwrap(), NodeRecord { udp_port: 30310, ..record });
    }

    #[reth_concurrency::test]
    async fn discv5_only_respects_enr_update_policy() {
        for (enr_update, auto_nat_listen_duration) in
            [(false, None), (true, Some(Duration::from_secs(300)))]
        {
            let mut builder = reth_discv5::Config::builder((Ipv4Addr::LOCALHOST, 0).into())
                .listen_config(ListenConfig::Ipv4 { ip: Ipv4Addr::LOCALHOST, port: 0 })
                .auto_nat_listen_duration(auto_nat_listen_duration);
            if !enr_update {
                builder = builder.disable_enr_update();
            }
            let config = builder.build();
            let discovery = start_discv5_only(config, Some(NatResolver::Any)).await;

            // No automatic lookup may overwrite a pinned address or bypass reachability checks.
            assert!(discovery.nat_resolver.is_none());
        }
    }

    #[test]
    fn discv5_enr_advertises_bound_rlpx_port() {
        let secret_key = SecretKey::new(&mut rand::rng());

        let bound_rlpx_port = 30307;
        let discv5_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut discv5_config = reth_discv5::Config::builder((Ipv4Addr::LOCALHOST, 0).into())
            .listen_config(discv5_addr.into())
            .build();

        set_bound_rlpx_port_if_unset(&mut discv5_config, bound_rlpx_port);

        let enr = reth_discv5::build_local_enr(&secret_key, &discv5_config).unwrap();
        assert_eq!(enr.tcp4(), Some(bound_rlpx_port));
    }

    #[test]
    fn discv5_enr_preserves_configured_rlpx_port() {
        let secret_key = SecretKey::new(&mut rand::rng());

        let advertised_addr: SocketAddr = "127.0.0.1:30308".parse().unwrap();
        let discv5_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let mut discv5_config =
            reth_discv5::Config::builder(advertised_addr).listen_config(discv5_addr.into()).build();

        set_bound_rlpx_port_if_unset(&mut discv5_config, 30307);

        let enr = reth_discv5::build_local_enr(&secret_key, &discv5_config).unwrap();
        assert_eq!(enr.tcp4(), Some(advertised_addr.port()));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn discv5_and_discv4_same_pk() {
        reth_tracing::init_test_tracing();

        // set up test
        let mut node_1 = start_discovery_node(40014, 40015).await;
        let discv4_enr_1 = node_1.discv4.as_ref().unwrap().node_record();
        let discv5_enr_node_1 = node_1.discv5.as_ref().unwrap().local_enr();
        let discv4_id_1 = discv4_enr_1.id;
        let discv5_id_1 = discv5_enr_node_1.node_id();

        let mut node_2 = start_discovery_node(40024, 40025).await;
        let discv4_enr_2 = node_2.discv4.as_ref().unwrap().node_record();
        let discv5_enr_node_2 = node_2.discv5.as_ref().unwrap().local_enr();
        let discv4_id_2 = discv4_enr_2.id;
        let discv5_id_2 = discv5_enr_node_2.node_id();

        trace!(target: "net::discovery::tests",
            node_1_node_id=format!("{:#}", discv5_id_1),
            node_2_node_id=format!("{:#}", discv5_id_2),
            "started nodes"
        );

        // test

        // assert discovery version 4 and version 5 nodes have same id
        assert_eq!(discv4_id_1, pk2id(&discv5_enr_node_1.public_key()));
        assert_eq!(discv4_id_2, pk2id(&discv5_enr_node_2.public_key()));

        // add node_2:discv4 manually to node_1:discv4
        node_1.add_discv4_node(discv4_enr_2);

        // verify node_2:discv4 discovered node_1:discv4 and vv
        let event_node_1 = node_1.next().await.unwrap();
        let event_node_2 = node_2.next().await.unwrap();

        assert_eq!(
            DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued {
                peer_id: discv4_id_2,
                addr: PeerAddr::new(discv4_enr_2.tcp_addr(), Some(discv4_enr_2.udp_addr())),
                fork_id: None
            }),
            event_node_1
        );
        assert_eq!(
            DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued {
                peer_id: discv4_id_1,
                addr: PeerAddr::new(discv4_enr_1.tcp_addr(), Some(discv4_enr_1.udp_addr())),
                fork_id: None
            }),
            event_node_2
        );

        assert_eq!(1, node_1.discovered_nodes.len());
        assert_eq!(1, node_2.discovered_nodes.len());

        // add node_2:discv5 to node_1:discv5, manual insertion won't emit an event
        node_1.add_discv5_node(discv5_enr_node_2.clone()).unwrap();
        // verify node_2 is in KBuckets of node_1:discv5
        assert!(node_1.discv5.as_ref().unwrap().table_entries_id().contains(&discv5_id_2));

        // manually trigger connection from node_1:discv5 to node_2:discv5
        node_1.discv5.as_ref().unwrap().send_ping(discv5_enr_node_2.clone()).await.unwrap();

        // this won't emit an event, since the nodes already discovered each other on discv4, the
        // number of nodes stored for each node on this level remains 1.
        assert_eq!(1, node_1.discovered_nodes.len());
        assert_eq!(1, node_2.discovered_nodes.len());
    }

    /// Starts a discovery node with discv4 and discv5 sharing the same UDP port.
    async fn start_shared_port_node(port: u16) -> Discovery {
        let secret_key = SecretKey::new(&mut rand::rng());
        let disc_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        // Use a non-zero TCP port so the node record isn't filtered out by
        // `on_node_record_update` (which drops peers with tcp port == 0).
        let tcp_addr: SocketAddr = "127.0.0.1:30303".parse().unwrap();

        let discv4_config = Discv4ConfigBuilder::default().external_ip_resolver(None).build();

        let discv5_config = reth_discv5::Config::builder(tcp_addr)
            .listen_config(ListenConfig::from(disc_addr))
            .build();

        // Both protocols use the same address, triggering shared-port mode
        Discovery::new(
            tcp_addr,
            disc_addr,
            secret_key,
            Some(discv4_config),
            Some(discv5_config),
            None,
            None,
        )
        .await
        .expect("should start with shared port")
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_shared_port_setup() {
        reth_tracing::init_test_tracing();

        // Use port 0 so the OS picks a free port
        let node = start_shared_port_node(0).await;

        // Both protocols should be active
        assert!(node.discv4.is_some(), "discv4 should be running");
        assert!(node.discv5.is_some(), "discv5 should be running");
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_shared_port_discv5_discovery() {
        reth_tracing::init_test_tracing();

        let mut node_1 = start_shared_port_node(0).await;
        let mut node_2 = start_shared_port_node(0).await;

        let discv5_enr_1 = node_1.discv5.as_ref().unwrap().local_enr();
        let discv5_enr_2 = node_2.discv5.as_ref().unwrap().local_enr();

        let peer_id_1 = pk2id(&discv5_enr_1.public_key());
        let peer_id_2 = pk2id(&discv5_enr_2.public_key());

        // Add node_2's ENR to node_1's discv5 kbuckets and trigger a ping to establish a session.
        // send_ping awaits the PONG, so the handshake completes before we poll the Discovery
        // stream. The discv5 service runs its own background task.
        node_1.add_discv5_node(discv5_enr_2.clone()).unwrap();
        node_1.discv5.as_ref().unwrap().send_ping(discv5_enr_2).await.unwrap();

        // Both SessionEstablished events should now be buffered in the update channels.
        // Drive both nodes concurrently to collect them.
        let mut event_1 = None;
        let mut event_2 = None;
        let timeout = reth_concurrency::_async::time::sleep(std::time::Duration::from_secs(5));
        tokio::pin!(timeout);
        loop {
            reth_concurrency::_async::select! {
                ev = node_1.next(), if event_1.is_none() => {
                    event_1 = ev;
                }
                ev = node_2.next(), if event_2.is_none() => {
                    event_2 = ev;
                }
                _ = &mut timeout => {
                    panic!("timed out waiting for discv5 discovery events");
                }
            }
            if event_1.is_some() && event_2.is_some() {
                break;
            }
        }

        assert!(matches!(
            event_1.unwrap(),
            DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued { peer_id, .. })
                if peer_id == peer_id_2
        ));
        assert!(matches!(
            event_2.unwrap(),
            DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued { peer_id, .. })
                if peer_id == peer_id_1
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_shared_port_discv4_discovery() {
        reth_tracing::init_test_tracing();

        let mut node_1 = start_shared_port_node(0).await;
        let mut node_2 = start_shared_port_node(0).await;

        let enr_1 = node_1.discv4.as_ref().unwrap().node_record();
        let enr_2 = node_2.discv4.as_ref().unwrap().node_record();

        // Introduce node_2 to node_1 via discv4
        node_1.add_discv4_node(enr_2);

        // Both nodes should discover each other via discv4 ping/pong
        let event_1 = node_1.next().await.unwrap();
        let event_2 = node_2.next().await.unwrap();

        assert_eq!(
            DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued {
                peer_id: enr_2.id,
                addr: PeerAddr::new(enr_2.tcp_addr(), Some(enr_2.udp_addr())),
                fork_id: None
            }),
            event_1
        );
        assert_eq!(
            DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued {
                peer_id: enr_1.id,
                addr: PeerAddr::new(enr_1.tcp_addr(), Some(enr_1.udp_addr())),
                fork_id: None
            }),
            event_2
        );
    }

    /// Verifies that shared-port mode binds correctly when discv5 is configured for dual-stack.
    /// On Linux this exercises the IPv6 V6ONLY path: without it, the IPv4 sibling would clash
    /// with the IPv6 socket bound to the same port.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_shared_port_dual_stack() {
        reth_tracing::init_test_tracing();

        // Find a port that's free on the v4 wildcard so we can use it for both v4 and v6.
        let probe = UdpSocket::bind("0.0.0.0:0").await.expect("probe bind");
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let secret_key = SecretKey::new(&mut rand::rng());
        let v4_addr: SocketAddr = format!("0.0.0.0:{port}").parse().unwrap();
        let tcp_addr: SocketAddr = "0.0.0.0:30303".parse().unwrap();

        let discv4_config = Discv4ConfigBuilder::default().external_ip_resolver(None).build();

        let discv5_listen_config = ListenConfig::DualStack {
            ipv4: std::net::Ipv4Addr::UNSPECIFIED,
            ipv4_port: port,
            ipv6: std::net::Ipv6Addr::UNSPECIFIED,
            ipv6_port: port,
        };
        let discv5_config =
            reth_discv5::Config::builder(tcp_addr).listen_config(discv5_listen_config).build();

        Discovery::new(
            tcp_addr,
            v4_addr,
            secret_key,
            Some(discv4_config),
            Some(discv5_config),
            None,
            None,
        )
        .await
        .expect("discovery should start with shared port + dual-stack");
    }

    /// A discv4 ping over the opposite family must complete the endpoint proof: the sibling
    /// socket bound for discv5's dual-stack listen config is discv4's secondary-family egress.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_shared_port_dual_stack_answers_opposite_family_discv4() {
        reth_tracing::init_test_tracing();

        let Ok(probe6) = UdpSocket::bind("[::1]:0").await else {
            // No IPv6 loopback on this host.
            return;
        };
        drop(probe6);

        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST)];
        for primary_ip in ips {
            for tcp_ip in ips {
                assert_shared_port_dual_stack(primary_ip, tcp_ip).await;
            }
        }
    }

    async fn assert_shared_port_dual_stack(primary_ip: IpAddr, tcp_ip: IpAddr) {
        let secondary_ip = if primary_ip.is_ipv4() {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        let probe = UdpSocket::bind((primary_ip, 0)).await.expect("probe bind");
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let secret_key = SecretKey::new(&mut rand::rng());
        let node_id = reth_network_peers::pk2id(&secret_key.public_key());
        let discovery_addr = SocketAddr::new(primary_ip, port);
        let tcp_addr = SocketAddr::new(tcp_ip, 30303);

        let discv4_config = Discv4ConfigBuilder::default().external_ip_resolver(None).build();
        // The sibling must use discv4's shared port despite a different configured port.
        let other_port = if port == u16::MAX { port - 1 } else { port + 1 };
        let discv5_listen_config = ListenConfig::DualStack {
            ipv4: Ipv4Addr::LOCALHOST,
            ipv4_port: if primary_ip.is_ipv4() { port } else { other_port },
            ipv6: Ipv6Addr::LOCALHOST,
            ipv6_port: if primary_ip.is_ipv6() { port } else { other_port },
        };
        let discv5_config =
            reth_discv5::Config::builder(tcp_addr).listen_config(discv5_listen_config).build();

        let _node = Discovery::new(
            tcp_addr,
            discovery_addr,
            secret_key,
            Some(discv4_config),
            Some(discv5_config),
            None,
            None,
        )
        .await
        .expect("discovery should start with shared port + dual-stack");

        // Seed the discv4-only prober with the secondary endpoint.
        let probe_sk = SecretKey::new(&mut rand::rng());
        let secondary_node =
            NodeRecord { address: secondary_ip, udp_port: port, tcp_port: port, id: node_id };
        let probe_config = Discv4ConfigBuilder::default()
            .external_ip_resolver(None)
            .add_boot_node(secondary_node)
            .build();
        let probe_addr = SocketAddr::new(secondary_ip, 0);
        let probe_enr = NodeRecord::from_secret_key(probe_addr, &probe_sk);
        let (_probe, mut probe_service) =
            Discv4::bind(probe_addr, probe_enr, probe_sk, probe_config).await.unwrap();
        let mut updates = probe_service.update_stream();
        probe_service.spawn();

        // The bootnode only becomes `Added` once its pong arrives over the secondary socket.
        let added = reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
            while let Some(update) = updates.next().await {
                if let DiscoveryUpdate::Added(record) = update &&
                    record.id == node_id
                {
                    return true
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(added, "node should answer discv4 over its secondary family");

        for peer_ip in [primary_ip, secondary_ip] {
            let node = NodeRecord { address: peer_ip, ..secondary_node };
            let socket = UdpSocket::bind((peer_ip, 0)).await.unwrap();
            let secret_key = SecretKey::new(&mut rand::rng());
            let record = NodeRecord::from_secret_key(socket.local_addr().unwrap(), &secret_key);
            let ping = reth_discv4::proto::Message::Ping(reth_discv4::proto::Ping {
                from: record.into(),
                to: node.into(),
                expire: u32::MAX.into(),
                enr_sq: None,
            });
            let (packet, _) = ping.encode(&secret_key);
            socket.send_to(&packet, node.udp_addr()).await.unwrap();
            let ping = reth_concurrency::_async::time::timeout(Duration::from_secs(5), async {
                let mut buf = [0u8; 1280];
                loop {
                    let (len, _) = socket.recv_from(&mut buf).await.unwrap();
                    if let reth_discv4::proto::Message::Ping(ping) =
                        reth_discv4::proto::Message::decode(&buf[..len]).unwrap().msg
                    {
                        break ping
                    }
                }
            })
            .await
            .expect("node should ping the peer");
            assert_eq!(
                ping.from.tcp_port,
                if peer_ip == tcp_ip { tcp_addr.port() } else { 0 },
                "primary discovery IP: {primary_ip}, TCP IP: {tcp_ip}, peer IP: {peer_ip}"
            );
        }
    }

    #[test]
    fn discv4_referral_keeps_known_tcp_endpoint() {
        let mut discovery = Discovery::noop();
        discovery.discovered_nodes = LruMap::new(1);
        let known = NodeRecord {
            address: Ipv4Addr::LOCALHOST.into(),
            udp_port: 30303,
            tcp_port: 30303,
            id: PeerId::random(),
        };
        discovery.on_discv4_update(DiscoveryUpdate::Added(known));
        discovery.queued_events.clear();

        // A full bucket announces a referred record at once if the node is already bonded.
        let forged = NodeRecord { tcp_port: 9, ..known };
        discovery.on_discv4_update(DiscoveryUpdate::DiscoveredAtCapacity(forged));
        discovery.on_discv4_update(DiscoveryUpdate::Added(forged));
        assert!(discovery.queued_events.is_empty());
        assert_eq!(
            discovery.discovered_nodes.get(&known.id).map(|(addr, _)| addr.tcp().port()),
            Some(30303)
        );
    }

    #[test]
    fn discv4_update_forwards_changed_tcp_endpoint() {
        let mut discovery = Discovery::noop();
        discovery.discovered_nodes = LruMap::new(1);
        let referred = NodeRecord {
            address: Ipv4Addr::LOCALHOST.into(),
            udp_port: 30303,
            tcp_port: 9,
            id: PeerId::random(),
        };
        let added = |record: NodeRecord, trust| QueuedDiscoveryEvent {
            event: DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued {
                peer_id: record.id,
                addr: PeerAddr::new(record.tcp_addr(), Some(record.udp_addr())),
                fork_id: None,
            }),
            trust,
        };

        discovery.on_discv4_update(DiscoveryUpdate::Added(referred));
        assert_eq!(discovery.queued_events.pop_front(), Some(added(referred, AddrTrust::Referred)));

        // The same endpoint is forwarded once more each time it is trusted more.
        for trust in [AddrTrust::Port, AddrTrust::Endpoint] {
            discovery.on_node_record_update(referred, None, trust);
            assert_eq!(discovery.queued_events.pop_front(), Some(added(referred, trust)));
            discovery.on_node_record_update(referred, None, trust);
            assert!(discovery.queued_events.is_empty());
        }

        let corrected = NodeRecord { tcp_port: 30303, ..referred };
        discovery.on_discv4_update(DiscoveryUpdate::Updated(corrected));
        assert_eq!(discovery.queued_events.pop_front(), Some(added(corrected, AddrTrust::Port)));

        // A repeat of the same proven endpoint is not forwarded again, so it can't re-add a peer
        // that the peers manager removed.
        discovery.on_discv4_update(DiscoveryUpdate::Updated(corrected));
        assert!(discovery.queued_events.is_empty());
    }

    #[test]
    fn retry_discovered_offers_only_another_address() {
        let old = NodeRecord {
            address: Ipv4Addr::new(10, 0, 0, 1).into(),
            udp_port: 30303,
            tcp_port: 30303,
            id: PeerId::random(),
        };
        let new = NodeRecord { address: Ipv4Addr::new(10, 0, 0, 2).into(), ..old };
        let fork_id = ForkId { hash: ForkHash([0xaa, 0xbb, 0xcc, 0xdd]), next: 0 };
        let mut discovery = Discovery::noop_with_node(new, AddrTrust::Port);

        discovery.retry_discovered(old.id, old.tcp_addr(), Some(fork_id));
        assert_eq!(
            discovery.queued_events.pop_front(),
            Some(QueuedDiscoveryEvent {
                event: DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued {
                    peer_id: new.id,
                    addr: PeerAddr::new(new.tcp_addr(), Some(new.udp_addr())),
                    fork_id: Some(fork_id),
                }),
                trust: AddrTrust::Port,
            })
        );

        // The last known address already failed, or the peer was never discovered.
        discovery.retry_discovered(new.id, "[::ffff:10.0.0.2]:30303".parse().unwrap(), None);
        discovery.retry_discovered(PeerId::random(), old.tcp_addr(), None);
        assert!(discovery.queued_events.is_empty());
    }
}
