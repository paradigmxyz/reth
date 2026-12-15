//! Configuration of the discv5 node: listen sockets, local node record and lookup schedule.

use std::{
    collections::HashSet,
    fmt::Debug,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::Duration,
};

use alloy_primitives::Bytes;
use derive_more::Display;
use enr::Enr;
use reth_ethereum_forks::{EnrForkIdEntry, ForkId};
use reth_network_peers::{id2pk, NodeRecord};
use secp256k1::SecretKey;
use tokio::net::UdpSocket;
use tracing::debug;

use crate::{filter::MustNotIncludeKeys, NetworkStackId};

/// The default address for discv5 via UDP is IPv4.
///
/// Default is 0.0.0.0, all interfaces.
pub const DEFAULT_DISCOVERY_V5_ADDR: Ipv4Addr = Ipv4Addr::UNSPECIFIED;

/// The default IPv6 address for discv5 via UDP.
///
/// Default is ::, all interfaces.
pub const DEFAULT_DISCOVERY_V5_ADDR_IPV6: Ipv6Addr = Ipv6Addr::UNSPECIFIED;

/// The default port for discv5 via UDP.
///
/// Default is port 9200.
pub const DEFAULT_DISCOVERY_V5_PORT: u16 = 9200;

/// The default [`ListenConfig`].
pub const DEFAULT_DISCOVERY_V5_LISTEN_CONFIG: ListenConfig =
    ListenConfig::Ipv4 { ip: DEFAULT_DISCOVERY_V5_ADDR, port: DEFAULT_DISCOVERY_V5_PORT };

/// Default interval in seconds at which to run a lookup up query.
///
/// Default is 20 seconds.
pub const DEFAULT_SECONDS_LOOKUP_INTERVAL: u64 = 20;

/// Default number of times to do pulse lookup queries, at bootstrap (pulse intervals, defaulting
/// to 5 seconds).
///
/// Default is 200 counts.
pub const DEFAULT_COUNT_BOOTSTRAP_LOOKUPS: u64 = 200;

/// Default duration of the pulse lookup interval at bootstrap.
///
/// Default is 5 seconds.
pub const DEFAULT_SECONDS_BOOTSTRAP_LOOKUP_INTERVAL: u64 = 5;

/// Default time to wait for incoming sessions after peer votes changed the advertised UDP socket,
/// see [`ConfigBuilder::auto_nat_listen_duration`].
pub const DEFAULT_AUTO_NAT_LISTEN_DURATION: Duration = Duration::from_secs(300);

/// Builds a [`Config`].
#[derive(Debug)]
pub struct ConfigBuilder {
    /// Sockets to listen on.
    listen_config: Option<ListenConfig>,
    /// Whether peer votes on the external address may update the local ENR.
    enr_update: bool,
    /// Time to wait for incoming sessions after a vote-driven ENR update.
    auto_nat_listen_duration: Option<Duration>,
    /// Nodes to boot from.
    bootstrap_nodes: HashSet<BootNode>,
    /// Fork kv-pair to set in local node record. Identifies which network/chain/fork the node
    /// belongs, e.g. `(b"opstack", ChainId)` or `(b"eth", ForkId)`.
    ///
    /// Defaults to L1 mainnet if not set.
    fork: Option<(&'static [u8], ForkId)>,
    /// `RLPx` TCP socket to advertise.
    ///
    /// NOTE: IP address of `RLPx` socket overwrites IP address of same IP version in
    /// [`ListenConfig`].
    tcp_socket: SocketAddr,
    /// IPv4 address to advertise in the local ENR instead of the listen socket address.
    ///
    /// This is separate from [`ListenConfig`] because the listen address describes where
    /// discv5 binds its UDP socket. Nodes commonly bind to an unspecified address like `0.0.0.0`
    /// while advertising an externally reachable address from NAT configuration.
    advertised_ipv4: Option<Ipv4Addr>,
    /// IPv6 address to advertise in the local ENR instead of the listen socket address. See
    /// [`Self::advertised_ipv4`].
    advertised_ipv6: Option<Ipv6Addr>,
    /// List of `(key, rlp-encoded-value)` tuples that should be advertised in local node record
    /// (in addition to tcp port, udp port and fork).
    other_enr_kv_pairs: Vec<(&'static [u8], Bytes)>,
    /// Interval in seconds at which to run a lookup up query to populate kbuckets.
    lookup_interval: Option<u64>,
    /// Interval in seconds at which to run pulse lookup queries at bootstrap to boost kbucket
    /// population.
    bootstrap_lookup_interval: Option<u64>,
    /// Number of times to run boost lookup queries at start up.
    bootstrap_lookup_countdown: Option<u64>,
    /// Custom filter rules to apply to a discovered peer in order to determine if it should be
    /// passed up to rlpx or dropped.
    discovered_peer_filter: Option<MustNotIncludeKeys>,
}

impl ConfigBuilder {
    /// Returns a new builder, with all fields set like given instance.
    pub fn new_from(config: Config) -> Self {
        let Config {
            listen_config,
            enr_update,
            auto_nat_listen_duration,
            bootstrap_nodes,
            fork,
            tcp_socket,
            advertised_ipv4,
            advertised_ipv6,
            other_enr_kv_pairs,
            lookup_interval,
            bootstrap_lookup_interval,
            bootstrap_lookup_countdown,
            discovered_peer_filter,
        } = config;

        Self {
            listen_config: Some(listen_config),
            enr_update,
            auto_nat_listen_duration,
            bootstrap_nodes,
            fork: fork.map(|(key, fork_id)| (key, fork_id.fork_id)),
            tcp_socket,
            advertised_ipv4,
            advertised_ipv6,
            other_enr_kv_pairs,
            lookup_interval: Some(lookup_interval),
            bootstrap_lookup_interval: Some(bootstrap_lookup_interval),
            bootstrap_lookup_countdown: Some(bootstrap_lookup_countdown),
            discovered_peer_filter: Some(discovered_peer_filter),
        }
    }

    /// Sets the sockets to listen on. Defaults to [`DEFAULT_DISCOVERY_V5_LISTEN_CONFIG`].
    pub fn listen_config(mut self, listen_config: ListenConfig) -> Self {
        self.listen_config = Some(listen_config);
        self
    }

    /// Stops peer votes on the external address from updating the local ENR.
    ///
    /// Enabled by default. [`Self::build`] disables it when an advertised IP is configured.
    pub const fn disable_enr_update(mut self) -> Self {
        self.enr_update = false;
        self
    }

    /// Sets how long to wait for incoming sessions after peer votes changed the advertised UDP
    /// socket of an address family. If fewer than two arrive in that time, the socket is removed
    /// from the local ENR again and votes for that family are ignored for six hours. `None`
    /// disables the check.
    ///
    /// Defaults to [`DEFAULT_AUTO_NAT_LISTEN_DURATION`].
    pub const fn auto_nat_listen_duration(mut self, duration: Option<Duration>) -> Self {
        self.auto_nat_listen_duration = duration;
        self
    }

    /// Adds multiple boot nodes from a list of [`Enr`]s.
    pub fn add_signed_boot_nodes(
        mut self,
        nodes: impl IntoIterator<Item = Enr<SecretKey>>,
    ) -> Self {
        self.bootstrap_nodes.extend(nodes.into_iter().map(BootNode::Enr));
        self
    }

    /// Parses a comma-separated list of serialized [`Enr`]s, signed node records, and adds any
    /// successfully deserialized records to boot nodes. Note: this type is serialized in CL
    /// format, base64 with an `enr:` prefix.
    pub fn add_cl_serialized_signed_boot_nodes(mut self, enrs: &str) -> Self {
        let bootstrap_nodes = &mut self.bootstrap_nodes;
        for node in enrs.split(&[',']).flat_map(|record| record.trim().parse::<Enr<SecretKey>>()) {
            bootstrap_nodes.insert(BootNode::Enr(node));
        }
        self
    }

    /// Adds boot nodes in the form a list of [`NodeRecord`]s, parsed enodes.
    pub fn add_unsigned_boot_nodes(mut self, enodes: impl IntoIterator<Item = NodeRecord>) -> Self {
        for node in enodes {
            if let Ok(node) = BootNode::from_unsigned(node) {
                self.bootstrap_nodes.insert(node);
            }
        }

        self
    }

    /// Adds a comma-separated list of enodes, serialized unsigned node records, to boot nodes.
    pub fn add_serialized_unsigned_boot_nodes(mut self, enodes: &[&str]) -> Self {
        for node in enodes {
            if let Ok(node) = node.parse() &&
                let Ok(node) = BootNode::from_unsigned(node)
            {
                self.bootstrap_nodes.insert(node);
            }
        }

        self
    }

    /// Set fork ID kv-pair to set in local [`Enr`]. This lets peers on discovery network know
    /// which chain this node belongs to.
    pub const fn fork(mut self, fork_key: &'static [u8], fork_id: ForkId) -> Self {
        self.fork = Some((fork_key, fork_id));
        self
    }

    /// Sets the fork ID kv-pair if none has already been configured.
    pub const fn fork_if_unset(mut self, fork_key: &'static [u8], fork_id: ForkId) -> Self {
        if self.fork.is_none() {
            self.fork = Some((fork_key, fork_id));
        }
        self
    }

    /// Sets the tcp socket to advertise in the local [`Enr`]. The IP address of this socket will
    /// overwrite the discovery address of the same IP version, if one is configured.
    pub const fn tcp_socket(mut self, socket: SocketAddr) -> Self {
        self.tcp_socket = socket;
        self
    }

    /// Sets the IP address to advertise in the local [`Enr`], without changing the discv5 listen
    /// socket.
    ///
    /// Routed to the matching address family, so calling this once per family yields a dual-stack
    /// advertisement.
    pub const fn advertised_ip(mut self, ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(ip) => self.advertised_ipv4 = Some(ip),
            IpAddr::V6(ip) => self.advertised_ipv6 = Some(ip),
        }
        self
    }

    /// Adds an additional kv-pair to include in the local [`Enr`]. Takes the key to use for the
    /// kv-pair and the rlp encoded value.
    pub fn add_enr_kv_pair(mut self, key: &'static [u8], value: Bytes) -> Self {
        self.other_enr_kv_pairs.push((key, value));
        self
    }

    /// Sets the interval at which to run lookup queries, in order to fill kbuckets. Lookup queries
    /// are done periodically at the given interval for the whole run of the program.
    pub const fn lookup_interval(mut self, seconds: u64) -> Self {
        self.lookup_interval = Some(seconds);
        self
    }

    /// Sets the interval at which to run boost lookup queries at start up. Queries will be started
    /// at this interval for the configured number of times after start up.
    pub const fn bootstrap_lookup_interval(mut self, seconds: u64) -> Self {
        self.bootstrap_lookup_interval = Some(seconds);
        self
    }

    /// Sets the number of times at which to run boost lookup queries to bootstrap the node.
    pub const fn bootstrap_lookup_countdown(mut self, counts: u64) -> Self {
        self.bootstrap_lookup_countdown = Some(counts);
        self
    }

    /// Adds keys to disallow when filtering a discovered peer, to determine whether or not it
    /// should be passed to rlpx. The discovered node record is scanned for any kv-pairs where the
    /// key matches the disallowed keys. If not explicitly set, b"eth2" key will be disallowed.
    pub fn must_not_include_keys(mut self, not_keys: &[&'static [u8]]) -> Self {
        let mut filter = self.discovered_peer_filter.unwrap_or_default();
        filter.add_disallowed_keys(not_keys);
        self.discovered_peer_filter = Some(filter);
        self
    }

    /// Returns a new [`Config`].
    pub fn build(self) -> Config {
        let Self {
            listen_config,
            mut enr_update,
            auto_nat_listen_duration,
            bootstrap_nodes,
            fork,
            tcp_socket,
            advertised_ipv4,
            advertised_ipv6,
            other_enr_kv_pairs,
            lookup_interval,
            bootstrap_lookup_interval,
            bootstrap_lookup_countdown,
            discovered_peer_filter,
        } = self;

        let listen_config = amend_listen_config_wrt_rlpx(
            &listen_config.unwrap_or(DEFAULT_DISCOVERY_V5_LISTEN_CONFIG),
            tcp_socket.ip(),
        );
        if advertised_ipv4.is_some() || advertised_ipv6.is_some() {
            // Peer votes can update the local ENR IP fields from observed socket addresses. When
            // the operator configured a NAT address, that address is intentional advertisement
            // state and must not be replaced by peer observations.
            enr_update = false;
        }

        let fork = fork.map(|(key, fork_id)| (key, fork_id.into()));

        let lookup_interval = lookup_interval.unwrap_or(DEFAULT_SECONDS_LOOKUP_INTERVAL);
        let bootstrap_lookup_interval =
            bootstrap_lookup_interval.unwrap_or(DEFAULT_SECONDS_BOOTSTRAP_LOOKUP_INTERVAL);
        let bootstrap_lookup_countdown =
            bootstrap_lookup_countdown.unwrap_or(DEFAULT_COUNT_BOOTSTRAP_LOOKUPS);

        let discovered_peer_filter = discovered_peer_filter
            .unwrap_or_else(|| MustNotIncludeKeys::new(&[NetworkStackId::ETH2]));

        Config {
            listen_config,
            enr_update,
            auto_nat_listen_duration,
            bootstrap_nodes,
            fork,
            tcp_socket,
            advertised_ipv4,
            advertised_ipv6,
            other_enr_kv_pairs,
            lookup_interval,
            bootstrap_lookup_interval,
            bootstrap_lookup_countdown,
            discovered_peer_filter,
        }
    }
}

/// Config used to start [`Discv5`](crate::Discv5).
#[derive(Clone, Debug)]
pub struct Config {
    /// Sockets to listen on.
    pub(super) listen_config: ListenConfig,
    /// Whether peer votes on the external address may update the local ENR.
    pub(super) enr_update: bool,
    /// Time to wait for incoming sessions after a vote-driven ENR update, `None` disables the
    /// check.
    pub(super) auto_nat_listen_duration: Option<Duration>,
    /// Nodes to boot from.
    pub(super) bootstrap_nodes: HashSet<BootNode>,
    /// Fork kv-pair to set in local node record. Identifies which network/chain/fork the node
    /// belongs, e.g. `(b"opstack", ChainId)` or `(b"eth", [ForkId])`.
    pub(super) fork: Option<(&'static [u8], EnrForkIdEntry)>,
    /// `RLPx` TCP socket to advertise.
    ///
    /// NOTE: IP address of `RLPx` socket overwrites IP address of same IP version in
    /// [`ListenConfig`].
    pub(super) tcp_socket: SocketAddr,
    /// IPv4 address to advertise in the local ENR instead of the listen socket address.
    pub(super) advertised_ipv4: Option<Ipv4Addr>,
    /// IPv6 address to advertise in the local ENR instead of the listen socket address.
    pub(super) advertised_ipv6: Option<Ipv6Addr>,
    /// Additional kv-pairs (besides tcp port, udp port and fork) that should be advertised to
    /// peers by including in local node record.
    pub(super) other_enr_kv_pairs: Vec<(&'static [u8], Bytes)>,
    /// Interval in seconds at which to run a lookup up query with to populate kbuckets.
    pub(super) lookup_interval: u64,
    /// Interval in seconds at which to run pulse lookup queries at bootstrap to boost kbucket
    /// population.
    pub(super) bootstrap_lookup_interval: u64,
    /// Number of times to run boost lookup queries at start up.
    pub(super) bootstrap_lookup_countdown: u64,
    /// Custom filter rules to apply to a discovered peer in order to determine if it should be
    /// passed up to rlpx or dropped.
    pub(super) discovered_peer_filter: MustNotIncludeKeys,
}

impl Config {
    /// Returns a new [`ConfigBuilder`], with the `RLPx` TCP port and IP version configured w.r.t.
    /// the given socket.
    pub fn builder(rlpx_tcp_socket: SocketAddr) -> ConfigBuilder {
        ConfigBuilder {
            listen_config: None,
            enr_update: true,
            auto_nat_listen_duration: Some(DEFAULT_AUTO_NAT_LISTEN_DURATION),
            bootstrap_nodes: HashSet::default(),
            fork: None,
            tcp_socket: rlpx_tcp_socket,
            advertised_ipv4: None,
            advertised_ipv6: None,
            other_enr_kv_pairs: Vec::new(),
            lookup_interval: None,
            bootstrap_lookup_interval: None,
            bootstrap_lookup_countdown: None,
            discovered_peer_filter: None,
        }
    }

    /// Returns the sockets to listen on.
    pub const fn listen_config(&self) -> &ListenConfig {
        &self.listen_config
    }

    /// Returns a mutable reference to the sockets to listen on. This allows handing over already
    /// bound sockets after the config has been built.
    pub const fn listen_config_mut(&mut self) -> &mut ListenConfig {
        &mut self.listen_config
    }

    /// Returns whether peer votes on the external address may update the local ENR.
    pub const fn enr_update(&self) -> bool {
        self.enr_update
    }

    /// Returns how long to wait for incoming sessions after a vote-driven ENR update, `None` if
    /// the check is disabled.
    pub const fn auto_nat_listen_duration(&self) -> Option<Duration> {
        self.auto_nat_listen_duration
    }

    /// Returns `true` if any socket in the discv5 listen config matches the given address.
    pub fn has_matching_socket(&self, addr: SocketAddr) -> bool {
        ipv4(&self.listen_config).is_some_and(|v4| SocketAddr::V4(v4) == addr) ||
            ipv6(&self.listen_config).is_some_and(|v6| SocketAddr::V6(v6) == addr)
    }

    /// Inserts a new boot node to the list of boot nodes.
    pub fn insert_boot_node(&mut self, boot_node: BootNode) {
        self.bootstrap_nodes.insert(boot_node);
    }

    /// Inserts a new unsigned enode boot node to the list of boot nodes if its node id is a valid
    /// public key, see also [`BootNode::from_unsigned`].
    pub fn insert_unsigned_boot_node(&mut self, node_record: NodeRecord) {
        if let Ok(node) = BootNode::from_unsigned(node_record) {
            self.insert_boot_node(node);
        }
    }

    /// Extends the list of boot nodes with a list of enode boot nodes if they can be parsed.
    pub fn extend_unsigned_boot_nodes(
        &mut self,
        node_records: impl IntoIterator<Item = NodeRecord>,
    ) {
        for node_record in node_records {
            self.insert_unsigned_boot_node(node_record);
        }
    }

    /// Returns the discovery (UDP) socket of the [`ListenConfig`]. Returns the IPv6 socket, if both
    /// IPv4 and v6 are configured. This socket will be advertised to peers in the local [`Enr`].
    pub fn discovery_socket(&self) -> SocketAddr {
        // Prefer v6 when both are configured.
        ipv6(&self.listen_config)
            .map(SocketAddr::V6)
            .or_else(|| ipv4(&self.listen_config).map(SocketAddr::V4))
            .unwrap_or_else(|| SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
    }

    /// Returns the `RLPx` (TCP) socket. This socket will be advertised to peers in the local
    /// [`Enr`].
    pub const fn rlpx_socket(&self) -> &SocketAddr {
        &self.tcp_socket
    }

    /// Sets the port of the `RLPx` TCP socket to advertise. This allows advertising the actually
    /// bound listener port when the configured port was 0 (OS-assigned).
    pub const fn set_rlpx_port(&mut self, port: u16) {
        self.tcp_socket.set_port(port);
    }
}

/// The UDP sockets discv5 listens on.
#[derive(Clone, Debug)]
pub enum ListenConfig {
    /// Listen on one IPv4 socket.
    Ipv4 {
        /// IP address to bind.
        ip: Ipv4Addr,
        /// Port to bind, 0 lets the OS pick one.
        port: u16,
    },
    /// Listen on one IPv6 socket, bound IPv6-only.
    Ipv6 {
        /// IP address to bind.
        ip: Ipv6Addr,
        /// Port to bind, 0 lets the OS pick one.
        port: u16,
    },
    /// Listen on one IPv4 and one IPv6-only socket.
    DualStack {
        /// IPv4 address to bind.
        ipv4: Ipv4Addr,
        /// IPv4 port to bind, 0 lets the OS pick one.
        ipv4_port: u16,
        /// IPv6 address to bind.
        ipv6: Ipv6Addr,
        /// IPv6 port to bind, 0 lets the OS pick one.
        ipv6_port: u16,
    },
    /// Use already bound sockets, e.g. a socket shared with discv4. Datagrams that are not
    /// discv5 packets are surfaced as [`Event::UnrecognizedFrame`](crate::Event).
    FromSockets {
        /// The IPv4 socket.
        ipv4: Option<Arc<UdpSocket>>,
        /// The IPv6 socket.
        ipv6: Option<Arc<UdpSocket>>,
    },
}

impl ListenConfig {
    /// Listens on one socket of the address family of `ip`.
    pub const fn from_ip(ip: IpAddr, port: u16) -> Self {
        match ip {
            IpAddr::V4(ip) => Self::Ipv4 { ip, port },
            IpAddr::V6(ip) => Self::Ipv6 { ip, port },
        }
    }

    /// Listens on the given sockets, dual-stack if both are given.
    ///
    /// Falls back to [`DEFAULT_DISCOVERY_V5_LISTEN_CONFIG`] if neither is given.
    pub const fn from_two_sockets(ipv4: Option<SocketAddrV4>, ipv6: Option<SocketAddrV6>) -> Self {
        match (ipv4, ipv6) {
            (Some(v4), Some(v6)) => Self::DualStack {
                ipv4: *v4.ip(),
                ipv4_port: v4.port(),
                ipv6: *v6.ip(),
                ipv6_port: v6.port(),
            },
            (Some(v4), None) => Self::Ipv4 { ip: *v4.ip(), port: v4.port() },
            (None, Some(v6)) => Self::Ipv6 { ip: *v6.ip(), port: v6.port() },
            (None, None) => DEFAULT_DISCOVERY_V5_LISTEN_CONFIG,
        }
    }
}

impl From<SocketAddr> for ListenConfig {
    fn from(socket: SocketAddr) -> Self {
        Self::from_ip(socket.ip(), socket.port())
    }
}

/// The address families discv5 can reach peers on, derived from the [`ListenConfig`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IpMode {
    /// IPv4 only.
    #[default]
    Ip4,
    /// IPv6 only.
    Ip6,
    /// IPv4 and IPv6. IPv6 is preferred when a node advertises both.
    DualStack,
}

impl IpMode {
    /// Returns the address families of the sockets in `listen_config`.
    pub fn new_from_listen_config(listen_config: &ListenConfig) -> Self {
        match (ipv4(listen_config), ipv6(listen_config)) {
            (Some(_), Some(_)) => Self::DualStack,
            (None, Some(_)) => Self::Ip6,
            _ => Self::Ip4,
        }
    }

    /// Returns `true` for [`IpMode::Ip4`].
    pub const fn is_ipv4(&self) -> bool {
        matches!(self, Self::Ip4)
    }

    /// Returns the UDP socket of `enr` that this mode can send to.
    ///
    /// Returns `None` if the record has no UDP socket of a supported family, or if that socket
    /// has port 0, an unspecified IP or, for IPv6, an IPv4-mapped IP.
    pub fn get_contactable_addr(&self, enr: &Enr<SecretKey>) -> Option<SocketAddr> {
        // Filtered per family, so that dual stack falls back to an IPv4 socket.
        let usable = |socket: &SocketAddr| socket.port() != 0 && !socket.ip().is_unspecified();
        let v4 = || enr.udp4_socket().map(SocketAddr::V4).filter(usable);
        let v6 = || {
            enr.udp6_socket()
                .filter(|socket| socket.ip().to_ipv4_mapped().is_none())
                .map(SocketAddr::V6)
                .filter(usable)
        };
        match self {
            Self::Ip4 => v4(),
            Self::Ip6 => v6(),
            Self::DualStack => v6().or_else(v4),
        }
    }

    /// Returns whether `enr` advertises `socket` as a UDP socket this mode can send to.
    ///
    /// In dual-stack mode this holds for both sockets of a record with two, while requests only
    /// go to the one [`Self::get_contactable_addr`] returns.
    pub(crate) fn advertises(&self, enr: &Enr<SecretKey>, socket: SocketAddr) -> bool {
        let family = match socket {
            SocketAddr::V4(_) => Self::Ip4,
            SocketAddr::V6(_) => Self::Ip6,
        };
        (*self == Self::DualStack || *self == family) &&
            family.get_contactable_addr(enr) == Some(socket)
    }
}

/// Returns the IPv4 discovery socket if one is configured.
pub fn ipv4(listen_config: &ListenConfig) -> Option<SocketAddrV4> {
    match listen_config {
        ListenConfig::Ipv4 { ip, port } |
        ListenConfig::DualStack { ipv4: ip, ipv4_port: port, .. } => {
            Some(SocketAddrV4::new(*ip, *port))
        }
        ListenConfig::FromSockets { ipv4: Some(s), .. } => match s.local_addr().ok()? {
            SocketAddr::V4(addr) => Some(addr),
            SocketAddr::V6(_) => None,
        },
        _ => None,
    }
}

/// Returns the IPv6 discovery socket if one is configured.
pub fn ipv6(listen_config: &ListenConfig) -> Option<SocketAddrV6> {
    match listen_config {
        ListenConfig::Ipv6 { ip, port } |
        ListenConfig::DualStack { ipv6: ip, ipv6_port: port, .. } => {
            Some(SocketAddrV6::new(*ip, *port, 0, 0))
        }
        ListenConfig::FromSockets { ipv6: Some(s), .. } => match s.local_addr().ok()? {
            SocketAddr::V6(addr) => Some(addr),
            SocketAddr::V4(_) => None,
        },
        _ => None,
    }
}

/// Returns the address for the opposite-family sibling socket in shared-port mode: that
/// family's configured listen address, rebound to the shared port that discv4 advertises
/// for both families.
pub fn sibling_addr(
    listen_config: &ListenConfig,
    primary: SocketAddr,
    shared_port: u16,
) -> Option<SocketAddr> {
    let mut addr = if primary.is_ipv4() {
        SocketAddr::V6(ipv6(listen_config)?)
    } else {
        SocketAddr::V4(ipv4(listen_config)?)
    };
    addr.set_port(shared_port);
    Some(addr)
}

/// Returns the amended [`ListenConfig`] based on the `RLPx` IP address. The ENR is limited to one
/// IP address per IP version (atm, may become spec'd how to advertise different addresses). The
/// `RLPx` address overwrites the discv5 address w.r.t. IP version.
pub fn amend_listen_config_wrt_rlpx(
    listen_config: &ListenConfig,
    rlpx_addr: IpAddr,
) -> ListenConfig {
    let discv5_socket_ipv4 = ipv4(listen_config);
    let discv5_socket_ipv6 = ipv6(listen_config);

    let discv5_port_ipv4 =
        discv5_socket_ipv4.map(|socket| socket.port()).unwrap_or(DEFAULT_DISCOVERY_V5_PORT);
    let discv5_addr_ipv4 = discv5_socket_ipv4.map(|socket| *socket.ip());
    let discv5_port_ipv6 =
        discv5_socket_ipv6.map(|socket| socket.port()).unwrap_or(DEFAULT_DISCOVERY_V5_PORT);
    let discv5_addr_ipv6 = discv5_socket_ipv6.map(|socket| *socket.ip());

    let (discv5_socket_ipv4, discv5_socket_ipv6) = discv5_sockets_wrt_rlpx_addr(
        rlpx_addr,
        discv5_addr_ipv4,
        discv5_port_ipv4,
        discv5_addr_ipv6,
        discv5_port_ipv6,
    );

    ListenConfig::from_two_sockets(discv5_socket_ipv4, discv5_socket_ipv6)
}

/// Returns the sockets that can be used for discv5 with respect to the `RLPx` address. ENR specs
/// only acknowledge one address per IP version.
pub fn discv5_sockets_wrt_rlpx_addr(
    rlpx_addr: IpAddr,
    discv5_addr_ipv4: Option<Ipv4Addr>,
    discv5_port_ipv4: u16,
    discv5_addr_ipv6: Option<Ipv6Addr>,
    discv5_port_ipv6: u16,
) -> (Option<SocketAddrV4>, Option<SocketAddrV6>) {
    match rlpx_addr {
        IpAddr::V4(rlpx_addr) => {
            let discv5_socket_ipv6 =
                discv5_addr_ipv6.map(|ip| SocketAddrV6::new(ip, discv5_port_ipv6, 0, 0));

            if let Some(discv5_addr) = discv5_addr_ipv4 &&
                discv5_addr != rlpx_addr
            {
                debug!(target: "net::discv5",
                    %discv5_addr,
                    %rlpx_addr,
                    "Overwriting discv5 IPv4 address with RLPx IPv4 address, limited to one advertised IP address per IP version"
                );
            }

            // overwrite discv5 ipv4 addr with RLPx address. this is since there is no
            // spec'd way to advertise a different address for rlpx and discovery in the
            // ENR.
            (Some(SocketAddrV4::new(rlpx_addr, discv5_port_ipv4)), discv5_socket_ipv6)
        }
        IpAddr::V6(rlpx_addr) => {
            let discv5_socket_ipv4 =
                discv5_addr_ipv4.map(|ip| SocketAddrV4::new(ip, discv5_port_ipv4));

            if let Some(discv5_addr) = discv5_addr_ipv6 &&
                discv5_addr != rlpx_addr
            {
                debug!(target: "net::discv5",
                    %discv5_addr,
                    %rlpx_addr,
                    "Overwriting discv5 IPv6 address with RLPx IPv6 address, limited to one advertised IP address per IP version"
                );
            }

            // overwrite discv5 ipv6 addr with RLPx address. this is since there is no
            // spec'd way to advertise a different address for rlpx and discovery in the
            // ENR.
            (discv5_socket_ipv4, Some(SocketAddrV6::new(rlpx_addr, discv5_port_ipv6, 0, 0)))
        }
    }
}

/// A boot node, given either as an unsigned enode or as a signed [`Enr`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Display)]
pub enum BootNode {
    /// An unsigned node record. Its ENR is requested from the node at startup.
    #[display("{_0}")]
    Enode(NodeRecord),
    /// A signed node record.
    #[display("{_0:?}")]
    Enr(Enr<SecretKey>),
}

impl BootNode {
    /// Returns a boot node for an enode, checking that its node id is a valid public key.
    pub fn from_unsigned(node_record: NodeRecord) -> Result<Self, secp256k1::Error> {
        id2pk(node_record.id)?;
        Ok(Self::Enode(node_record))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use alloy_primitives::hex;
    use std::net::SocketAddrV4;

    const BOOT_NODES_OP_MAINNET_AND_BASE_MAINNET: &[&str] = &[
        "enode://ca2774c3c401325850b2477fd7d0f27911efbf79b1e8b335066516e2bd8c4c9e0ba9696a94b1cb030a88eac582305ff55e905e64fb77fe0edcd70a4e5296d3ec@34.65.175.185:30305",
        "enode://dd751a9ef8912be1bfa7a5e34e2c3785cc5253110bd929f385e07ba7ac19929fb0e0c5d93f77827291f4da02b2232240fbc47ea7ce04c46e333e452f8656b667@34.65.107.0:30305",
        "enode://c5d289b56a77b6a2342ca29956dfd07aadf45364dde8ab20d1dc4efd4d1bc6b4655d902501daea308f4d8950737a4e93a4dfedd17b49cd5760ffd127837ca965@34.65.202.239:30305",
        "enode://87a32fd13bd596b2ffca97020e31aef4ddcc1bbd4b95bb633d16c1329f654f34049ed240a36b449fda5e5225d70fe40bc667f53c304b71f8e68fc9d448690b51@3.231.138.188:30301",
        "enode://ca21ea8f176adb2e229ce2d700830c844af0ea941a1d8152a9513b966fe525e809c3a6c73a2c18a12b74ed6ec4380edf91662778fe0b79f6a591236e49e176f9@184.72.129.189:30301",
        "enode://acf4507a211ba7c1e52cdf4eef62cdc3c32e7c9c47998954f7ba024026f9a6b2150cd3f0b734d9c78e507ab70d59ba61dfe5c45e1078c7ad0775fb251d7735a2@3.220.145.177:30301",
        "enode://8a5a5006159bf079d06a04e5eceab2a1ce6e0f721875b2a9c96905336219dbe14203d38f70f3754686a6324f786c2f9852d8c0dd3adac2d080f4db35efc678c5@3.231.11.52:30301",
        "enode://cdadbe835308ad3557f9a1de8db411da1a260a98f8421d62da90e71da66e55e98aaa8e90aa7ce01b408a54e4bd2253d701218081ded3dbe5efbbc7b41d7cef79@54.198.153.150:30301",
    ];

    #[test]
    fn parse_boot_nodes() {
        const OP_SEPOLIA_CL_BOOTNODES: &str = "enr:-J64QBwRIWAco7lv6jImSOjPU_W266lHXzpAS5YOh7WmgTyBZkgLgOwo_mxKJq3wz2XRbsoBItbv1dCyjIoNq67mFguGAYrTxM42gmlkgnY0gmlwhBLSsHKHb3BzdGFja4S0lAUAiXNlY3AyNTZrMaEDmoWSi8hcsRpQf2eJsNUx-sqv6fH4btmo2HsAzZFAKnKDdGNwgiQGg3VkcIIkBg,enr:-J64QFa3qMsONLGphfjEkeYyF6Jkil_jCuJmm7_a42ckZeUQGLVzrzstZNb1dgBp1GGx9bzImq5VxJLP-BaptZThGiWGAYrTytOvgmlkgnY0gmlwhGsV-zeHb3BzdGFja4S0lAUAiXNlY3AyNTZrMaEDahfSECTIS_cXyZ8IyNf4leANlZnrsMEWTkEYxf4GMCmDdGNwgiQGg3VkcIIkBg";

        let config = Config::builder((Ipv4Addr::UNSPECIFIED, 30303).into())
            .add_cl_serialized_signed_boot_nodes(OP_SEPOLIA_CL_BOOTNODES)
            .build();

        let socket_1 = "18.210.176.114:9222".parse::<SocketAddrV4>().unwrap();
        let socket_2 = "107.21.251.55:9222".parse::<SocketAddrV4>().unwrap();

        assert_eq!(config.bootstrap_nodes.len(), 2);
        for node in config.bootstrap_nodes {
            let BootNode::Enr(node) = node else { panic!() };
            assert!(
                socket_1 == node.udp4_socket().unwrap() && socket_1 == node.tcp4_socket().unwrap() ||
                    socket_2 == node.udp4_socket().unwrap() &&
                        socket_2 == node.tcp4_socket().unwrap()
            );
            assert_eq!("84b4940500", hex::encode(node.get_raw_rlp("opstack").unwrap()));
        }
    }

    #[test]
    fn parse_enodes() {
        let config = Config::builder((Ipv4Addr::UNSPECIFIED, 30303).into())
            .add_serialized_unsigned_boot_nodes(BOOT_NODES_OP_MAINNET_AND_BASE_MAINNET)
            .build();

        let bootstrap_nodes =
            config.bootstrap_nodes.into_iter().map(|node| format!("{node}")).collect::<Vec<_>>();

        assert_eq!(bootstrap_nodes.len(), BOOT_NODES_OP_MAINNET_AND_BASE_MAINNET.len());
        for node in BOOT_NODES_OP_MAINNET_AND_BASE_MAINNET {
            assert!(bootstrap_nodes.iter().any(|n| n == node), "missing {node}");
        }
    }

    #[test]
    fn unsigned_boot_node_with_invalid_id_is_skipped() {
        let mut config = Config::builder((Ipv4Addr::UNSPECIFIED, 30303).into()).build();
        let invalid = NodeRecord::new((Ipv4Addr::LOCALHOST, 30303).into(), Default::default());
        config.insert_unsigned_boot_node(invalid);
        assert!(config.bootstrap_nodes.is_empty());
    }

    #[test]
    fn overwrite_ipv4_addr() {
        let rlpx_addr: Ipv4Addr = "192.168.0.1".parse().unwrap();

        let listen_config = DEFAULT_DISCOVERY_V5_LISTEN_CONFIG;

        let amended_config = amend_listen_config_wrt_rlpx(&listen_config, rlpx_addr.into());

        let config_socket_ipv4 = ipv4(&amended_config).unwrap();

        assert_eq!(*config_socket_ipv4.ip(), rlpx_addr);
        assert_eq!(config_socket_ipv4.port(), DEFAULT_DISCOVERY_V5_PORT);
        assert_eq!(ipv6(&amended_config), ipv6(&listen_config));
    }

    #[test]
    fn overwrite_ipv6_addr() {
        let rlpx_addr: Ipv6Addr = "fe80::1".parse().unwrap();

        let listen_config = DEFAULT_DISCOVERY_V5_LISTEN_CONFIG;

        let amended_config = amend_listen_config_wrt_rlpx(&listen_config, rlpx_addr.into());

        let config_socket_ipv6 = ipv6(&amended_config).unwrap();

        assert_eq!(*config_socket_ipv6.ip(), rlpx_addr);
        assert_eq!(config_socket_ipv6.port(), DEFAULT_DISCOVERY_V5_PORT);
        assert_eq!(ipv4(&amended_config), ipv4(&listen_config));
    }

    #[test]
    fn sibling_addr_uses_shared_port() {
        let listen_config = ListenConfig::DualStack {
            ipv4: Ipv4Addr::UNSPECIFIED,
            ipv4_port: 30303,
            ipv6: Ipv6Addr::UNSPECIFIED,
            ipv6_port: 9200,
        };
        let primary: SocketAddr = "0.0.0.0:30303".parse().unwrap();

        let addr = sibling_addr(&listen_config, primary, 30303).unwrap();
        assert_eq!(addr, "[::]:30303".parse::<SocketAddr>().unwrap());

        let listen_config = ListenConfig::Ipv4 { ip: Ipv4Addr::UNSPECIFIED, port: 30303 };
        assert_eq!(sibling_addr(&listen_config, primary, 30303), None);
    }

    #[test]
    fn advertised_ip_disables_enr_update() {
        let builder = || Config::builder((Ipv4Addr::UNSPECIFIED, 30303).into());
        assert!(builder().build().enr_update());
        assert!(!builder().disable_enr_update().build().enr_update());
        assert!(!builder().advertised_ip(Ipv4Addr::new(1, 2, 3, 4).into()).build().enr_update());
    }

    #[test]
    fn contactable_addr_by_ip_mode() {
        let sk = SecretKey::new(&mut rand::rng());
        let v4: SocketAddrV4 = "1.2.3.4:30303".parse().unwrap();
        let v6: SocketAddrV6 = "[2001:db8::1]:30304".parse().unwrap();
        let both = Enr::builder()
            .ip4(*v4.ip())
            .udp4(v4.port())
            .ip6(*v6.ip())
            .udp6(v6.port())
            .build(&sk)
            .unwrap();
        assert_eq!(IpMode::Ip4.get_contactable_addr(&both), Some(v4.into()));
        assert_eq!(IpMode::Ip6.get_contactable_addr(&both), Some(v6.into()));
        assert_eq!(IpMode::DualStack.get_contactable_addr(&both), Some(v6.into()));
        assert!(IpMode::DualStack.advertises(&both, v4.into()));
        assert!(IpMode::DualStack.advertises(&both, v6.into()));
        assert!(IpMode::Ip4.advertises(&both, v4.into()));
        assert!(!IpMode::Ip4.advertises(&both, v6.into()));
        assert!(IpMode::Ip6.advertises(&both, v6.into()));
        assert!(!IpMode::Ip6.advertises(&both, v4.into()));
        let other_port = SocketAddrV4::new(*v4.ip(), v4.port() + 1);
        assert!(!IpMode::DualStack.advertises(&both, other_port.into()));

        let zero_port = Enr::builder().ip4(*v4.ip()).udp4(0).build(&sk).unwrap();
        assert_eq!(IpMode::Ip4.get_contactable_addr(&zero_port), None);
        let unspecified = Enr::builder().ip4(Ipv4Addr::UNSPECIFIED).udp4(1).build(&sk).unwrap();
        assert_eq!(IpMode::DualStack.get_contactable_addr(&unspecified), None);
        let mapped = Enr::builder().ip6(v4.ip().to_ipv6_mapped()).udp6(1).build(&sk).unwrap();
        assert_eq!(IpMode::Ip6.get_contactable_addr(&mapped), None);

        // Dual stack falls back to IPv4 when the IPv6 socket is unusable.
        let unusable_v6 = [
            (*v6.ip(), 0),
            (Ipv6Addr::UNSPECIFIED, v6.port()),
            (v4.ip().to_ipv6_mapped(), v6.port()),
        ];
        for (ip6, udp6) in unusable_v6 {
            let enr = Enr::builder()
                .ip4(*v4.ip())
                .udp4(v4.port())
                .ip6(ip6)
                .udp6(udp6)
                .build(&sk)
                .unwrap();
            assert_eq!(IpMode::Ip4.get_contactable_addr(&enr), Some(v4.into()));
            assert_eq!(IpMode::Ip6.get_contactable_addr(&enr), None);
            assert_eq!(IpMode::DualStack.get_contactable_addr(&enr), Some(v4.into()));
        }
    }
}
