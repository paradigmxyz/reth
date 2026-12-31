//! Peer related implementations

use crate::{
    cache::LruMap,
    discovery::AddrTrust,
    error::SessionError,
    session::{Direction, PendingSessionHandshakeError},
    swarm::NetworkConnectionState,
    trusted_peers_resolver::TrustedPeersResolver,
};
use alloy_primitives::map::{hash_map::Entry, FbBuildHasher, HashMap, HashSet};
use futures::StreamExt;

use rand::Rng;
use reth_concurrency::_async::time::{self, Instant, Interval, Sleep};
use reth_eth_wire::{
    errors::{EthStreamError, P2PHandshakeError, P2PStreamError},
    DisconnectReason,
};
use reth_ethereum_forks::ForkId;
use reth_net_banlist::{is_global, BanList};
use reth_network_api::test_utils::{PeerCommand, PeersHandle};
use reth_network_peers::{NodeRecord, PeerId, TrustedPeer};
use reth_network_types::{
    is_connection_failed_reputation,
    peers::{
        config::{PeerBackoffDurations, PEER_ROTATION_MIN_UPTIME},
        reputation::{DEFAULT_REPUTATION, MAX_TRUSTED_PEER_REPUTATION_CHANGE},
    },
    BackoffKind, ConnectionsConfig, Peer, PeerAddr, PeerConnectionState, PeerKind, PeersConfig,
    PersistedPeerInfo, ReputationChangeKind, ReputationChangeOutcome, ReputationChangeWeights,
};
use std::{
    collections::VecDeque,
    fmt::Display,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{trace, warn};

/// Bound admission-time throttling independently of long-lived security bans.
const MAX_INCOMING_IP_THROTTLE_ENTRIES: u32 = 16_384;

/// Maintains the state of _all_ the peers known to the network.
///
/// This is supposed to be owned by the network itself, but can be reached via the [`PeersHandle`].
/// From this type, connections to peers are established or disconnected, see [`PeerAction`].
///
/// The [`PeersManager`] will be notified on peer related changes
#[derive(Debug)]
pub struct PeersManager {
    /// All peers known to the network.
    ///
    /// This is intentionally unbounded. A mainnet node can track tens of thousands of peers in
    /// normal operation, and most of the ones it never connected to are real nodes that only
    /// failed with short backoffs. A fixed cap would either turn fresh discoveries away or evict
    /// these peers, and would reload an arbitrary subset of the peers file on restart.
    ///
    /// Discovery limits what reaches this table instead: discv4 only announces a peer once it has
    /// answered a ping from the IP it advertised, now or in a recent bond, and DNS discovery only
    /// yields records from the node lists it is configured with. Basic peers that fail with a
    /// protocol error, or keep failing with severe backoffs, are removed.
    peers: HashMap<PeerId, Peer, FbBuildHasher<64>>,
    /// The set of trusted peer ids.
    ///
    /// This tracks peer ids that are considered trusted, but for which we don't necessarily have
    /// an address: [`Self::add_trusted_peer_id`]
    trusted_peer_ids: HashSet<PeerId, FbBuildHasher<64>>,
    /// A resolver used to periodically resolve DNS names for trusted peers. This updates the
    /// peer's address when the DNS records change.
    trusted_peers_resolver: TrustedPeersResolver,
    /// Copy of the sender half, so new [`PeersHandle`] can be created on demand.
    manager_tx: mpsc::UnboundedSender<PeerCommand>,
    /// Receiver half of the command channel.
    handle_rx: UnboundedReceiverStream<PeerCommand>,
    /// Buffered actions until the manager is polled.
    queued_actions: VecDeque<PeerAction>,
    /// Interval for triggering connections if there are free slots.
    refill_slots_interval: Interval,
    /// How to weigh reputation changes
    reputation_weights: ReputationChangeWeights,
    /// Tracks current slot stats.
    connection_info: ConnectionInfo,
    /// Tracks unwanted ips/peer ids.
    ban_list: BanList,
    /// Bounded recent-source throttle, separate from security bans.
    incoming_ip_throttle: LruMap<IpAddr, reth_concurrency::sync::time::Instant>,
    /// Tracks currently backed off peers.
    backed_off_peers: HashMap<PeerId, reth_concurrency::sync::time::Instant, FbBuildHasher<64>>,
    /// Interval at which to check for peers to unban and release from the backoff map.
    release_interval: Interval,
    /// How long to ban bad peers.
    ban_duration: Duration,
    /// How long peers to which we could not connect for non-fatal reasons, e.g.
    /// [`DisconnectReason::TooManyPeers`], are put in time out.
    backoff_durations: PeerBackoffDurations,
    /// If non-trusted peers should be connected to, or the connection from non-trusted
    /// incoming peers should be accepted.
    trusted_nodes_only: bool,
    /// Timestamp of the last time [`Self::tick`] was called.
    last_tick: Instant,
    /// Maximum number of backoff attempts before we give up on a peer and dropping.
    max_backoff_count: u8,
    /// Tracks the connection state of the node
    net_connection_state: NetworkConnectionState,
    /// How long to temporarily ban ip on an incoming connection attempt.
    incoming_ip_throttle_duration: Duration,
    /// IP address filter for restricting network connections to specific IP ranges.
    ip_filter: reth_net_banlist::IpFilter,
    /// If true, discovered peers without a confirmed ENR fork ID will not be added until their
    /// fork ID is verified via EIP-868.
    enforce_enr_fork_id: bool,
    /// One-shot sleep that fires when it's time to rotate a peer; reset with jitter after each
    /// fire. `None` when rotation is disabled.
    peer_rotation_sleep: Option<Pin<Box<Sleep>>>,
    /// Mean duration for computing jittered rotation intervals. `None` when rotation is disabled.
    peer_rotation_mean: Option<Duration>,
}

impl PeersManager {
    /// Create a new instance with the given config
    pub fn new(config: PeersConfig) -> Self {
        let PeersConfig {
            refill_slots_interval,
            connection_info,
            reputation_weights,
            ban_list,
            ban_duration,
            backoff_durations,
            trusted_nodes,
            trusted_nodes_only,
            trusted_nodes_resolution_interval,
            basic_nodes,
            persisted_peers,
            max_backoff_count,
            incoming_ip_throttle_duration,
            ip_filter,
            enforce_enr_fork_id,
            peer_rotation_interval,
        } = config;
        let (manager_tx, handle_rx) = mpsc::unbounded_channel();
        let now = Instant::now();

        // We use half of the interval to decrease the max duration to `150%` in worst case
        let unban_interval = ban_duration.min(backoff_durations.low) / 2;

        // Persisted rows are not counted, since filtered ones would keep their space reserved.
        let mut peers: HashMap<PeerId, Peer, FbBuildHasher<64>> = HashMap::with_capacity_and_hasher(
            trusted_nodes.len() + basic_nodes.len(),
            Default::default(),
        );
        let mut trusted_peer_ids: HashSet<PeerId, FbBuildHasher<64>> =
            HashSet::with_capacity_and_hasher(trusted_nodes.len(), Default::default());

        for trusted_peer in &trusted_nodes {
            // Tracked even if resolution fails or the address is filtered, otherwise the resolver's
            // later results for this peer are discarded as revoked.
            trusted_peer_ids.insert(trusted_peer.id);
            match trusted_peer.resolve_blocking() {
                Ok(NodeRecord { address, tcp_port, udp_port, id }) => {
                    if !ip_filter.is_allowed(&address) {
                        trace!(target: "net::peers", ?id, ?address, "Skipping trusted peer address not in allowed ranges");
                        continue
                    }
                    peers.entry(id).or_insert_with(|| {
                        Peer::trusted(PeerAddr::new_with_ports(address, tcp_port, Some(udp_port)))
                    });
                }
                Err(err) => {
                    warn!(target: "net::peers", ?err, "Failed to resolve trusted peer");
                }
            }
        }

        for PersistedPeerInfo { record, kind, fork_id, reputation } in persisted_peers {
            // When enforce_enr_fork_id is enabled, skip persisted peers that don't have a
            // confirmed fork ID. These were likely accumulated from a different network during
            // a prior run without the flag.
            if enforce_enr_fork_id && fork_id.is_none() {
                continue
            }
            let NodeRecord { address, tcp_port, udp_port, id } = record;
            // Filtering an address does not revoke the peer's trusted identity.
            if kind.is_trusted() {
                trusted_peer_ids.insert(id);
            }
            if !ip_filter.is_allowed(&address) {
                trace!(target: "net::peers", ?id, ?address, "Skipping persisted peer from IP not in allowed ranges");
                continue
            }
            peers.entry(id).or_insert_with(|| {
                let mut peer = Peer::with_kind(
                    PeerAddr::new_with_ports(address, tcp_port, Some(udp_port)),
                    kind,
                );
                peer.fork_id = fork_id.map(Box::new);
                peer.reputation = reputation;
                peer
            });
        }

        for NodeRecord { address, tcp_port, udp_port, id } in basic_nodes {
            if !ip_filter.is_allowed(&address) {
                trace!(target: "net::peers", ?id, ?address, "Skipping basic peer from IP not in allowed ranges");
                continue
            }
            peers.entry(id).or_insert_with(|| {
                Peer::new(PeerAddr::new_with_ports(address, tcp_port, Some(udp_port)))
            });
        }

        // A trusted peer with an unresolved or filtered address has no trusted entry yet, so any
        // persisted or basic fallback record must inherit its trusted kind.
        for id in &trusted_peer_ids {
            if let Some(peer) = peers.get_mut(id) {
                peer.kind = PeerKind::Trusted;
            }
        }

        trace!(target: "net::peers", trusted_peers=?trusted_peer_ids, "Initialized peers manager");

        Self {
            peers,
            trusted_peer_ids,
            trusted_peers_resolver: TrustedPeersResolver::new(
                trusted_nodes,
                time::interval(trusted_nodes_resolution_interval), // 1 hour
            ),
            manager_tx,
            handle_rx: UnboundedReceiverStream::new(handle_rx),
            queued_actions: Default::default(),
            reputation_weights,
            refill_slots_interval: time::interval(refill_slots_interval),
            release_interval: time::interval_at(now + unban_interval, unban_interval),
            connection_info: ConnectionInfo::new(connection_info),
            ban_list,
            incoming_ip_throttle: LruMap::new(MAX_INCOMING_IP_THROTTLE_ENTRIES),
            backed_off_peers: Default::default(),
            ban_duration,
            backoff_durations,
            trusted_nodes_only,
            last_tick: Instant::now(),
            max_backoff_count,
            net_connection_state: NetworkConnectionState::default(),
            incoming_ip_throttle_duration,
            ip_filter,
            enforce_enr_fork_id,
            peer_rotation_sleep: peer_rotation_interval
                .map(|mean| Box::pin(time::sleep(jitter_rotation_interval(mean)))),
            peer_rotation_mean: peer_rotation_interval,
        }
    }

    /// Returns a new [`PeersHandle`] that can send commands to this type.
    pub(crate) fn handle(&self) -> PeersHandle {
        PeersHandle::new(self.manager_tx.clone())
    }

    /// Returns the number of peers in the peer set
    #[inline]
    pub(crate) fn num_known_peers(&self) -> usize {
        self.peers.len()
    }

    /// Returns an iterator over all peers as [`NodeRecord`]s.
    pub(crate) fn iter_peers(&self) -> impl Iterator<Item = NodeRecord> + '_ {
        self.peers.iter().map(|(peer_id, v)| {
            NodeRecord::new_with_ports(
                v.addr.tcp().ip(),
                v.addr.tcp().port(),
                v.addr.udp().map(|addr| addr.port()),
                *peer_id,
            )
        })
    }

    /// Returns an iterator over peers suitable for persisting to disk.
    ///
    /// Filters out backed-off and banned peers, and untrusted peers tracked only until their
    /// session ends, and includes metadata like kind, fork ID, and reputation.
    pub(crate) fn persistable_peers(&self) -> impl Iterator<Item = PersistedPeerInfo> + '_ {
        self.peers
            .iter()
            .filter(|(_, peer)| !peer.is_backed_off() && !peer.is_banned() && !peer.is_temporary())
            .map(|(peer_id, peer)| PersistedPeerInfo {
                record: NodeRecord::new_with_ports(
                    peer.addr.tcp().ip(),
                    peer.addr.tcp().port(),
                    peer.addr.udp().map(|addr| addr.port()),
                    *peer_id,
                ),
                kind: peer.kind,
                fork_id: peer.fork_id.as_deref().copied(),
                reputation: peer.reputation,
            })
    }

    /// Returns the `NodeRecord` and `PeerKind` for the given peer id
    pub(crate) fn peer_by_id(&self, peer_id: PeerId) -> Option<(NodeRecord, PeerKind)> {
        self.peers.get(&peer_id).map(|v| {
            (
                NodeRecord::new_with_ports(
                    v.addr.tcp().ip(),
                    v.addr.tcp().port(),
                    v.addr.udp().map(|addr| addr.port()),
                    peer_id,
                ),
                v.kind,
            )
        })
    }

    /// Returns `true` if the given peer is connected via an inbound session.
    pub(crate) fn is_inbound_peer(&self, peer_id: &PeerId) -> bool {
        self.peers.get(peer_id).is_some_and(|p| {
            matches!(p.state, PeerConnectionState::In | PeerConnectionState::DisconnectingIn)
        })
    }

    /// Returns an iterator over all peer ids for peers with the given kind
    pub(crate) fn peers_by_kind(&self, kind: PeerKind) -> impl Iterator<Item = PeerId> + '_ {
        self.peers.iter().filter_map(move |(peer_id, peer)| (peer.kind == kind).then_some(*peer_id))
    }

    /// Returns the number of currently active inbound connections.
    #[inline]
    pub(crate) const fn num_inbound_connections(&self) -> usize {
        self.connection_info.num_inbound
    }

    /// Returns the number of currently __active__ outbound connections.
    #[inline]
    pub(crate) const fn num_outbound_connections(&self) -> usize {
        self.connection_info.num_outbound
    }

    /// Returns the number of currently pending outbound connections.
    #[inline]
    pub(crate) const fn num_pending_outbound_connections(&self) -> usize {
        self.connection_info.num_pending_out
    }

    /// Returns the number of currently backed off peers.
    #[inline]
    pub(crate) fn num_backed_off_peers(&self) -> usize {
        self.backed_off_peers.len()
    }

    /// Invoked when a new _incoming_ tcp connection is accepted.
    ///
    /// returns an error if the inbound ip address is on the ban list
    pub(crate) fn on_incoming_pending_session(
        &mut self,
        addr: IpAddr,
    ) -> Result<(), InboundConnectionError> {
        // Check if the IP is in the allowed ranges (netrestrict)
        if !self.ip_filter.is_allowed(&addr) {
            trace!(target: "net", ?addr, "Rejecting connection from IP not in allowed ranges");
            return Err(InboundConnectionError::IpBanned)
        }

        if self.ban_list.is_banned_ip(&addr) ||
            self.incoming_ip_throttle
                .get(&addr)
                .is_some_and(|until| *until > reth_concurrency::sync::time::Instant::now())
        {
            return Err(InboundConnectionError::IpBanned)
        }

        // A connection turned away for capacity still costs a handshake to send the disconnect, so
        // every admission attempt is rate limited.
        self.throttle_incoming_ip(addr);

        // check if we even have slots for a new incoming connection
        if !self.connection_info.has_in_capacity() {
            if self.trusted_peer_ids.is_empty() {
                // if we don't have any incoming slots and no trusted peers, we don't accept any new
                // connections
                return Err(InboundConnectionError::ExceedsCapacity)
            }

            // there's an edge case here where no incoming connections besides from trusted peers
            // are allowed (max_inbound == 0), in which case we still need to allow new pending
            // incoming connections until all trusted peers are connected. The identity of a pending
            // connection is not known yet, so this is bounded by the number of trusted peers.
            let max_inbound =
                self.trusted_peer_ids.len().max(self.connection_info.config.max_inbound);
            if self.connection_info.num_pending_in < max_inbound {
                self.connection_info.inc_pending_in();
                return Ok(())
            }

            // all trusted peers are either connected or connecting
            return Err(InboundConnectionError::ExceedsCapacity)
        }

        // also cap the incoming connections we can process at once
        if !self.connection_info.has_in_pending_capacity() {
            return Err(InboundConnectionError::ExceedsCapacity)
        }

        self.connection_info.inc_pending_in();
        Ok(())
    }

    /// Invoked when a previous call to [`Self::on_incoming_pending_session`] succeeded but it was
    /// rejected.
    pub(crate) const fn on_incoming_pending_session_rejected_internally(&mut self) {
        self.connection_info.decr_pending_in();
    }

    /// Invoked when a pending session was closed.
    pub(crate) const fn on_incoming_pending_session_gracefully_closed(&mut self) {
        self.connection_info.decr_pending_in()
    }

    /// Invoked when a pending session was closed.
    pub(crate) fn on_incoming_pending_session_dropped(
        &mut self,
        remote_addr: SocketAddr,
        err: &PendingSessionHandshakeError,
    ) {
        if err.is_fatal_protocol_error() {
            self.ban_ip(remote_addr.ip());

            if err.merits_discovery_ban() {
                self.queued_actions
                    .push_back(PeerAction::DiscoveryBanIp { ip_addr: remote_addr.ip() })
            }
        }

        self.connection_info.decr_pending_in();
    }

    /// Called when a new _incoming_ active session was established to the given peer.
    ///
    /// This will update the state of the peer if not yet tracked.
    ///
    /// If the reputation of the peer is below the `BANNED_REPUTATION` threshold, a disconnect will
    /// be scheduled.
    pub(crate) fn on_incoming_session_established(&mut self, peer_id: PeerId, addr: SocketAddr) {
        self.connection_info.decr_pending_in();

        // we only need to check the peer id here as the ip address will have been checked at
        // on_incoming_pending_session. We also check if the peer is in the backoff list here.
        if self.ban_list.is_banned_peer(&peer_id) {
            self.queued_actions.push_back(PeerAction::DisconnectBannedIncoming { peer_id });
            return
        }

        // check if the peer is trustable or not
        let is_trusted = self.trusted_peer_ids.contains(&peer_id);
        if self.trusted_nodes_only && !is_trusted {
            self.queued_actions.push_back(PeerAction::DisconnectUntrustedIncoming { peer_id });
            return
        }

        // Reward the connected peers before the new one joins them. Less than a second carries
        // over to the next tick, so the new peer gains at most one point for time before its
        // session.
        self.tick();

        match self.peers.entry(peer_id) {
            Entry::Occupied(mut entry) => {
                let peer = entry.get_mut();
                if peer.is_banned() {
                    self.queued_actions.push_back(PeerAction::DisconnectBannedIncoming { peer_id });
                    return
                }
                // it might be the case that we're also trying to connect to this peer at the same
                // time, so we need to adjust the state here
                if peer.state.is_pending_out() {
                    self.connection_info.decr_state(peer.state);
                }

                peer.state = PeerConnectionState::In;
                peer.mark_connected();
            }
            Entry::Vacant(entry) => {
                // peer is missing in the table, we add it but mark it as to be removed after
                // disconnect, because we only know the outgoing port
                let mut peer = Peer::with_state(PeerAddr::from_tcp(addr), PeerConnectionState::In);
                peer.mark_connected();
                peer.remove_after_disconnect = true;
                if is_trusted {
                    peer.kind = PeerKind::Trusted;
                }
                entry.insert(peer);
                self.queued_actions.push_back(PeerAction::PeerAdded(peer_id));
            }
        }

        let has_in_capacity = self.has_inbound_capacity(peer_id);
        // increment new incoming connection
        self.connection_info.inc_in();

        // disconnect the peer if we don't have capacity for more inbound connections
        if !has_in_capacity {
            self.queued_actions.push_back(PeerAction::Disconnect {
                peer_id,
                reason: Some(DisconnectReason::TooManyPeers),
            });
        }
    }

    /// Checks capacity before an incoming session can supersede an outbound attempt.
    pub(crate) fn has_inbound_capacity(&self, peer_id: PeerId) -> bool {
        self.connection_info.has_in_capacity() ||
            self.trusted_peer_ids.contains(&peer_id) ||
            self.peers.get(&peer_id).is_some_and(|peer| peer.is_trusted())
    }

    /// Returns the reason to reject an incoming session before it is activated, or `None` if the
    /// session may become active.
    pub(crate) fn inbound_session_rejection(&self, peer_id: PeerId) -> Option<DisconnectReason> {
        if self.ban_list.is_banned_peer(&peer_id) ||
            self.peers.get(&peer_id).is_some_and(|peer| peer.is_banned()) ||
            (self.trusted_nodes_only && !self.trusted_peer_ids.contains(&peer_id))
        {
            return Some(DisconnectReason::DisconnectRequested)
        }
        (!self.has_inbound_capacity(peer_id)).then_some(DisconnectReason::TooManyPeers)
    }

    /// Bans the peer temporarily with the configured ban timeout
    fn ban_peer(&mut self, peer_id: PeerId) {
        let ban_duration = if let Some(peer) = self.peers.get(&peer_id) &&
            (peer.is_trusted() || peer.is_static())
        {
            // For misbehaving trusted or static peers, we provide a bit more leeway when
            // penalizing them.
            self.backoff_durations.low / 2
        } else {
            self.ban_duration
        };

        self.ban_list
            .ban_peer_until(peer_id, reth_concurrency::sync::time::Instant::now() + ban_duration);
        self.queued_actions.push_back(PeerAction::BanPeer { peer_id });
    }

    /// Bans the IP temporarily with the configured ban timeout
    fn ban_ip(&mut self, ip: IpAddr) {
        self.ban_list
            .ban_ip_until(ip, reth_concurrency::sync::time::Instant::now() + self.ban_duration);
    }

    /// Rate limits recent global sources without allowing the throttle state to grow unbounded.
    fn throttle_incoming_ip(&mut self, ip: IpAddr) {
        if is_global(&ip) {
            // Evict the least recently used throttle when full. Security bans are never evicted,
            // and a new source still gets throttled without blocking unrelated admissions.
            self.incoming_ip_throttle.insert(
                ip,
                reth_concurrency::sync::time::Instant::now() + self.incoming_ip_throttle_duration,
            );
        }
    }

    /// Temporarily puts the peer in timeout by inserting it into the backedoff peers set
    fn backoff_peer_until(
        &mut self,
        peer_id: PeerId,
        until: reth_concurrency::sync::time::Instant,
    ) {
        trace!(target: "net::peers", ?peer_id, "backing off");

        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.backed_off = true;
            self.backed_off_peers.insert(peer_id, until);
        }
    }

    /// Clears the peer's unauthenticated dial failures, e.g. after its address changed or it became
    /// trusted or static, and shortens a pending backoff to the base delay those failures extended.
    fn reset_unauthenticated_dial_failures(&mut self, peer_id: PeerId) {
        if let Some(peer) = self.peers.get_mut(&peer_id) &&
            peer.unauthenticated_dial_failures > 0
        {
            peer.unauthenticated_dial_failures = 0;
            let base = self.backoff_durations.backoff_until(BackoffKind::Low, 0);
            if let Some(until) = self.backed_off_peers.get_mut(&peer_id) {
                *until = (*until).min(base);
            }
        }
    }

    /// Unbans the peer
    fn unban_peer(&mut self, peer_id: PeerId) {
        self.ban_list.unban_peer(&peer_id);
        self.queued_actions.push_back(PeerAction::UnBanPeer { peer_id });
    }

    /// Tick function to update reputation of all connected peers.
    /// Peers are rewarded with reputation increases for the time they are connected since the last
    /// tick. This is to prevent peers from being disconnected eventually due to slashed
    /// reputation because of some bad messages (most likely transaction related)
    ///
    /// Only whole seconds are rewarded. The rest of the elapsed time stays with the next tick, so
    /// callers that tick more than once per second neither lose it nor scan the peers again.
    fn tick(&mut self) {
        let now = Instant::now();
        // Determine the number of seconds since the last tick.
        // Ensuring that now is always greater than last_tick to account for issues with system
        // time.
        let secs_since_last_tick =
            if self.last_tick > now { 0 } else { (now - self.last_tick).as_secs() };
        if secs_since_last_tick == 0 {
            return
        }
        self.last_tick += Duration::from_secs(secs_since_last_tick);
        let secs_since_last_tick = i32::try_from(secs_since_last_tick).unwrap_or(i32::MAX);

        // update reputation via seconds connected
        for peer in self.peers.iter_mut().filter(|(_, peer)| peer.state.is_connected()) {
            // update reputation via seconds connected, but keep the target _around_ the default
            // reputation.
            if peer.1.reputation < DEFAULT_REPUTATION {
                peer.1.reputation =
                    peer.1.reputation.saturating_add(secs_since_last_tick).min(DEFAULT_REPUTATION);
            }
        }
    }

    /// Returns the tracked reputation for a peer.
    pub(crate) fn get_reputation(&self, peer_id: &PeerId) -> Option<i32> {
        self.peers.get(peer_id).map(|peer| peer.reputation)
    }

    /// Apply the corresponding reputation change to the given peer.
    ///
    /// If the peer is a trusted peer, it will be exempt from reputation slashing for certain
    /// reputation changes that can be attributed to network conditions. If the peer is a
    /// trusted peer, it will also be less strict with the reputation slashing.
    pub(crate) fn apply_reputation_change(&mut self, peer_id: &PeerId, rep: ReputationChangeKind) {
        trace!(target: "net::peers", ?peer_id, reputation=?rep, "applying reputation change");

        let reputation_change = if rep.is_reset() {
            None
        } else {
            let reputation_change = self.reputation_weights.change(rep).as_i32();
            if reputation_change == 0 {
                return
            }
            Some(reputation_change)
        };

        let outcome = if let Some(peer) = self.peers.get_mut(peer_id) {
            if let Some(mut reputation_change) = reputation_change {
                if peer.is_trusted() || peer.is_static() {
                    // exempt trusted and static peers from reputation slashing for
                    if matches!(
                        rep,
                        ReputationChangeKind::Dropped |
                            ReputationChangeKind::BadAnnouncement |
                            ReputationChangeKind::Timeout |
                            ReputationChangeKind::AlreadySeenTransaction
                    ) {
                        return
                    }

                    // also be less strict with the reputation slashing for trusted peers
                    if reputation_change < MAX_TRUSTED_PEER_REPUTATION_CHANGE {
                        // this caps the reputation change to the maximum allowed for trusted peers
                        reputation_change = MAX_TRUSTED_PEER_REPUTATION_CHANGE;
                    }
                }
                peer.apply_reputation(reputation_change, rep)
            } else {
                peer.reset_reputation()
            }
        } else {
            return
        };

        match outcome {
            ReputationChangeOutcome::None => {}
            ReputationChangeOutcome::Ban => {
                self.ban_peer(*peer_id);
            }
            ReputationChangeOutcome::Unban => self.unban_peer(*peer_id),
            ReputationChangeOutcome::DisconnectAndBan => {
                self.queued_actions.push_back(PeerAction::Disconnect {
                    peer_id: *peer_id,
                    reason: Some(DisconnectReason::DisconnectRequested),
                });
                self.ban_peer(*peer_id);
            }
        }
    }

    /// Gracefully disconnected a pending _outgoing_ session
    pub(crate) fn on_outgoing_pending_session_gracefully_closed(&mut self, peer_id: &PeerId) {
        if let Some(peer) = self.peers.get_mut(peer_id) &&
            peer.state.is_pending_out()
        {
            self.connection_info.release(peer);
            if peer.is_temporary() {
                // a temporary peer is removed however its dial ends
                self.forget_peer(*peer_id);
            }
        }
    }

    /// Invoked when an _outgoing_ pending session was closed during authentication or the
    /// handshake.
    pub(crate) fn on_outgoing_pending_session_dropped(
        &mut self,
        remote_addr: &SocketAddr,
        peer_id: &PeerId,
        err: &PendingSessionHandshakeError,
    ) {
        if matches!(
            err,
            PendingSessionHandshakeError::Ecies(_) | PendingSessionHandshakeError::Timeout
        ) || matches!(
            err,
            PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
                P2PStreamError::HandshakeError(
                    P2PHandshakeError::Timeout | P2PHandshakeError::NoResponse
                )
            ))
        ) || matches!(err, PendingSessionHandshakeError::Eth(error) if error.as_io().is_some())
        {
            // ACK, transport, and Hello timeout errors can precede the first authenticated frame.
            // The outer timeout carries no handshake phase, so it is also treated conservatively.
            // Back off the attempt without penalizing that identity or its discovery record.
            if let Some(peer) = self.peers.get_mut(peer_id) &&
                peer.state.is_pending_out()
            {
                // Basic peers back off longer after each consecutive failure so that repeatedly
                // failing peers don't keep taking precedence over untried candidates.
                // A late failure from a previous address says nothing about the current one.
                let failures = if peer.is_trusted() ||
                    peer.is_static() ||
                    self.trusted_peer_ids.contains(peer_id) ||
                    peer.addr.tcp() != *remote_addr
                {
                    0
                } else {
                    peer.unauthenticated_dial_failures =
                        peer.unauthenticated_dial_failures.saturating_add(1);
                    peer.unauthenticated_dial_failures - 1
                };
                self.on_outgoing_pending_session_gracefully_closed(peer_id);
                self.backoff_peer_until(
                    *peer_id,
                    self.backoff_durations.backoff_until(BackoffKind::Low, failures),
                );
                self.retry_discovered(*peer_id);
                self.fill_outbound_slots();
            }
            return
        }
        self.on_connection_failure(remote_addr, peer_id, err, ReputationChangeKind::FailedToConnect)
    }

    /// Gracefully disconnected an active session
    pub(crate) fn on_active_session_gracefully_closed(&mut self, peer_id: PeerId) {
        let Some(peer) = self.peers.get_mut(&peer_id) else { return };
        trace!(target: "net::peers", ?peer_id, direction=?peer.state, "active session gracefully closed");
        self.connection_info.release(peer);

        if peer.is_temporary() {
            // this peer should be removed from the set
            self.forget_peer(peer_id);
        } else {
            // we reset the backoff counter since we're able to establish a successful session to
            // that peer
            peer.severe_backoff_counter = 0;

            // but we're backing off slightly to avoid dialing the peer again right away, to give
            // the remote time to also properly register the closed session and clean up and to
            // avoid any issues with ip throttling on the remote in case this session was terminated
            // right away.
            trace!(target: "net::peers", ?peer_id, kind=?peer.kind, duration=?self.incoming_ip_throttle_duration, "backing off on gracefully closed session");
            self.backoff_peer_until(
                peer_id,
                reth_concurrency::sync::time::Instant::now() + self.incoming_ip_throttle_duration,
            );
        }

        self.fill_outbound_slots();
    }

    /// Called when a _pending_ outbound connection is successful.
    pub(crate) fn on_active_outgoing_established(&mut self, peer_id: PeerId) {
        let at_capacity = self.connection_info.is_outbound_at_capacity();
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            trace!(target: "net::peers", ?peer_id, "established active outgoing connection");
            self.connection_info.decr_state(peer.state);
            self.connection_info.inc_out();
            peer.state = PeerConnectionState::Out;
            peer.mark_connected();
            if peer.is_temporary() {
                // `Self::remove_peer` ran during the dial, when there was no session to disconnect.
                peer.state.disconnect();
                self.queued_actions.push_back(PeerAction::Disconnect {
                    peer_id,
                    reason: Some(DisconnectReason::DisconnectRequested),
                });
            } else if at_capacity &&
                !peer.is_trusted() &&
                !peer.is_static() &&
                !self.trusted_peer_ids.contains(&peer_id)
            {
                self.queued_actions.push_back(PeerAction::Disconnect {
                    peer_id,
                    reason: Some(DisconnectReason::TooManyPeers),
                });
            }
        }
    }

    /// Called when an _active_ session to a peer was forcefully dropped due to an error.
    ///
    /// Depending on whether the error is fatal, the peer will be removed from the peer set, unless
    /// it is trusted or static, otherwise its reputation is slashed and it is backed off. A peer
    /// tracked only until its session ends is removed from the set as well.
    pub(crate) fn on_active_session_dropped(
        &mut self,
        remote_addr: &SocketAddr,
        peer_id: &PeerId,
        err: &EthStreamError,
    ) {
        self.on_connection_failure(remote_addr, peer_id, err, ReputationChangeKind::Dropped)
    }

    /// Called when an attempt to create an _outgoing_ pending session failed while setting up a tcp
    /// connection.
    pub(crate) fn on_outgoing_connection_failure(
        &mut self,
        remote_addr: &SocketAddr,
        peer_id: &PeerId,
        err: &io::Error,
    ) {
        // there's a race condition where we accepted an incoming connection while we were trying to
        // connect to the same peer at the same time. if the outgoing connection failed
        // after the incoming connection was accepted, we can ignore this error
        if let Some(peer) = self.peers.get(peer_id) {
            if peer.state.is_incoming() {
                // we already have an active connection to the peer, so we can ignore this error
                return
            }

            if peer.is_trusted() && is_connection_failed_reputation(peer.reputation) {
                // trigger resolution task for trusted peer since multiple connection failures
                // occurred
                self.trusted_peers_resolver.interval.reset_immediately();
            }
        }

        self.on_connection_failure(
            remote_addr,
            peer_id,
            err,
            ReputationChangeKind::FailedToConnect,
        );
        self.retry_discovered(*peer_id);
    }

    fn on_connection_failure(
        &mut self,
        remote_addr: &SocketAddr,
        peer_id: &PeerId,
        err: impl SessionError,
        reputation_change: ReputationChangeKind,
    ) {
        trace!(target: "net::peers", ?remote_addr, ?peer_id, %err, "handling failed connection");

        if err.is_fatal_protocol_error() {
            trace!(target: "net::peers", ?remote_addr, ?peer_id, %err, "fatal connection error");
            self.on_fatal_failure(remote_addr, *peer_id, err, reputation_change);
        } else {
            self.on_recoverable_failure(*peer_id, err.should_backoff(), reputation_change);
        }

        self.fill_outbound_slots();
    }

    // Bans a peer we can't have a connection with due to protocol related issues, and removes it
    // unless it is trusted, or static with an active session.
    fn on_fatal_failure(
        &mut self,
        remote_addr: &SocketAddr,
        peer_id: PeerId,
        err: impl SessionError,
        reputation_change: ReputationChangeKind,
    ) {
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            self.connection_info.release(peer);
            // A failed handshake means a static peer is incompatible, so it is only kept if it had
            // an active session and wasn't already removed.
            let had_session = reputation_change.is_dropped();
            if peer.is_trusted() || (peer.is_static() && had_session && !peer.is_temporary()) {
                // Dials don't check the ban list, so a kept peer also waits out a backoff.
                self.backoff_peer_until(
                    peer_id,
                    reth_concurrency::sync::time::Instant::now() + self.backoff_durations.low,
                );
            } else {
                self.forget_peer(peer_id);
                // If the error is caused by a peer that should be banned from discovery
                if err.merits_discovery_ban() {
                    self.queued_actions.push_back(PeerAction::DiscoveryBanPeerId {
                        peer_id,
                        ip_addr: remote_addr.ip(),
                    })
                }
            }
        }

        self.ban_peer(peer_id);
    }

    // Backs off the peer or reduces its reputation, and removes it if it is temporary or was backed
    // off too many times.
    fn on_recoverable_failure(
        &mut self,
        peer_id: PeerId,
        backoff: Option<BackoffKind>,
        reputation_change: ReputationChangeKind,
    ) {
        let Some(peer) = self.peers.get_mut(&peer_id) else { return };
        self.connection_info.release(peer);
        let is_trusted_or_static = peer.is_trusted() || peer.is_static();
        let had_session = reputation_change.is_dropped();
        let was_banned = peer.is_banned();

        let backoff_until = match backoff {
            Some(_) if is_trusted_or_static => {
                // provide a bit more leeway for trusted peers and use a lower backoff so that we
                // keep re-trying them after backing off shortly, but we should at least backoff for
                // the low duration to not violate the ip based inbound connection throttle that
                // peer has in place, because this peer might not have us registered as a trusted
                // peer.
                let backoff = self.backoff_durations.low;
                trace!(target: "net::peers", ?peer_id, ?backoff, "backing off trusted peer");
                Some(reth_concurrency::sync::time::Instant::now() + backoff)
            }
            Some(kind) => {
                // This backoff replaces any escalated one, so a later reset must not shorten it.
                peer.unauthenticated_dial_failures = 0;
                if kind.is_severe() {
                    peer.severe_backoff_counter = peer.severe_backoff_counter.saturating_add(1);
                }
                trace!(target: "net::peers", ?peer_id, ?kind, severe_backoff_counter=peer.severe_backoff_counter, "backing off basic peer");

                // The peer has signaled that it is currently unable to process any more
                // connections, so we will hold off on attempting any new connections for a while
                Some(self.backoff_durations.backoff_until(kind, peer.severe_backoff_counter))
            }
            None => {
                // If the error was not a backoff error, we reduce the peer's reputation. Trusted
                // and static peers are exempt from `Dropped`, as in `apply_reputation_change`.
                if !(had_session && is_trusted_or_static) {
                    let reputation_change = self.reputation_weights.change(reputation_change);
                    peer.reputation = peer.reputation.saturating_add(reputation_change.as_i32());
                }
                // An active session closed on an error isn't redialed sooner than after a graceful
                // close.
                had_session.then(|| {
                    reth_concurrency::sync::time::Instant::now() +
                        self.incoming_ip_throttle_duration
                })
            }
        };

        // a temporary peer is removed however its session ends, other peers only if they have been
        // backed off too many times and are _not_ trusted or static
        let remove_peer = peer.is_temporary() ||
            (peer.severe_backoff_counter > self.max_backoff_count && !is_trusted_or_static);

        // Without a timed ban, the peer's reputation would never be reset. Failed dials get none,
        // so that they don't resume whenever the ban expires.
        if had_session && !was_banned && peer.is_banned() {
            self.ban_peer(peer_id);
        }

        if remove_peer {
            trace!(target: "net", ?peer_id, "removed peer after failed connection");
            self.forget_peer(peer_id);
        } else if let Some(backoff_until) = backoff_until {
            // otherwise, backoff the peer if marked as such
            self.backoff_peer_until(peer_id, backoff_until);
        }
    }

    // Requests the last discovered address of a peer after a dial didn't reach it, because a new IP
    // was ignored while the dials worked.
    fn retry_discovered(&mut self, peer_id: PeerId) {
        if self.peers.get(&peer_id).is_some_and(Peer::may_have_moved) {
            self.queued_actions.push_back(PeerAction::RetryDiscovered(peer_id));
        }
    }

    /// Invoked if a pending session was disconnected because there's already a connection to the
    /// peer.
    ///
    /// If the session was an outgoing connection, this means that the peer initiated a connection
    /// to us at the same time and this connection is already established.
    pub(crate) const fn on_already_connected(&mut self, direction: Direction) {
        match direction {
            Direction::Incoming => {
                // need to decrement the ingoing counter
                self.connection_info.decr_pending_in();
            }
            Direction::Outgoing(_) => {
                // cleanup is handled when the incoming active session is activated in
                // `on_incoming_session_established`
            }
        }
    }

    /// Called for a newly discovered peer.
    ///
    /// If the peer exists, its address is updated, and its `fork_id` if one is provided.
    pub(crate) fn add_peer(&mut self, peer_id: PeerId, addr: PeerAddr, fork_id: Option<ForkId>) {
        self.add_peer_kind(peer_id, None, addr, fork_id)
    }

    /// Called for a peer found through discovery.
    ///
    /// If `enforce_enr_fork_id` is set, an unknown peer is only added once a record carries its
    /// `fork_id`. A known peer keeps the parts of its dial address that `trust` doesn't cover,
    /// but a failing basic peer also takes a new IP from [`AddrTrust::Port`].
    pub(crate) fn add_discovered_peer(
        &mut self,
        peer_id: PeerId,
        addr: PeerAddr,
        fork_id: Option<ForkId>,
        trust: AddrTrust,
    ) {
        // An inbound-only peer has just the source port of its connection, so no dial address.
        let known = self
            .peers
            .get(&peer_id)
            .filter(|peer| !(peer.state.is_incoming() && peer.remove_after_disconnect));
        let addr = match (known, trust) {
            (Some(peer), AddrTrust::Referred) => peer.addr,
            // An ignored IP is offered again once a basic peer can't be reached.
            (Some(peer), AddrTrust::Port)
                if !peer.may_have_moved() &&
                    peer.addr.tcp().ip().to_canonical() != addr.tcp().ip().to_canonical() =>
            {
                peer.addr
            }
            (None, _) if self.enforce_enr_fork_id && fork_id.is_none() => return,
            _ => addr,
        };
        self.add_peer(peer_id, addr, fork_id);
    }

    /// Marks the given peer as trusted.
    pub(crate) fn add_trusted_peer_id(&mut self, peer_id: PeerId) {
        self.trusted_peer_ids.insert(peer_id);
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.kind = PeerKind::Trusted;
        }
        self.reset_unauthenticated_dial_failures(peer_id);
    }

    /// Called for a newly discovered trusted peer.
    ///
    /// If the peer already exists, then the address and kind will be updated.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn add_trusted_peer(&mut self, peer_id: PeerId, addr: PeerAddr) {
        self.add_peer_kind(peer_id, Some(PeerKind::Trusted), addr, None)
    }

    /// Adds a trusted peer that may use a hostname instead of an IP address.
    ///
    /// An already tracked peer is marked as trusted right away.
    pub(crate) fn add_trusted_peer_node(&mut self, trusted: TrustedPeer) {
        let peer_id = trusted.id;
        self.add_trusted_peer_id(peer_id);
        self.trusted_peers_resolver.remove(peer_id);
        self.trusted_peers_resolver.trusted_peers.push(trusted);
        self.trusted_peers_resolver.interval.reset_immediately();
    }

    /// Called for a newly discovered peer.
    ///
    /// If the peer exists, its address is updated, and its `fork_id` if one is provided.
    /// If the peer exists and a [`PeerKind`] is provided then the peer's kind is updated.
    /// New peers without an explicit kind inherit trust registered for their ID.
    pub(crate) fn add_peer_kind(
        &mut self,
        peer_id: PeerId,
        kind: Option<PeerKind>,
        addr: PeerAddr,
        fork_id: Option<ForkId>,
    ) {
        let ip_addr = addr.tcp().ip();

        // Check if the IP is in the allowed ranges (netrestrict)
        if !self.ip_filter.is_allowed(&ip_addr) {
            trace!(target: "net", ?peer_id, ?ip_addr, "Skipping peer from IP not in allowed ranges");
            return
        }

        if self.ban_list.is_banned(&peer_id, &ip_addr) {
            return
        }

        let mut reset_dial_failures = false;
        match self.peers.entry(peer_id) {
            Entry::Occupied(mut entry) => {
                let peer = entry.get_mut();
                reset_dial_failures = peer.addr.tcp() != addr.tcp() ||
                    kind.is_some_and(|kind| kind.is_trusted() || kind.is_static());
                // Records without a fork ID, e.g. from discv4, keep the one already known.
                if let Some(fork_id) = fork_id {
                    peer.fork_id = Some(Box::new(fork_id));
                }
                peer.addr = addr;

                if let Some(kind) = kind {
                    peer.kind = kind;
                }

                if peer.state.is_incoming() {
                    // now that we have an actual discovered address, for that peer and not just the
                    // ip of the incoming connection, we don't need to remove the peer after
                    // disconnecting, See `on_incoming_session_established`
                    peer.remove_after_disconnect = false;
                }
            }
            Entry::Vacant(entry) => {
                trace!(target: "net::peers", ?peer_id, addr=?addr.tcp(), "discovered new node");
                let kind = kind.unwrap_or_else(|| {
                    if self.trusted_peer_ids.contains(&peer_id) {
                        PeerKind::Trusted
                    } else {
                        PeerKind::Basic
                    }
                });
                let mut peer = Peer::with_kind(addr, kind);
                peer.fork_id = fork_id.map(Box::new);
                entry.insert(peer);
                self.queued_actions.push_back(PeerAction::PeerAdded(peer_id));
            }
        }

        if kind.is_some_and(|kind| kind.is_trusted()) {
            // also track the peer in the peer id set
            self.trusted_peer_ids.insert(peer_id);
        }

        if reset_dial_failures {
            self.reset_unauthenticated_dial_failures(peer_id);
        }
    }

    /// Called for a peer that was explicitly requested, e.g. via `admin_addPeer`.
    ///
    /// Same as [`Self::add_peer_kind`], but the peer is dialed right away if there's an outbound
    /// slot instead of on the next refill tick like discovered peers.
    pub(crate) fn add_requested_peer(
        &mut self,
        peer_id: PeerId,
        kind: Option<PeerKind>,
        addr: PeerAddr,
    ) {
        self.add_peer_kind(peer_id, kind, addr, None);
        self.fill_outbound_slots();
    }

    /// Removes the tracked node from the set.
    pub(crate) fn remove_peer(&mut self, peer_id: PeerId) {
        let Entry::Occupied(mut entry) = self.peers.entry(peer_id) else { return };
        if entry.get().is_trusted() {
            return
        }
        if matches!(
            entry.get().state,
            PeerConnectionState::DisconnectingIn | PeerConnectionState::DisconnectingOut
        ) {
            // a previous removal already queued the disconnect and `PeerRemoved`, the entry must
            // stay so the session close handler can release its slot
            entry.get_mut().remove_after_disconnect = true;
            return
        }
        let mut peer = entry.remove();

        trace!(target: "net::peers", ?peer_id, "remove discovered node");
        self.queued_actions.push_back(PeerAction::PeerRemoved(peer_id));

        if peer.state.is_connected() {
            trace!(target: "net::peers", ?peer_id, "disconnecting on remove from discovery");
            // we terminate the active session here, but only remove the peer after the session
            // was disconnected, this prevents the case where the session is scheduled for
            // disconnect but the node is immediately rediscovered, See also
            // [`Self::on_disconnected()`]
            peer.remove_after_disconnect = true;
            peer.state.disconnect();
            self.peers.insert(peer_id, peer);
            self.queued_actions.push_back(PeerAction::Disconnect {
                peer_id,
                reason: Some(DisconnectReason::DisconnectRequested),
            })
        }
    }

    // Drops the peer's entry. Its connection slot must have been released before.
    fn forget_peer(&mut self, peer_id: PeerId) {
        self.peers.remove(&peer_id);
        self.queued_actions.push_back(PeerAction::PeerRemoved(peer_id));
    }

    /// Bans the peer indefinitely and removes it from the peer set.
    ///
    /// This follows [`Self::remove_peer`] and does not override trusted status. Remove trusted
    /// peers from the trusted set before banning them.
    pub(crate) fn ban_peer_by_admin(&mut self, peer_id: PeerId) {
        if self.trusted_peer_ids.contains(&peer_id) ||
            self.peers.get(&peer_id).is_some_and(Peer::is_trusted)
        {
            return
        }

        self.remove_peer(peer_id);
        self.ban_list.ban_peer(peer_id);
    }

    /// Removes the peer from the ban list and resets its reputation.
    pub(crate) fn unban_peer_by_admin(&mut self, peer_id: PeerId) {
        self.ban_list.unban_peer(&peer_id);
        if let Some(peer) = self.peers.get_mut(&peer_id) &&
            peer.is_banned()
        {
            peer.unban();
            self.queued_actions.push_back(PeerAction::UnBanPeer { peer_id });
        }
    }

    /// Connect to the given peer. NOTE: if the maximum number of outbound sessions is reached,
    /// this won't do anything. See `reth_network::SessionManager::dial_outbound`.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn add_and_connect(
        &mut self,
        peer_id: PeerId,
        addr: PeerAddr,
        fork_id: Option<ForkId>,
    ) {
        self.add_and_connect_kind(peer_id, PeerKind::Basic, addr, fork_id)
    }

    /// Connects a peer and its address with the given kind.
    ///
    /// Note: This is invoked on demand via an external command received by the manager
    pub(crate) fn add_and_connect_kind(
        &mut self,
        peer_id: PeerId,
        kind: PeerKind,
        addr: PeerAddr,
        fork_id: Option<ForkId>,
    ) {
        let ip_addr = addr.tcp().ip();

        // Check if the IP is in the allowed ranges (netrestrict)
        if !self.ip_filter.is_allowed(&ip_addr) {
            trace!(target: "net", ?peer_id, ?ip_addr, "Skipping outbound connection to IP not in allowed ranges");
            return
        }

        if self.ban_list.is_banned(&peer_id, &ip_addr) {
            return
        }

        match self.peers.entry(peer_id) {
            Entry::Occupied(mut entry) => {
                let peer = entry.get_mut();
                peer.kind = kind;
                peer.fork_id = fork_id.map(Box::new);
                peer.addr = addr;
                // the given address is a listening endpoint, so the peer is kept unless it is
                // already being disconnected by `Self::remove_peer`
                if !matches!(
                    peer.state,
                    PeerConnectionState::DisconnectingIn | PeerConnectionState::DisconnectingOut
                ) {
                    peer.remove_after_disconnect = false;
                }

                if peer.state.is_idle() {
                    // Try connecting again.
                    peer.state = PeerConnectionState::PendingOut;
                    self.connection_info.inc_pending_out();
                    self.queued_actions
                        .push_back(PeerAction::Connect { peer_id, remote_addr: addr.tcp() });
                }
            }
            Entry::Vacant(entry) => {
                trace!(target: "net::peers", ?peer_id, addr=?addr.tcp(), "connects new node");
                let mut peer = Peer::with_kind(addr, kind);
                peer.state = PeerConnectionState::PendingOut;
                peer.fork_id = fork_id.map(Box::new);
                entry.insert(peer);
                self.connection_info.inc_pending_out();
                self.queued_actions
                    .push_back(PeerAction::Connect { peer_id, remote_addr: addr.tcp() });
            }
        }

        if kind.is_trusted() {
            self.trusted_peer_ids.insert(peer_id);
        }
    }

    /// Removes the tracked node from the trusted set.
    pub(crate) fn remove_peer_from_trusted_set(&mut self, peer_id: PeerId) {
        self.trusted_peers_resolver.remove(peer_id);
        self.trusted_peer_ids.remove(&peer_id);
        if let Some(peer) = self.peers.get_mut(&peer_id) &&
            peer.is_trusted()
        {
            peer.kind = PeerKind::Basic;
        }
    }

    /// Returns the best idle peer to connect to.
    ///
    /// Peers that are `trusted` or `static`, see [`PeerKind`], are prioritized as long as they're
    /// not currently marked as banned or backed off.
    ///
    /// Among remaining peers, the one with the highest reputation is selected. When reputation is
    /// equal, a peer with a discovered `fork_id` is preferred since it indicates a compatible fork.
    ///
    /// If `trusted_nodes_only` is enabled, see [`PeersConfig`], then this will only consider
    /// `trusted` peers, including registered trusted IDs whose addresses were discovered before
    /// hostname resolution. The same restriction applies when `trusted_only` is set.
    ///
    /// Returns `None` if no peer is available.
    fn best_unconnected(&mut self, trusted_only: bool) -> Option<(PeerId, &mut Peer)> {
        let mut unconnected = self.peers.iter_mut().filter(|(peer_id, peer)| {
            !peer.is_backed_off() &&
                !peer.is_banned() &&
                peer.state.is_unconnected() &&
                (!(self.trusted_nodes_only || trusted_only) ||
                    peer.is_trusted() ||
                    self.trusted_peer_ids.contains(*peer_id))
        });

        #[cfg(all(feature = "fuzz", dst))]
        let mut unconnected = {
            // Resolve otherwise equal candidates independently of randomized map iteration.
            let mut candidates = unconnected.by_ref().collect::<Vec<_>>();
            candidates.sort_unstable_by_key(|(peer_id, _)| **peer_id);
            candidates.into_iter()
        };

        // keep track of the best peer, if there's one
        let mut best_peer = unconnected.next()?;

        if best_peer.1.is_trusted() ||
            best_peer.1.is_static() ||
            self.trusted_peer_ids.contains(best_peer.0)
        {
            return Some((*best_peer.0, best_peer.1))
        }

        for maybe_better in unconnected {
            // if the peer is trusted or static, return it immediately
            if maybe_better.1.is_trusted() ||
                maybe_better.1.is_static() ||
                self.trusted_peer_ids.contains(maybe_better.0)
            {
                return Some((*maybe_better.0, maybe_better.1))
            }

            // prefer higher reputation, break ties by fork_id presence
            match maybe_better.1.reputation.cmp(&best_peer.1.reputation) {
                std::cmp::Ordering::Greater => best_peer = maybe_better,
                std::cmp::Ordering::Equal
                    if maybe_better.1.fork_id.is_some() && best_peer.1.fork_id.is_none() =>
                {
                    best_peer = maybe_better
                }
                _ => {}
            }
        }
        Some((*best_peer.0, best_peer.1))
    }

    /// Disconnects one eligible peer (inbound or outbound) to open a slot for new nodes,
    /// mirroring Geth's peer dropper logic:
    /// <https://github.com/ethereum/go-ethereum/blob/c5c75977ab55e4d7ea6147cc0e221b588e5e3754/eth/dropper.go#L106-L138>
    ///
    /// A peer is eligible when its pool (inbound or outbound) is at capacity, the peer is not
    /// trusted or static, and it has been connected for at least [`PEER_ROTATION_MIN_UPTIME`].
    fn try_rotate_peer(&mut self) {
        let outbound_at_capacity = self.connection_info.is_outbound_at_capacity();
        let inbound_at_capacity = self.connection_info.is_inbound_at_capacity();

        if !outbound_at_capacity && !inbound_at_capacity {
            return
        }

        let now = reth_concurrency::sync::time::Instant::now();

        let candidates = self
            .peers
            .iter()
            .filter_map(|(peer_id, peer)| {
                let eligible = match peer.state {
                    PeerConnectionState::Out => outbound_at_capacity,
                    PeerConnectionState::In => inbound_at_capacity,
                    _ => false,
                };
                (eligible &&
                    !peer.is_trusted() &&
                    !peer.is_static() &&
                    !self.trusted_peer_ids.contains(peer_id) &&
                    peer.connected_for_at_least(now, PEER_ROTATION_MIN_UPTIME))
                .then_some(*peer_id)
            })
            .collect::<Vec<_>>();

        if candidates.is_empty() {
            return
        }
        #[cfg(all(feature = "fuzz", dst))]
        let candidates = {
            // A seeded index must not depend on the map's randomized iteration order.
            let mut candidates = candidates;
            candidates.sort_unstable();
            candidates
        };
        let peer_id = candidates[crate::rng().random_range(0..candidates.len())];

        trace!(target: "net::peers", ?peer_id, "rotating peer to open slot for new nodes");

        self.queued_actions.push_back(PeerAction::Disconnect {
            peer_id,
            reason: Some(DisconnectReason::UselessPeer),
        });
    }

    /// If there's capacity for new outbound connections, this will queue new
    /// [`PeerAction::Connect`] actions.
    ///
    /// New connections are only initiated, if slots are available and appropriate peers are
    /// available.
    fn fill_outbound_slots(&mut self) {
        self.tick();

        if !self.net_connection_state.is_active() {
            // nothing to fill
            return
        }

        // as long as there are slots available fill them with the best peers
        while self.connection_info.has_out_dial_capacity() {
            // Trusted peers are dialed even when all outbound slots are taken, so discovered
            // peers can never crowd them out; only the concurrent dial limit applies to them.
            let has_out_capacity = self.connection_info.has_out_capacity();
            let action = {
                let Some((peer_id, peer)) = self.best_unconnected(!has_out_capacity) else { break };

                trace!(target: "net::peers", ?peer_id, addr=?peer.addr, "schedule outbound connection");

                peer.state = PeerConnectionState::PendingOut;
                PeerAction::Connect { peer_id, remote_addr: peer.addr.tcp() }
            };

            self.connection_info.inc_pending_out();

            self.queued_actions.push_back(action);
        }
    }

    fn on_resolved_peer(&mut self, peer_id: PeerId, new_record: NodeRecord) {
        if !self.trusted_peer_ids.contains(&peer_id) {
            trace!(target: "net::peers", ?peer_id, "Ignoring resolved trusted peer after removal");
            return
        }

        if !self.ip_filter.is_allowed(&new_record.address) {
            trace!(target: "net::peers", ?peer_id, address=?new_record.address, "Ignoring resolved trusted peer address not in allowed ranges");
            return
        }

        let new_addr = PeerAddr::new_with_ports(
            new_record.address,
            new_record.tcp_port,
            Some(new_record.udp_port),
        );

        if let Some(peer) = self.peers.get_mut(&peer_id) {
            // The peer may have been added as basic by discovery or an inbound session before the
            // first successful resolution.
            peer.kind = PeerKind::Trusted;
            if peer.state.is_incoming() {
                // the resolved address replaces the inbound one, see `add_peer_kind`
                peer.remove_after_disconnect = false;
            }
            if peer.addr != new_addr {
                peer.addr = new_addr;
                trace!(target: "net::peers", ?peer_id, addr=?peer.addr, "Updated resolved trusted peer address");
            }
        } else {
            trace!(target: "net::peers", ?peer_id, ?new_addr, "Adding trusted peer after first successful resolution");
            self.add_peer_kind(peer_id, Some(PeerKind::Trusted), new_addr, None);
        }
    }

    /// Keeps track of network state changes.
    pub const fn on_network_state_change(&mut self, state: NetworkConnectionState) {
        self.net_connection_state = state;
    }

    /// Returns the current network connection state.
    pub const fn connection_state(&self) -> &NetworkConnectionState {
        &self.net_connection_state
    }

    /// Sets `net_connection_state` to `ShuttingDown`.
    pub const fn on_shutdown(&mut self) {
        self.net_connection_state = NetworkConnectionState::ShuttingDown;
    }

    /// Returns how long a peer or ip is banned for.
    pub(crate) const fn ban_duration(&self) -> Duration {
        self.ban_duration
    }

    /// Advances the state.
    ///
    /// Event hooks invoked externally may trigger a new [`PeerAction`] that are buffered until
    /// [`PeersManager`] is polled.
    pub fn poll(&mut self, cx: &mut Context<'_>) -> Poll<PeerAction> {
        loop {
            // drain buffered actions
            if let Some(action) = self.queued_actions.pop_front() {
                return Poll::Ready(action)
            }

            while let Poll::Ready(Some(cmd)) = self.handle_rx.poll_next_unpin(cx) {
                match cmd {
                    PeerCommand::Add(peer_id, addr) => {
                        self.add_requested_peer(peer_id, None, PeerAddr::from_tcp(addr));
                    }
                    PeerCommand::Remove(peer) => self.remove_peer(peer),
                    PeerCommand::ReputationChange(peer_id, rep) => {
                        self.apply_reputation_change(&peer_id, rep)
                    }
                    PeerCommand::GetPeer(peer, tx) => {
                        let _ = tx.send(self.peers.get(&peer).cloned());
                    }
                    PeerCommand::GetPeers(tx) => {
                        let _ = tx.send(self.iter_peers().collect());
                    }
                }
            }

            if self.release_interval.poll_tick(cx).is_ready() {
                let now = reth_concurrency::sync::time::Instant::now();
                let (_, unbanned_peers) = self.ban_list.evict(now);

                #[cfg(all(feature = "fuzz", dst))]
                let unbanned_peers = {
                    // Release actions must not inherit randomized ban-list iteration order.
                    let mut peers = unbanned_peers;
                    peers.sort_unstable();
                    peers
                };

                for peer_id in unbanned_peers {
                    if let Some(peer) = self.peers.get_mut(&peer_id) {
                        peer.unban();
                        self.queued_actions.push_back(PeerAction::UnBanPeer { peer_id });
                    }
                }

                // clear the backoff list of expired backoffs, and mark the relevant peers as
                // ready to be dialed
                self.backed_off_peers.retain(|peer_id, until| {
                    if now > *until {
                        if let Some(peer) = self.peers.get_mut(peer_id) {
                            peer.backed_off = false;
                        }
                        return false
                    }
                    true
                })
            }

            while self.refill_slots_interval.poll_tick(cx).is_ready() {
                self.fill_outbound_slots();
            }

            if let Poll::Ready((peer_id, new_record)) = self.trusted_peers_resolver.poll(cx) {
                self.on_resolved_peer(peer_id, new_record);
            }

            // Poll the jittered rotation timer and rotate one eligible peer when ready.
            let rotation_ready = self
                .peer_rotation_sleep
                .as_mut()
                .is_some_and(|sleep| sleep.as_mut().poll(cx).is_ready());
            if rotation_ready {
                self.try_rotate_peer();
                if let Some((mean, sleep)) =
                    self.peer_rotation_mean.zip(self.peer_rotation_sleep.as_mut())
                {
                    sleep.as_mut().reset(time::Instant::now() + jitter_rotation_interval(mean));
                }
            }

            if self.queued_actions.is_empty() {
                return Poll::Pending
            }
        }
    }
}

impl Default for PeersManager {
    fn default() -> Self {
        Self::new(Default::default())
    }
}

/// Tracks stats about connected nodes
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConnectionInfo {
    /// Counter for currently occupied slots for active outbound connections.
    num_outbound: usize,
    /// Counter for pending outbound connections.
    num_pending_out: usize,
    /// Counter for currently occupied slots for active inbound connections.
    num_inbound: usize,
    /// Counter for pending inbound connections.
    num_pending_in: usize,
    /// Restrictions on number of connections.
    config: ConnectionsConfig,
}

// === impl ConnectionInfo ===

impl ConnectionInfo {
    /// Returns a new [`ConnectionInfo`] with the given config.
    const fn new(config: ConnectionsConfig) -> Self {
        Self { config, num_outbound: 0, num_pending_out: 0, num_inbound: 0, num_pending_in: 0 }
    }

    ///  Returns `true` if there's still capacity to perform an outgoing connection.
    const fn has_out_capacity(&self) -> bool {
        self.has_out_dial_capacity() &&
            self.num_pending_out < self.config.max_outbound.saturating_sub(self.num_outbound)
    }

    /// Returns `true` if all active outbound slots are occupied (ignoring pending dials).
    const fn is_outbound_at_capacity(&self) -> bool {
        self.num_outbound >= self.config.max_outbound
    }

    /// Returns `true` if all active inbound slots are occupied.
    const fn is_inbound_at_capacity(&self) -> bool {
        self.num_inbound >= self.config.max_inbound
    }

    ///  Returns `true` if there's still capacity to accept a new incoming connection.
    const fn has_in_capacity(&self) -> bool {
        self.num_inbound < self.config.max_inbound
    }

    /// Returns `true` if we can handle an additional incoming pending connection.
    const fn has_in_pending_capacity(&self) -> bool {
        self.num_pending_in < self.config.max_inbound
    }

    /// Returns `true` if another outgoing dial can be started without exceeding the concurrent
    /// dial limit.
    const fn has_out_dial_capacity(&self) -> bool {
        self.num_pending_out < self.config.max_concurrent_outbound_dials
    }

    const fn decr_state(&mut self, state: PeerConnectionState) {
        match state {
            PeerConnectionState::Idle => {}
            PeerConnectionState::DisconnectingIn | PeerConnectionState::In => self.decr_in(),
            PeerConnectionState::DisconnectingOut | PeerConnectionState::Out => self.decr_out(),
            PeerConnectionState::PendingOut => self.decr_pending_out(),
        }
    }

    // Frees the slot held by the peer's connection, if any, and marks the peer as idle.
    const fn release(&mut self, peer: &mut Peer) {
        self.decr_state(peer.state);
        peer.state = PeerConnectionState::Idle;
        peer.mark_disconnected();
    }

    const fn decr_out(&mut self) {
        self.num_outbound -= 1;
    }

    const fn inc_out(&mut self) {
        self.num_outbound += 1;
    }

    const fn inc_pending_out(&mut self) {
        self.num_pending_out += 1;
    }

    const fn inc_in(&mut self) {
        self.num_inbound += 1;
    }

    const fn inc_pending_in(&mut self) {
        self.num_pending_in += 1;
    }

    const fn decr_in(&mut self) {
        self.num_inbound -= 1;
    }

    const fn decr_pending_out(&mut self) {
        self.num_pending_out -= 1;
    }

    const fn decr_pending_in(&mut self) {
        self.num_pending_in -= 1;
    }
}

/// Actions the peer manager can trigger.
#[derive(Debug)]
pub enum PeerAction {
    /// Start a new connection to a peer.
    Connect {
        /// The peer to connect to.
        peer_id: PeerId,
        /// Where to reach the node
        remote_addr: SocketAddr,
    },
    /// Disconnect an existing connection.
    Disconnect {
        /// The peer ID of the established connection.
        peer_id: PeerId,
        /// An optional reason for the disconnect.
        reason: Option<DisconnectReason>,
    },
    /// Disconnect an existing incoming connection, because the peers reputation is below the
    /// banned threshold or is on the [`BanList`]
    DisconnectBannedIncoming {
        /// The peer ID of the established connection.
        peer_id: PeerId,
    },
    /// Disconnect an untrusted incoming connection when trust-node-only is enabled.
    DisconnectUntrustedIncoming {
        /// The peer ID.
        peer_id: PeerId,
    },
    /// Ban the peer in discovery.
    DiscoveryBanPeerId {
        /// The peer ID.
        peer_id: PeerId,
        /// The IP address.
        ip_addr: IpAddr,
    },
    /// Ban the IP in discovery.
    DiscoveryBanIp {
        /// The IP address.
        ip_addr: IpAddr,
    },
    /// Ban the peer temporarily
    BanPeer {
        /// The peer ID.
        peer_id: PeerId,
    },
    /// Unban the peer temporarily
    UnBanPeer {
        /// The peer ID.
        peer_id: PeerId,
    },
    /// Emit peerAdded event
    PeerAdded(PeerId),
    /// Emit peerRemoved event
    PeerRemoved(PeerId),
    /// Apply the last discovered address of a basic peer again, after a dial didn't reach it.
    RetryDiscovered(PeerId),
}

/// Error thrown when an incoming connection is rejected right away
#[derive(Debug, Error, PartialEq, Eq)]
pub enum InboundConnectionError {
    /// The remote's ip address is banned
    IpBanned,
    /// No capacity for new inbound connections
    ExceedsCapacity,
}

impl Display for InboundConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

/// The reason a peer was backed off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackoffReason {
    /// The remote peer responded with `TooManyPeers` (0x04).
    TooManyPeers,
    /// The session was gracefully closed and we're backing off briefly.
    GracefulClose,
    /// A connection or protocol-level error occurred.
    ConnectionError,
}

impl BackoffReason {
    /// Derives the backoff reason from an optional [`DisconnectReason`].
    pub const fn from_disconnect(reason: Option<DisconnectReason>) -> Self {
        match reason {
            Some(DisconnectReason::TooManyPeers) => Self::TooManyPeers,
            _ => Self::ConnectionError,
        }
    }
}

/// Returns a random duration uniformly distributed in `[mean * 3/5, mean * 7/5]`.
///
/// With the default 5-minute mean this gives `[3 min, 7 min]`, matching Geth's peer dropper:
/// <https://github.com/ethereum/go-ethereum/blob/c5c75977ab55e4d7ea6147cc0e221b588e5e3754/eth/dropper.go#L32-L36>
fn jitter_rotation_interval(mean: Duration) -> Duration {
    let min_nanos = (mean * 3 / 5).as_nanos() as u64;
    let max_nanos = (mean * 7 / 5).as_nanos() as u64;
    Duration::from_nanos(crate::rng().random_range(min_nanos..=max_nanos))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B512;
    use reth_ecies::ECIESErrorImpl;
    use reth_eth_wire::{
        errors::{EthHandshakeError, EthStreamError, P2PHandshakeError, P2PStreamError},
        DisconnectReason,
    };
    use reth_ethereum_forks::{ForkHash, ForkId};
    use reth_net_banlist::BanList;
    use reth_network_api::Direction;
    use reth_network_peers::{NodeRecord, PeerId, TrustedPeer};
    use reth_network_types::{
        peers::reputation::{BANNED_REPUTATION, DEFAULT_REPUTATION},
        BackoffKind, Peer, PeerKind, ReputationChangeKind,
    };
    use std::{
        future::{poll_fn, Future},
        io,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        pin::Pin,
        task::{Context, Poll, Waker},
        time::Duration,
    };
    use url::Host;

    use crate::{
        error::SessionError,
        peers::{
            ConnectionInfo, InboundConnectionError, PeerAction, PeerAddr, PeerBackoffDurations,
            PeerConnectionState, MAX_INCOMING_IP_THROTTLE_ENTRIES,
        },
        session::PendingSessionHandshakeError,
        PeersConfig,
    };
    use reth_net_banlist::IpFilter;

    struct PeerActionFuture<'a> {
        peers: &'a mut PeersManager,
    }

    impl Future for PeerActionFuture<'_> {
        type Output = PeerAction;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.get_mut().peers.poll(cx)
        }
    }

    macro_rules! event {
        ($peers:expr) => {
            PeerActionFuture { peers: &mut $peers }.await
        };
    }

    fn set_connected_at(
        peers: &mut PeersManager,
        peer_id: PeerId,
        connected_at: reth_concurrency::sync::time::Instant,
    ) {
        peers.peers.get_mut(&peer_id).expect("peer exists").connected_at = Some(connected_at);
    }

    /// Polls the manager once without waiting for an action.
    fn poll_now(peers: &mut PeersManager) -> Poll<PeerAction> {
        peers.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[reth_concurrency::test]
    async fn test_insert() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        let (record, _) = peers.peer_by_id(peer).unwrap();
        assert_eq!(record.tcp_addr(), socket_addr);
        assert_eq!(record.udp_addr(), socket_addr);
    }

    #[reth_concurrency::test]
    async fn test_insert_udp() {
        let peer = PeerId::random();
        let tcp_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let udp_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::new(tcp_addr, Some(udp_addr)), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, tcp_addr);
            }
            _ => unreachable!(),
        }

        let (record, _) = peers.peer_by_id(peer).unwrap();
        assert_eq!(record.tcp_addr(), tcp_addr);
        assert_eq!(record.udp_addr(), udp_addr);
    }

    #[reth_concurrency::test]
    async fn test_ban() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.ban_peer(peer);
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::BanPeer { peer_id } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_unban() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.ban_peer(peer);
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::BanPeer { peer_id } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        peers.unban_peer(peer);

        match event!(peers) {
            PeerAction::UnBanPeer { peer_id } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_admin_ban_removes_peer_and_bans_indefinitely() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.peers.insert(peer, Peer::new(PeerAddr::from_tcp(socket_addr)));

        peers.ban_peer_by_admin(peer);

        assert!(peers.ban_list.is_banned_peer(&peer));
        assert!(peers.peer_by_id(peer).is_none());

        match peers.queued_actions.pop_front() {
            Some(PeerAction::PeerRemoved(peer_id)) => assert_eq!(peer_id, peer),
            other => panic!("unexpected action: {other:?}"),
        }

        let (_, unbanned_peers) = peers
            .ban_list
            .evict(reth_concurrency::sync::time::Instant::now() + Duration::from_secs(1));
        assert!(unbanned_peers.is_empty());
    }

    #[reth_concurrency::test]
    async fn test_admin_ban_does_not_override_trusted_peer() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.peers.insert(peer, Peer::trusted(PeerAddr::from_tcp(socket_addr)));

        peers.ban_peer_by_admin(peer);

        assert!(!peers.ban_list.is_banned_peer(&peer));
        assert!(peers.peer_by_id(peer).is_some());
        assert!(peers.queued_actions.is_empty());
    }

    #[reth_concurrency::test]
    async fn test_admin_unban_resets_reputation() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        let mut peer_info = Peer::new(PeerAddr::from_tcp(socket_addr));
        peer_info.reputation = i32::MIN;
        peers.peers.insert(peer, peer_info);
        peers.ban_list.ban_peer(peer);
        assert!(peers.peers.get(&peer).is_some_and(Peer::is_banned));

        peers.unban_peer_by_admin(peer);

        assert!(!peers.ban_list.is_banned_peer(&peer));
        assert!(!peers.peers.get(&peer).is_some_and(Peer::is_banned));
        assert!(matches!(
            peers.queued_actions.pop_front(),
            Some(PeerAction::UnBanPeer { peer_id }) if peer_id == peer
        ));
    }

    #[reth_concurrency::test]
    async fn test_backoff_on_busy() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);

        let mut peers = PeersManager::new(PeersConfig::test());
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        peers.on_active_session_dropped(
            &socket_addr,
            &peer,
            &EthStreamError::P2PStreamError(P2PStreamError::Disconnected(
                DisconnectReason::TooManyPeers,
            )),
        );

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        assert!(peers.backed_off_peers.contains_key(&peer));
        assert!(peers.peers.get(&peer).unwrap().is_backed_off());

        time::sleep(peers.backoff_durations.low).await;

        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        assert!(!peers.backed_off_peers.contains_key(&peer));
        assert!(!peers.peers.get(&peer).unwrap().is_backed_off());
    }

    #[reth_concurrency::test]
    async fn test_backoff_on_no_response() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);

        let backoff_durations = PeerBackoffDurations::test();
        let config = PeersConfig { backoff_durations, ..PeersConfig::test() };
        let mut peers = PeersManager::new(config);
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        peers.on_outgoing_pending_session_dropped(
            &socket_addr,
            &peer,
            &PendingSessionHandshakeError::Eth(EthStreamError::EthHandshakeError(
                EthHandshakeError::NoResponse,
            )),
        );

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        assert!(peers.backed_off_peers.contains_key(&peer));
        assert!(peers.peers.get(&peer).unwrap().is_backed_off());

        time::sleep(backoff_durations.high).await;

        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        assert!(!peers.backed_off_peers.contains_key(&peer));
        assert!(!peers.peers.get(&peer).unwrap().is_backed_off());
    }

    #[reth_concurrency::test]
    async fn test_low_backoff() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let config = PeersConfig::test();
        let mut peers = PeersManager::new(config);
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);
        let peer_struct = peers.peers.get_mut(&peer).unwrap();

        let backoff_timestamp = peers
            .backoff_durations
            .backoff_until(BackoffKind::Low, peer_struct.severe_backoff_counter);

        let expected = reth_concurrency::sync::time::Instant::now() + peers.backoff_durations.low;
        assert!(backoff_timestamp <= expected);
    }

    #[reth_concurrency::test]
    async fn test_multiple_backoff_calculations() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let config = PeersConfig::default();
        let mut peers = PeersManager::new(config);
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);
        let peer_struct = peers.peers.get_mut(&peer).unwrap();

        // Simulate a peer that was already backed off once
        peer_struct.severe_backoff_counter = 1;

        let now = reth_concurrency::sync::time::Instant::now();

        // Simulate the increment that happens in on_connection_failure
        peer_struct.severe_backoff_counter += 1;
        // Get official backoff time
        let backoff_time = peers
            .backoff_durations
            .backoff_until(BackoffKind::High, peer_struct.severe_backoff_counter);

        // Duration of the backoff should be 2 * 15 minutes = 30 minutes
        let backoff_duration = std::time::Duration::new(30 * 60, 0);

        // We can't use assert_eq! since there is a very small diff in the nano secs
        // Usually it is 1800s != 1799.9999996s
        assert!(backoff_time.duration_since(now) > backoff_duration);
    }

    #[reth_concurrency::test]
    async fn test_ban_on_active_drop() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        peers.on_active_session_dropped(
            &socket_addr,
            &peer,
            &EthStreamError::P2PStreamError(P2PStreamError::Disconnected(
                DisconnectReason::ProtocolBreach,
            )),
        );

        match event!(peers) {
            PeerAction::PeerRemoved(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::BanPeer { peer_id } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        assert!(!peers.peers.contains_key(&peer));
    }

    #[reth_concurrency::test]
    async fn test_remove_on_max_backoff_count() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let config = PeersConfig::test();
        let mut peers = PeersManager::new(config.clone());
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);
        let peer_struct = peers.peers.get_mut(&peer).unwrap();

        // Simulate a peer that was already backed off once
        peer_struct.severe_backoff_counter = config.max_backoff_count;

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        peers.on_outgoing_connection_failure(
            &socket_addr,
            &peer,
            &io::Error::new(io::ErrorKind::ConnectionRefused, "peer unreachable"),
        );

        match event!(peers) {
            PeerAction::PeerRemoved(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        assert!(!peers.peers.contains_key(&peer));
    }

    #[reth_concurrency::test]
    async fn test_only_unreachable_basic_peer_retries_discovered_address() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        for (kind, was_reached, is_temporary, expected) in [
            (PeerKind::Basic, false, false, true),
            (PeerKind::Basic, true, false, false),
            (PeerKind::Basic, false, true, false),
            (PeerKind::Static, false, false, false),
            (PeerKind::Trusted, false, false, false),
        ] {
            let mut peers = PeersManager::default();
            let peer_id = PeerId::random();
            peers.add_and_connect_kind(peer_id, kind, PeerAddr::from_tcp(addr), None);
            let peer = peers.peers.get_mut(&peer_id).unwrap();
            peer.severe_backoff_counter = 1;
            peer.remove_after_disconnect = is_temporary;

            if was_reached {
                let err = PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
                    P2PStreamError::HandshakeError(P2PHandshakeError::Disconnected(
                        DisconnectReason::TooManyPeers,
                    )),
                ));
                peers.on_outgoing_pending_session_dropped(&addr, &peer_id, &err);
            } else {
                let err = io::Error::from(io::ErrorKind::ConnectionRefused);
                peers.on_outgoing_connection_failure(&addr, &peer_id, &err);
            }
            let retried = peers
                .queued_actions
                .iter()
                .any(|action| matches!(action, PeerAction::RetryDiscovered(_)));
            assert_eq!(retried, expected, "{kind:?} {was_reached} {is_temporary}");
        }
    }

    #[reth_concurrency::test]
    async fn test_remove_disconnecting_peer_on_active_drop() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_and_connect(peer, PeerAddr::from_tcp(socket_addr), None);
        peers.on_active_outgoing_established(peer);

        peers.remove_peer(peer);
        assert_eq!(peers.peers.get(&peer).unwrap().state, PeerConnectionState::DisconnectingOut);

        peers.on_active_session_dropped(
            &socket_addr,
            &peer,
            &EthStreamError::P2PStreamError(P2PStreamError::Disconnected(
                DisconnectReason::TooManyPeers,
            )),
        );

        assert!(!peers.peers.contains_key(&peer));
        assert_eq!(peers.connection_info.num_outbound, 0);
    }

    #[reth_concurrency::test]
    async fn test_keep_banned_static_peer_on_active_drop() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_and_connect_kind(peer, PeerKind::Static, PeerAddr::from_tcp(socket_addr), None);
        peers.on_active_outgoing_established(peer);

        peers.peers.get_mut(&peer).unwrap().reputation = BANNED_REPUTATION;
        peers.apply_reputation_change(&peer, ReputationChangeKind::BadMessage);
        assert_eq!(peers.peers.get(&peer).unwrap().state, PeerConnectionState::DisconnectingOut);

        peers.on_active_session_dropped(
            &socket_addr,
            &peer,
            &EthStreamError::P2PStreamError(P2PStreamError::Disconnected(
                DisconnectReason::TooManyPeers,
            )),
        );

        assert_eq!(peers.peers.get(&peer).unwrap().state, PeerConnectionState::Idle);
        assert_eq!(peers.connection_info.num_outbound, 0);
    }

    #[reth_concurrency::test]
    async fn test_static_and_trusted_peer_error_drop_keeps_reputation() {
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        for kind in [PeerKind::Static, PeerKind::Trusted] {
            let peer = PeerId::random();
            let mut peers = PeersManager::default();
            peers.add_and_connect_kind(peer, kind, PeerAddr::from_tcp(socket_addr), None);
            peers.on_active_outgoing_established(peer);
            let reputation = BANNED_REPUTATION + 1;
            peers.peers.get_mut(&peer).unwrap().reputation = reputation;

            peers.on_active_session_dropped(
                &socket_addr,
                &peer,
                &EthStreamError::InvalidMessage(reth_eth_wire::message::MessageError::Invalid(
                    reth_eth_wire::EthVersion::Eth68,
                    reth_eth_wire::EthMessageID::Status,
                )),
            );

            let p = peers.peers.get(&peer).unwrap();
            assert_eq!(p.reputation, reputation);
            assert!(p.is_backed_off());
            assert!(!peers.ban_list.is_banned_peer(&peer));
        }
    }

    #[reth_concurrency::test]
    async fn test_static_peer_fatal_drop() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_and_connect_kind(peer, PeerKind::Static, PeerAddr::from_tcp(socket_addr), None);
        peers.on_active_outgoing_established(peer);

        // It is banned and backed off but kept in the peer set.
        let fatal =
            EthStreamError::P2PStreamError(P2PStreamError::UnknownSubprotocolMessageId(0x80));
        peers.on_active_session_dropped(&socket_addr, &peer, &fatal);
        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::Idle);
        assert!(p.is_backed_off());
        assert!(peers.ban_list.is_banned_peer(&peer));
        assert_eq!(peers.connection_info.num_outbound, 0);

        // Once removed, it isn't kept when its session ends on a fatal error.
        peers.on_active_outgoing_established(peer);
        peers.remove_peer(peer);
        assert!(peers.peers.contains_key(&peer));
        peers.on_active_session_dropped(&socket_addr, &peer, &fatal);
        assert!(!peers.peers.contains_key(&peer));
    }

    #[reth_concurrency::test]
    async fn test_static_peer_failed_handshakes_stop_dials() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::new(PeersConfig::test());
        peers.add_peer_kind(peer, Some(PeerKind::Static), PeerAddr::from_tcp(socket_addr), None);
        assert!(matches!(event!(peers), PeerAction::PeerAdded(_)));

        while !peers.peers.get(&peer).unwrap().is_banned() {
            assert!(matches!(event!(peers), PeerAction::Connect { .. }));
            peers.on_outgoing_pending_session_dropped(
                &socket_addr,
                &peer,
                &PendingSessionHandshakeError::Eth(EthStreamError::InvalidMessage(
                    reth_eth_wire::message::MessageError::Invalid(
                        reth_eth_wire::EthVersion::Eth68,
                        reth_eth_wire::EthMessageID::Status,
                    ),
                )),
            );
        }

        // A timed ban would reset its reputation on expiry and resume the dials.
        assert!(!peers.ban_list.is_banned_peer(&peer));
        assert!(poll_now(&mut peers).is_pending());
    }

    #[reth_concurrency::test]
    async fn test_ban_on_pending_drop() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        peers.on_outgoing_pending_session_dropped(
            &socket_addr,
            &peer,
            &PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
                P2PStreamError::Disconnected(DisconnectReason::UselessPeer),
            )),
        );

        match event!(peers) {
            PeerAction::PeerRemoved(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::BanPeer { peer_id } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        assert!(!peers.peers.contains_key(&peer));
    }

    #[reth_concurrency::test]
    async fn test_internally_closed_incoming() {
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();

        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
        assert_eq!(peers.connection_info.num_pending_in, 1);
        peers.on_incoming_pending_session_rejected_internally();
        assert_eq!(peers.connection_info.num_pending_in, 0);
    }

    #[reth_concurrency::test]
    async fn test_reject_incoming_at_pending_capacity() {
        let mut peers = PeersManager::default();

        for count in 1..=peers.connection_info.config.max_inbound {
            let socket_addr =
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, count as u8)), 8008);
            assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
            assert_eq!(peers.connection_info.num_pending_in, count);
        }
        assert!(peers.connection_info.has_in_capacity());
        assert!(!peers.connection_info.has_in_pending_capacity());

        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 100)), 8008);
        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_err());
    }

    #[reth_concurrency::test]
    async fn test_reject_incoming_at_pending_capacity_trusted_peers() {
        let mut peers = PeersManager::new(PeersConfig::test().with_max_inbound(2));
        let trusted = PeerId::random();
        peers.add_trusted_peer_id(trusted);

        // connect the trusted peer
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 0)), 8008);
        assert!(peers.on_incoming_pending_session(addr.ip()).is_ok());
        peers.on_incoming_session_established(trusted, addr);

        match event!(peers) {
            PeerAction::PeerAdded(id) => {
                assert_eq!(id, trusted);
            }
            _ => unreachable!(),
        }

        // saturate the remaining inbound slots with untrusted peers
        let mut connected_untrusted_peer_ids = Vec::new();
        for i in 0..(peers.connection_info.config.max_inbound - 1) {
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, (i + 1) as u8)), 8008);
            assert!(peers.on_incoming_pending_session(addr.ip()).is_ok());
            let peer_id = PeerId::random();
            peers.on_incoming_session_established(peer_id, addr);
            connected_untrusted_peer_ids.push(peer_id);

            match event!(peers) {
                PeerAction::PeerAdded(id) => {
                    assert_eq!(id, peer_id);
                }
                _ => unreachable!(),
            }
        }

        let mut pending_addrs = Vec::new();

        // saturate available slots
        for i in 0..2 {
            let socket_addr =
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, (i + 10) as u8)), 8008);
            assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());

            pending_addrs.push(socket_addr);
        }

        assert_eq!(peers.connection_info.num_pending_in, 2);

        // try to handle additional incoming connections at capacity
        for i in 0..2 {
            let socket_addr =
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, (i + 20) as u8)), 8008);
            assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_err());
        }

        let err = PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
            P2PStreamError::HandshakeError(P2PHandshakeError::Disconnected(
                DisconnectReason::UselessPeer,
            )),
        ));

        // Remove all pending peers
        for pending_addr in pending_addrs {
            peers.on_incoming_pending_session_dropped(pending_addr, &err);
        }

        println!("num_pending_in: {}", peers.connection_info.num_pending_in);

        println!(
            "num_inbound: {}, has_in_capacity: {}",
            peers.connection_info.num_inbound,
            peers.connection_info.has_in_capacity()
        );

        // disconnect a connected peer
        peers.on_active_session_gracefully_closed(connected_untrusted_peer_ids[0]);

        println!(
            "num_inbound: {}, has_in_capacity: {}",
            peers.connection_info.num_inbound,
            peers.connection_info.has_in_capacity()
        );

        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 99)), 8008);
        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
    }

    #[reth_concurrency::test]
    async fn test_closed_incoming() {
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();

        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
        assert_eq!(peers.connection_info.num_pending_in, 1);
        peers.on_incoming_pending_session_gracefully_closed();
        assert_eq!(peers.connection_info.num_pending_in, 0);
    }

    #[reth_concurrency::test]
    async fn test_dropped_incoming() {
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 0, 1, 2)), 8008);
        let ban_duration = Duration::from_millis(500);
        let config = PeersConfig {
            ban_duration,
            incoming_ip_throttle_duration: ban_duration,
            ..PeersConfig::test()
        };
        let mut peers = PeersManager::new(config);

        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
        assert_eq!(peers.connection_info.num_pending_in, 1);
        let err = PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
            P2PStreamError::HandshakeError(P2PHandshakeError::Disconnected(
                DisconnectReason::UselessPeer,
            )),
        ));

        peers.on_incoming_pending_session_dropped(socket_addr, &err);
        assert_eq!(peers.connection_info.num_pending_in, 0);
        assert!(peers.ban_list.is_banned_ip(&socket_addr.ip()));

        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_err());

        // unbanned after timeout
        time::sleep(ban_duration).await;
        // Expiry uses a strict comparison; virtual time has no wall-clock overshoot.
        #[cfg(all(feature = "fuzz", dst))]
        time::sleep(Duration::from_nanos(1)).await;

        poll_fn(|cx| {
            let _ = peers.poll(cx);
            Poll::Ready(())
        })
        .await;

        assert!(!peers.ban_list.is_banned_ip(&socket_addr.ip()));
        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
    }

    #[reth_concurrency::test]
    async fn test_reputation_change_connected() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        let p = peers.peers.get_mut(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);

        peers.apply_reputation_change(&peer, ReputationChangeKind::BadProtocol);

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);
        assert!(p.is_banned());

        peers.on_active_session_gracefully_closed(peer);

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::Idle);
        assert!(p.is_banned());

        match event!(peers) {
            PeerAction::Disconnect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
    }

    #[reth_concurrency::test]
    async fn retain_trusted_status() {
        let _socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 99)), 8008);
        let trusted = PeerId::random();
        let mut peers =
            PeersManager::new(PeersConfig::test().with_trusted_nodes(vec![TrustedPeer {
                host: Host::Ipv4(Ipv4Addr::new(127, 0, 1, 2)),
                tcp_port: 8008,
                udp_port: 8008,
                id: trusted,
            }]));
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        peers.add_peer(trusted, PeerAddr::from_tcp(socket_addr), None);
        assert!(peers.peers.get(&trusted).unwrap().is_trusted());
    }

    #[reth_concurrency::test]
    async fn accept_incoming_trusted_unknown_peer_address() {
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 99)), 8008);
        let mut peers = PeersManager::new(PeersConfig::test().with_max_inbound(2));
        // try to connect trusted peer
        let trusted = PeerId::random();
        peers.add_trusted_peer_id(trusted);

        // saturate the inbound slots
        for i in 0..peers.connection_info.config.max_inbound {
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, i as u8)), 8008);
            assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
            let peer_id = PeerId::random();
            peers.on_incoming_session_established(peer_id, addr);

            match event!(peers) {
                PeerAction::PeerAdded(id) => {
                    assert_eq!(id, peer_id);
                }
                _ => unreachable!(),
            }
        }

        // try to connect untrusted peer
        let untrusted = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 99)), 8008);
        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
        peers.on_incoming_session_established(untrusted, socket_addr);

        match event!(peers) {
            PeerAction::PeerAdded(id) => {
                assert_eq!(id, untrusted);
            }
            _ => unreachable!(),
        }

        match event!(peers) {
            PeerAction::Disconnect { peer_id, reason } => {
                assert_eq!(peer_id, untrusted);
                assert_eq!(reason, Some(DisconnectReason::TooManyPeers));
            }
            _ => unreachable!(),
        }

        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 100)), 8008);
        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
        peers.on_incoming_session_established(trusted, socket_addr);

        match event!(peers) {
            PeerAction::PeerAdded(id) => {
                assert_eq!(id, trusted);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        let peer = peers.peers.get(&trusted).unwrap();
        assert_eq!(peer.state, PeerConnectionState::In);
    }

    #[reth_concurrency::test]
    async fn test_already_connected() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();

        // Attempt to establish an incoming session, expecting `num_pending_in` to increase by 1
        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
        assert_eq!(peers.connection_info.num_pending_in, 1);

        // Establish a session with the peer, expecting the peer to be added and the `num_inbound`
        // to increase by 1
        peers.on_incoming_session_established(peer, socket_addr);
        let p = peers.peers.get_mut(&peer).expect("peer not found");
        assert_eq!(p.addr.tcp(), socket_addr);
        assert_eq!(peers.connection_info.num_pending_in, 0);
        assert_eq!(peers.connection_info.num_inbound, 1);

        // Attempt to establish another incoming session, expecting the `num_pending_in` to increase
        // by 1
        assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
        assert_eq!(peers.connection_info.num_pending_in, 1);

        // Simulate a rejection due to an already established connection, expecting the
        // `num_pending_in` to decrease by 1. The peer should remain connected and the `num_inbound`
        // should not be changed.
        peers.on_already_connected(Direction::Incoming);

        let p = peers.peers.get_mut(&peer).expect("peer not found");
        assert_eq!(p.addr.tcp(), socket_addr);
        assert_eq!(peers.connection_info.num_pending_in, 0);
        assert_eq!(peers.connection_info.num_inbound, 1);
    }

    #[reth_concurrency::test]
    async fn test_reputation_change_trusted_peer() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_trusted_peer(peer, PeerAddr::from_tcp(socket_addr));

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        assert_eq!(peers.peers.get_mut(&peer).unwrap().state, PeerConnectionState::PendingOut);
        peers.on_active_outgoing_established(peer);
        assert_eq!(peers.peers.get_mut(&peer).unwrap().state, PeerConnectionState::Out);

        peers.apply_reputation_change(&peer, ReputationChangeKind::BadMessage);

        {
            let p = peers.peers.get(&peer).unwrap();
            assert_eq!(p.state, PeerConnectionState::Out);
            // not banned yet
            assert!(!p.is_banned());
        }

        // ensure peer is banned eventually
        loop {
            peers.apply_reputation_change(&peer, ReputationChangeKind::BadMessage);

            let p = peers.peers.get(&peer).unwrap();
            if p.is_banned() {
                break
            }
        }

        match event!(peers) {
            PeerAction::Disconnect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
    }

    #[reth_concurrency::test]
    async fn test_reputation_management() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);
        assert_eq!(peers.get_reputation(&peer), Some(0));

        peers.apply_reputation_change(&peer, ReputationChangeKind::Other(1024));
        assert_eq!(peers.get_reputation(&peer), Some(1024));

        peers.apply_reputation_change(&peer, ReputationChangeKind::Reset);
        assert_eq!(peers.get_reputation(&peer), Some(0));
    }

    #[reth_concurrency::test]
    async fn test_remove_discovered_active() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);

        peers.remove_peer(peer);

        match event!(peers) {
            PeerAction::PeerRemoved(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Disconnect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);

        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);
        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);

        peers.on_active_session_gracefully_closed(peer);
        assert!(!peers.peers.contains_key(&peer));
    }

    #[reth_concurrency::test]
    async fn test_fatal_outgoing_connection_error_trusted() {
        let peer = PeerId::random();
        let config = PeersConfig::test()
            .with_trusted_nodes(vec![TrustedPeer {
                host: Host::Ipv4(Ipv4Addr::new(127, 0, 1, 2)),
                tcp_port: 8008,
                udp_port: 8008,
                id: peer,
            }])
            .with_trusted_nodes_only(true);
        let mut peers = PeersManager::new(config);
        let socket_addr = peers.peers.get(&peer).unwrap().addr.tcp();

        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);

        assert_eq!(peers.num_outbound_connections(), 0);

        let err = PendingSessionHandshakeError::Eth(EthStreamError::EthHandshakeError(
            EthHandshakeError::NonStatusMessageInHandshake,
        ));
        assert!(err.is_fatal_protocol_error());

        peers.on_outgoing_pending_session_dropped(&socket_addr, &peer, &err);
        assert_eq!(peers.num_outbound_connections(), 0);

        // try tmp ban peer
        match event!(peers) {
            PeerAction::BanPeer { peer_id } => {
                assert_eq!(peer_id, peer);
            }
            err => unreachable!("{err:?}"),
        }

        // ensure we still have trusted peer
        assert!(peers.peers.contains_key(&peer));
        assert!(poll_now(&mut peers).is_pending());

        // await for the ban to expire
        time::sleep(peers.backoff_durations.medium).await;

        match event!(peers) {
            PeerAction::UnBanPeer { peer_id } => assert_eq!(peer_id, peer),
            err => unreachable!("{err:?}"),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            err => unreachable!("{err:?}"),
        }
    }

    #[reth_concurrency::test]
    async fn test_outgoing_connection_error() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);

        assert_eq!(peers.num_outbound_connections(), 0);

        peers.on_outgoing_connection_failure(
            &socket_addr,
            &peer,
            &io::Error::new(io::ErrorKind::ConnectionRefused, ""),
        );

        assert_eq!(peers.num_outbound_connections(), 0);
    }

    #[reth_concurrency::test]
    async fn test_outgoing_connection_gracefully_closed() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::PendingOut);

        assert_eq!(peers.num_outbound_connections(), 0);

        peers.on_outgoing_pending_session_gracefully_closed(&peer);

        assert_eq!(peers.num_outbound_connections(), 0);
        assert_eq!(peers.connection_info.num_pending_out, 0);
    }

    #[reth_concurrency::test]
    async fn test_discovery_ban_list() {
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2));
        let socket_addr = SocketAddr::new(ip, 8008);
        let ban_list = BanList::new(vec![], vec![ip]);
        let config = PeersConfig::default().with_ban_list(ban_list);
        let mut peer_manager = PeersManager::new(config);
        peer_manager.add_peer(B512::default(), PeerAddr::from_tcp(socket_addr), None);

        assert!(peer_manager.peers.is_empty());
    }

    #[reth_concurrency::test]
    async fn test_on_pending_ban_list() {
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2));
        let socket_addr = SocketAddr::new(ip, 8008);
        let ban_list = BanList::new(vec![], vec![ip]);
        let config = PeersConfig::test().with_ban_list(ban_list);
        let mut peer_manager = PeersManager::new(config);
        let a = peer_manager.on_incoming_pending_session(socket_addr.ip());
        // because we have no active peers this should be fine for testings
        match a {
            Ok(_) => panic!(),
            Err(err) => match err {
                InboundConnectionError::IpBanned => {
                    assert_eq!(peer_manager.connection_info.num_pending_in, 0)
                }
                _ => unreachable!(),
            },
        }
    }

    #[reth_concurrency::test]
    async fn test_on_active_inbound_ban_list() {
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2));
        let socket_addr = SocketAddr::new(ip, 8008);
        let given_peer_id = PeerId::random();
        let ban_list = BanList::new(vec![given_peer_id], vec![]);
        let config = PeersConfig::test().with_ban_list(ban_list);
        let mut peer_manager = PeersManager::new(config);
        assert!(peer_manager.on_incoming_pending_session(socket_addr.ip()).is_ok());
        // non-trusted nodes should also increase pending_in
        assert_eq!(peer_manager.connection_info.num_pending_in, 1);
        assert_eq!(
            peer_manager.inbound_session_rejection(given_peer_id),
            Some(DisconnectReason::DisconnectRequested)
        );
        peer_manager.on_incoming_session_established(given_peer_id, socket_addr);
        // after the connection is established, the peer should be removed, the num_pending_in
        // should be decreased, and the num_inbound should not be increased
        assert_eq!(peer_manager.connection_info.num_pending_in, 0);
        assert_eq!(peer_manager.connection_info.num_inbound, 0);

        let Some(PeerAction::DisconnectBannedIncoming { peer_id }) =
            peer_manager.queued_actions.pop_front()
        else {
            panic!()
        };

        assert_eq!(peer_id, given_peer_id)
    }

    #[test]
    fn test_connection_limits() {
        let mut info = ConnectionInfo::default();
        info.inc_in();
        assert_eq!(info.num_inbound, 1);
        assert_eq!(info.num_outbound, 0);
        assert!(info.has_in_capacity());

        info.decr_in();
        assert_eq!(info.num_inbound, 0);
        assert_eq!(info.num_outbound, 0);

        info.inc_out();
        assert_eq!(info.num_inbound, 0);
        assert_eq!(info.num_outbound, 1);
        assert!(info.has_out_capacity());

        info.decr_out();
        assert_eq!(info.num_inbound, 0);
        assert_eq!(info.num_outbound, 0);
    }

    #[test]
    fn test_connection_peer_state() {
        let mut info = ConnectionInfo::default();
        info.inc_in();

        info.decr_state(PeerConnectionState::In);
        assert_eq!(info.num_inbound, 0);
        assert_eq!(info.num_outbound, 0);

        info.inc_out();

        info.decr_state(PeerConnectionState::Out);
        assert_eq!(info.num_inbound, 0);
        assert_eq!(info.num_outbound, 0);
    }

    #[reth_concurrency::test]
    async fn test_trusted_peers_are_prioritized() {
        let trusted_peer = PeerId::random();
        let trusted_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let config = PeersConfig::test().with_trusted_nodes(vec![TrustedPeer {
            host: Host::Ipv4(Ipv4Addr::new(127, 0, 1, 2)),
            tcp_port: 8008,
            udp_port: 8008,
            id: trusted_peer,
        }]);
        let mut peers = PeersManager::new(config);

        let basic_peer = PeerId::random();
        let basic_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        peers.add_peer(basic_peer, PeerAddr::from_tcp(basic_sock), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, basic_peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, trusted_peer);
                assert_eq!(remote_addr, trusted_sock);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, basic_peer);
                assert_eq!(remote_addr, basic_sock);
            }
            _ => unreachable!(),
        }
    }

    #[reth_concurrency::test]
    async fn test_trusted_peers_bypass_outbound_capacity() {
        let mut peers = PeersManager::new(PeersConfig::test().with_max_outbound(1));

        // an untrusted peer takes the only outbound slot
        let basic_peer = PeerId::random();
        let basic_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        peers.add_peer(basic_peer, PeerAddr::from_tcp(basic_sock), None);
        peers.fill_outbound_slots();
        peers.on_active_outgoing_established(basic_peer);
        assert!(!peers.connection_info.has_out_capacity());
        peers.queued_actions.clear();

        let static_peer = PeerId::random();
        peers.add_peer_kind(
            static_peer,
            Some(PeerKind::Static),
            PeerAddr::from_tcp(basic_sock),
            None,
        );
        assert!(peers.best_unconnected(true).is_none());
        peers.queued_actions.clear();

        // a trusted peer is dialed regardless
        let trusted_peer = PeerId::random();
        let trusted_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 3)), 8008);
        peers.add_trusted_peer(trusted_peer, PeerAddr::from_tcp(trusted_sock));
        peers.queued_actions.clear();
        peers.fill_outbound_slots();
        match peers.queued_actions.pop_front() {
            Some(PeerAction::Connect { peer_id, remote_addr }) => {
                assert_eq!(peer_id, trusted_peer);
                assert_eq!(remote_addr, trusted_sock);
            }
            action => panic!("expected the trusted peer to be dialed, got {action:?}"),
        }
        assert!(peers.queued_actions.is_empty());
        peers.on_active_outgoing_established(trusted_peer);

        // untrusted peers still wait for a free slot
        let other_peer = PeerId::random();
        let other_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 4)), 8008);
        peers.add_peer(other_peer, PeerAddr::from_tcp(other_sock), None);
        peers.queued_actions.clear();
        peers.fill_outbound_slots();
        assert!(peers.queued_actions.is_empty());
        assert!(peers.peers[&other_peer].state.is_idle());
    }

    #[reth_concurrency::test]
    async fn test_connect_trusted_nodes_only() {
        let trusted_peer = PeerId::random();
        let trusted_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let config = PeersConfig::test()
            .with_trusted_nodes(vec![TrustedPeer {
                host: Host::Ipv4(Ipv4Addr::new(127, 0, 1, 2)),
                tcp_port: 8008,
                udp_port: 8008,
                id: trusted_peer,
            }])
            .with_trusted_nodes_only(true);
        let mut peers = PeersManager::new(config);

        let basic_peer = PeerId::random();
        let basic_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        peers.add_peer(basic_peer, PeerAddr::from_tcp(basic_sock), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, basic_peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, trusted_peer);
                assert_eq!(remote_addr, trusted_sock);
            }
            _ => unreachable!(),
        }
        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_incoming_with_trusted_nodes_only() {
        let trusted_peer = PeerId::random();
        let config = PeersConfig::test()
            .with_trusted_nodes(vec![TrustedPeer {
                host: Host::Ipv4(Ipv4Addr::new(127, 0, 1, 2)),
                tcp_port: 8008,
                udp_port: 8008,
                id: trusted_peer,
            }])
            .with_trusted_nodes_only(true);
        let mut peers = PeersManager::new(config);

        let basic_peer = PeerId::random();
        let basic_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        assert!(peers.on_incoming_pending_session(basic_sock.ip()).is_ok());
        // non-trusted nodes should also increase pending_in
        assert_eq!(peers.connection_info.num_pending_in, 1);
        assert_eq!(
            peers.inbound_session_rejection(basic_peer),
            Some(DisconnectReason::DisconnectRequested)
        );
        assert_eq!(peers.inbound_session_rejection(trusted_peer), None);
        peers.on_incoming_session_established(basic_peer, basic_sock);
        // after the connection is established, the peer should be removed, the num_pending_in
        // should be decreased, and the num_inbound mut not be increased
        assert_eq!(peers.connection_info.num_pending_in, 0);
        assert_eq!(peers.connection_info.num_inbound, 0);

        let Some(PeerAction::DisconnectUntrustedIncoming { peer_id }) =
            peers.queued_actions.pop_front()
        else {
            panic!()
        };
        assert_eq!(basic_peer, peer_id);
        assert!(!peers.peers.contains_key(&basic_peer));
    }

    #[reth_concurrency::test]
    async fn test_incoming_without_trusted_nodes_only() {
        let trusted_peer = PeerId::random();
        let config = PeersConfig::test()
            .with_trusted_nodes(vec![TrustedPeer {
                host: Host::Ipv4(Ipv4Addr::new(127, 0, 1, 2)),
                tcp_port: 8008,
                udp_port: 8008,
                id: trusted_peer,
            }])
            .with_trusted_nodes_only(false);
        let mut peers = PeersManager::new(config);

        let basic_peer = PeerId::random();
        let basic_sock = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        assert!(peers.on_incoming_pending_session(basic_sock.ip()).is_ok());

        // non-trusted nodes should also increase pending_in
        assert_eq!(peers.connection_info.num_pending_in, 1);
        peers.on_incoming_session_established(basic_peer, basic_sock);
        // after the connection is established, the peer should be removed, the num_pending_in
        // should be decreased, and the num_inbound must be increased
        assert_eq!(peers.connection_info.num_pending_in, 0);
        assert_eq!(peers.connection_info.num_inbound, 1);
        assert!(peers.peers.contains_key(&basic_peer));
    }

    #[reth_concurrency::test]
    async fn test_incoming_at_capacity() {
        let mut config = PeersConfig::test();
        config.connection_info.max_inbound = 1;
        let mut peers = PeersManager::new(config);

        let peer = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        assert!(peers.on_incoming_pending_session(addr.ip()).is_ok());

        peers.on_incoming_session_established(peer, addr);

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(168, 0, 1, 2)), 8009);
        assert_eq!(
            peers.on_incoming_pending_session(addr.ip()).unwrap_err(),
            InboundConnectionError::ExceedsCapacity
        );
        // The turned away IP is throttled, so it can't make the node send disconnects in a loop.
        assert_eq!(
            peers.on_incoming_pending_session(addr.ip()).unwrap_err(),
            InboundConnectionError::IpBanned
        );
    }

    #[reth_concurrency::test]
    async fn test_incoming_rate_limit() {
        for max_inbound in [0, 1] {
            let config = PeersConfig {
                incoming_ip_throttle_duration: Duration::from_millis(100),
                ..PeersConfig::test().with_max_inbound(max_inbound)
            };
            let mut peers = PeersManager::new(config);
            peers.add_trusted_peer_id(PeerId::random());

            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(168, 0, 1, 2)), 8009);
            peers.on_incoming_pending_session(addr.ip()).unwrap();
            peers.on_incoming_pending_session_gracefully_closed();
            assert_eq!(
                peers.on_incoming_pending_session(addr.ip()).unwrap_err(),
                InboundConnectionError::IpBanned
            );

            peers.release_interval.reset_immediately();
            time::sleep(peers.incoming_ip_throttle_duration).await;

            // await unban
            poll_fn(|cx| loop {
                if peers.poll(cx).is_pending() {
                    return Poll::Ready(());
                }
            })
            .await;

            peers.on_incoming_pending_session(addr.ip()).unwrap();
            peers.on_incoming_pending_session_gracefully_closed();
            assert_eq!(
                peers.on_incoming_pending_session(addr.ip()).unwrap_err(),
                InboundConnectionError::IpBanned
            );
        }
    }

    #[reth_concurrency::test]
    async fn test_incoming_throttle_capacity() {
        for max_inbound in [0, 1] {
            let mut peers = PeersManager::new(PeersConfig::test().with_max_inbound(max_inbound));
            peers.add_trusted_peer_id(PeerId::random());
            peers.ban_list = BanList::new(
                [],
                (0..MAX_INCOMING_IP_THROTTLE_ENTRIES)
                    .map(|i| IpAddr::V4(Ipv4Addr::from(0x0800_0000 + i))),
            );
            for i in 0..MAX_INCOMING_IP_THROTTLE_ENTRIES {
                peers.throttle_incoming_ip(IpAddr::V4(Ipv4Addr::from(0x0900_0000 + i)));
            }
            let ip = IpAddr::from([1, 1, 1, 1]);
            assert!(peers.on_incoming_pending_session(ip).is_ok());
            assert_eq!(peers.connection_info.num_pending_in, 1);
            assert_eq!(
                peers.incoming_ip_throttle.len(),
                usize::try_from(MAX_INCOMING_IP_THROTTLE_ENTRIES).unwrap()
            );
            peers.on_incoming_pending_session_gracefully_closed();
            assert_eq!(peers.connection_info.num_pending_in, 0);
            assert_eq!(
                peers.on_incoming_pending_session(ip),
                Err(InboundConnectionError::IpBanned)
            );

            // A saturated throttle table must not weaken existing security bans.
            assert_eq!(
                peers.on_incoming_pending_session(IpAddr::from([8, 0, 0, 1])),
                Err(InboundConnectionError::IpBanned)
            );
        }
    }

    #[reth_concurrency::test]
    async fn test_tick() {
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2));
        let socket_addr = SocketAddr::new(ip, 8008);
        let config = PeersConfig::test();
        let mut peer_manager = PeersManager::new(config);
        let peer_id = PeerId::random();
        peer_manager.add_peer(peer_id, PeerAddr::from_tcp(socket_addr), None);

        // Age the last tick directly so each reputation update sees a full elapsed second.
        peer_manager.last_tick -= Duration::from_secs(1);
        peer_manager.tick();

        // still unconnected
        assert_eq!(peer_manager.peers.get_mut(&peer_id).unwrap().reputation, DEFAULT_REPUTATION);

        // mark as connected
        peer_manager.peers.get_mut(&peer_id).unwrap().state = PeerConnectionState::Out;

        peer_manager.last_tick -= Duration::from_secs(1);
        peer_manager.tick();

        // still at default reputation
        assert_eq!(peer_manager.peers.get_mut(&peer_id).unwrap().reputation, DEFAULT_REPUTATION);

        peer_manager.peers.get_mut(&peer_id).unwrap().reputation -= 1;

        // The elapsed time exceeds the deficit, so recovery must stop at the default.
        peer_manager.last_tick -= Duration::from_secs(5);
        peer_manager.tick();

        // tick applied
        assert_eq!(peer_manager.peers.get_mut(&peer_id).unwrap().reputation, DEFAULT_REPUTATION);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn test_tick_keeps_time_below_a_second() {
        let mut peer_manager = PeersManager::new(PeersConfig::test());
        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        peer_manager.add_peer(peer_id, PeerAddr::from_tcp(addr), None);
        let peer = peer_manager.peers.get_mut(&peer_id).unwrap();
        peer.state = PeerConnectionState::Out;
        peer.reputation = DEFAULT_REPUTATION - 3;

        time::advance(Duration::from_millis(600)).await;
        peer_manager.tick();
        assert_eq!(peer_manager.get_reputation(&peer_id), Some(DEFAULT_REPUTATION - 3));

        // both ticks together cover one second, 200 ms are left
        time::advance(Duration::from_millis(600)).await;
        peer_manager.tick();
        assert_eq!(peer_manager.get_reputation(&peer_id), Some(DEFAULT_REPUTATION - 2));

        // the 200 ms left complete the next second
        time::advance(Duration::from_millis(800)).await;
        peer_manager.tick();
        assert_eq!(peer_manager.get_reputation(&peer_id), Some(DEFAULT_REPUTATION - 1));
    }

    #[reth_concurrency::test]
    async fn test_remove_incoming_after_disconnect() {
        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        let mut peers = PeersManager::default();

        peers.on_incoming_pending_session(addr.ip()).unwrap();
        peers.on_incoming_session_established(peer_id, addr);
        let peer = peers.peers.get(&peer_id).unwrap();
        assert_eq!(peer.state, PeerConnectionState::In);
        assert!(peer.remove_after_disconnect);

        peers.on_active_session_gracefully_closed(peer_id);
        assert!(!peers.peers.contains_key(&peer_id))
    }

    #[reth_concurrency::test]
    async fn test_repeated_remove_while_disconnecting_releases_slot() {
        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        let mut peers = PeersManager::default();

        peers.on_incoming_pending_session(addr.ip()).unwrap();
        peers.on_incoming_session_established(peer_id, addr);
        assert_eq!(peers.connection_info.num_inbound, 1);

        peers.remove_peer(peer_id);
        peers.remove_peer(peer_id);

        let peer = peers.peers.get(&peer_id).unwrap();
        assert_eq!(peer.state, PeerConnectionState::DisconnectingIn);
        assert!(peer.remove_after_disconnect);
        assert_eq!(peers.connection_info.num_inbound, 1);

        peers.on_active_session_gracefully_closed(peer_id);
        assert_eq!(peers.connection_info.num_inbound, 0);
        assert!(!peers.peers.contains_key(&peer_id));
    }

    #[reth_concurrency::test]
    async fn test_keep_incoming_after_disconnect_if_discovered() {
        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        let mut peers = PeersManager::default();

        peers.on_incoming_pending_session(addr.ip()).unwrap();
        peers.on_incoming_session_established(peer_id, addr);
        let peer = peers.peers.get(&peer_id).unwrap();
        assert_eq!(peer.state, PeerConnectionState::In);
        assert!(peer.remove_after_disconnect);

        // trigger discovery manually while the peer is still connected
        peers.add_peer(peer_id, PeerAddr::from_tcp(addr), None);

        peers.on_active_session_gracefully_closed(peer_id);

        let peer = peers.peers.get(&peer_id).unwrap();
        assert_eq!(peer.state, PeerConnectionState::Idle);
        assert!(!peer.remove_after_disconnect);
    }

    #[reth_concurrency::test]
    async fn test_peer_reconnect_after_graceful_close_respects_throttle() {
        let throttle_duration = Duration::from_millis(100);
        let config =
            PeersConfig { incoming_ip_throttle_duration: throttle_duration, ..PeersConfig::test() };
        let mut peers = PeersManager::new(config);

        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);

        // Add as regular peer
        peers.add_peer(peer_id, PeerAddr::from_tcp(addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(id) => assert_eq!(id, peer_id),
            _ => unreachable!(),
        }

        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }

        // Simulate outbound connection established
        peers.on_active_outgoing_established(peer_id);
        assert_eq!(peers.peers.get(&peer_id).unwrap().state, PeerConnectionState::Out);

        // Gracefully close the session
        peers.on_active_session_gracefully_closed(peer_id);

        let peer = peers.peers.get(&peer_id).unwrap();
        assert_eq!(peer.state, PeerConnectionState::Idle);
        assert!(peer.backed_off);

        // Verify the peer is in the backed_off_peers set
        assert!(peers.backed_off_peers.contains_key(&peer_id));

        // Immediately try to poll - should not trigger any actions yet
        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        // Peer should still be backed off
        assert!(peers.backed_off_peers.contains_key(&peer_id));
        assert!(peers.peers.get(&peer_id).unwrap().backed_off);

        // Sleep for the throttle duration
        time::sleep(throttle_duration).await;

        // After throttle duration, event! will poll until we get a Connect action
        match event!(peers) {
            PeerAction::Connect { peer_id: id, .. } => assert_eq!(id, peer_id),
            _ => unreachable!(),
        }

        // After connection is initiated, peer should no longer be backed off
        assert!(!peers.backed_off_peers.contains_key(&peer_id));
        assert!(!peers.peers.get(&peer_id).unwrap().backed_off);
    }

    #[reth_concurrency::test]
    async fn test_backed_off_peer_can_accept_incoming_connection() {
        let throttle_duration = Duration::from_millis(100);
        let config =
            PeersConfig { incoming_ip_throttle_duration: throttle_duration, ..PeersConfig::test() };
        let mut peers = PeersManager::new(config);

        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);

        // Add as regular peer
        peers.add_peer(peer_id, PeerAddr::from_tcp(addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(id) => assert_eq!(id, peer_id),
            _ => unreachable!(),
        }

        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }

        // Simulate outbound connection established
        peers.on_active_outgoing_established(peer_id);
        assert_eq!(peers.peers.get(&peer_id).unwrap().state, PeerConnectionState::Out);

        // Gracefully close the session - this will back off the peer
        peers.on_active_session_gracefully_closed(peer_id);

        let peer = peers.peers.get(&peer_id).unwrap();
        assert_eq!(peer.state, PeerConnectionState::Idle);
        assert!(peer.backed_off);
        assert!(peers.backed_off_peers.contains_key(&peer_id));

        // Now simulate an incoming connection from the backed-off peer
        // First, handle the incoming pending session
        assert!(peers.on_incoming_pending_session(addr.ip()).is_ok());
        assert_eq!(peers.connection_info.num_pending_in, 1);

        // Establish the incoming session
        peers.on_incoming_session_established(peer_id, addr);

        // Peer should have been added to incoming connections
        assert_eq!(peers.peers.get(&peer_id).unwrap().state, PeerConnectionState::In);
        assert_eq!(peers.connection_info.num_inbound, 1);

        // Peer should still be backed off for outbound connections
        assert!(peers.backed_off_peers.contains_key(&peer_id));
        assert!(peers.peers.get(&peer_id).unwrap().backed_off);

        // Verify we don't try to reconnect outbound while peer is backed off
        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        // No outbound connection should be attempted while backed off
        assert_eq!(peers.peers.get(&peer_id).unwrap().state, PeerConnectionState::In);

        // After throttle duration, the backoff should be cleared
        time::sleep(throttle_duration).await;
        // Expiry uses a strict comparison; virtual time has no wall-clock overshoot.
        #[cfg(all(feature = "fuzz", dst))]
        time::sleep(Duration::from_nanos(1)).await;

        poll_fn(|cx| {
            let _ = peers.poll(cx);
            Poll::Ready(())
        })
        .await;

        // Backoff should be cleared now
        assert!(!peers.backed_off_peers.contains_key(&peer_id));
        assert!(!peers.peers.get(&peer_id).unwrap().backed_off);

        // Peer should still be in incoming state
        assert_eq!(peers.peers.get(&peer_id).unwrap().state, PeerConnectionState::In);
    }

    #[reth_concurrency::test]
    async fn test_incoming_outgoing_already_connected() {
        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        let mut peers = PeersManager::default();

        peers.on_incoming_pending_session(addr.ip()).unwrap();
        peers.add_peer(peer_id, PeerAddr::from_tcp(addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(_) => {}
            _ => unreachable!(),
        }

        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }

        peers.on_incoming_session_established(peer_id, addr);
        peers.on_already_connected(Direction::Outgoing(peer_id));
        assert_eq!(peers.peers.get(&peer_id).unwrap().state, PeerConnectionState::In);
        assert_eq!(peers.connection_info.num_inbound, 1);
        assert_eq!(peers.connection_info.num_pending_out, 0);
        assert_eq!(peers.connection_info.num_pending_in, 0);
        assert_eq!(peers.connection_info.num_outbound, 0);
    }

    #[reth_concurrency::test]
    async fn test_already_connected_incoming_outgoing_connection_error() {
        let peer_id = PeerId::random();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8009);
        let mut peers = PeersManager::default();

        peers.on_incoming_pending_session(addr.ip()).unwrap();
        peers.add_peer(peer_id, PeerAddr::from_tcp(addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(_) => {}
            _ => unreachable!(),
        }

        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }

        peers.on_incoming_session_established(peer_id, addr);

        peers.on_outgoing_connection_failure(
            &addr,
            &peer_id,
            &io::Error::new(io::ErrorKind::ConnectionRefused, ""),
        );
        assert_eq!(peers.peers.get(&peer_id).unwrap().state, PeerConnectionState::In);
        assert_eq!(peers.connection_info.num_inbound, 1);
        assert_eq!(peers.connection_info.num_pending_out, 0);
        assert_eq!(peers.connection_info.num_pending_in, 0);
        assert_eq!(peers.connection_info.num_outbound, 0);
    }

    #[reth_concurrency::test]
    async fn test_max_concurrent_dials() {
        let config = PeersConfig::default();
        let mut peer_manager = PeersManager::new(config);
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2));
        let peer_addr = PeerAddr::from_tcp(SocketAddr::new(ip, 8008));
        for _ in 0..peer_manager.connection_info.config.max_concurrent_outbound_dials * 2 {
            peer_manager.add_peer(PeerId::random(), peer_addr, None);
        }

        peer_manager.fill_outbound_slots();
        let dials = peer_manager
            .queued_actions
            .iter()
            .filter(|ev| matches!(ev, PeerAction::Connect { .. }))
            .count();
        assert_eq!(dials, peer_manager.connection_info.config.max_concurrent_outbound_dials);
    }

    #[reth_concurrency::test]
    async fn test_max_num_of_pending_dials() {
        let config = PeersConfig::default();
        let mut peer_manager = PeersManager::new(config);
        let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2));
        let peer_addr = PeerAddr::from_tcp(SocketAddr::new(ip, 8008));

        // add more peers than allowed
        for _ in 0..peer_manager.connection_info.config.max_concurrent_outbound_dials * 2 {
            peer_manager.add_peer(PeerId::random(), peer_addr, None);
        }

        for _ in 0..peer_manager.connection_info.config.max_concurrent_outbound_dials * 2 {
            match event!(peer_manager) {
                PeerAction::PeerAdded(_) => {}
                _ => unreachable!(),
            }
        }

        for _ in 0..peer_manager.connection_info.config.max_concurrent_outbound_dials {
            match event!(peer_manager) {
                PeerAction::Connect { .. } => {}
                _ => unreachable!(),
            }
        }

        // generate 'Connect' actions
        peer_manager.fill_outbound_slots();

        // all dialed connections should be in 'PendingOut' state
        let dials = peer_manager.connection_info.num_pending_out;
        assert_eq!(dials, peer_manager.connection_info.config.max_concurrent_outbound_dials);

        let num_pendingout_states = peer_manager
            .peers
            .iter()
            .filter(|(_, peer)| peer.state.is_pending_out())
            .map(|(peer_id, _)| *peer_id)
            .collect::<Vec<PeerId>>();
        assert_eq!(
            num_pendingout_states.len(),
            peer_manager.connection_info.config.max_concurrent_outbound_dials
        );

        // establish dialed connections
        for peer_id in &num_pendingout_states {
            peer_manager.on_active_outgoing_established(*peer_id);
        }

        // all dialed connections should now be in 'Out' state
        for peer_id in &num_pendingout_states {
            assert_eq!(peer_manager.peers.get(peer_id).unwrap().state, PeerConnectionState::Out);
        }

        // no more pending outbound connections
        assert_eq!(peer_manager.connection_info.num_pending_out, 0);
    }

    #[reth_concurrency::test]
    async fn test_connect() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_and_connect(peer, PeerAddr::from_tcp(socket_addr), None);
        assert_eq!(peers.peers.get(&peer).unwrap().state, PeerConnectionState::PendingOut);

        match event!(peers) {
            PeerAction::Connect { peer_id, remote_addr } => {
                assert_eq!(peer_id, peer);
                assert_eq!(remote_addr, socket_addr);
            }
            _ => unreachable!(),
        }

        let (record, _) = peers.peer_by_id(peer).unwrap();
        assert_eq!(record.tcp_addr(), socket_addr);
        assert_eq!(record.udp_addr(), socket_addr);

        // connect again
        peers.add_and_connect(peer, PeerAddr::from_tcp(socket_addr), None);

        let (record, _) = peers.peer_by_id(peer).unwrap();
        assert_eq!(record.tcp_addr(), socket_addr);
        assert_eq!(record.udp_addr(), socket_addr);
    }

    #[reth_concurrency::test]
    async fn test_incoming_connection_from_banned() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let config = PeersConfig::test().with_max_inbound(3);
        let mut peers = PeersManager::new(config);
        peers.add_peer(peer, PeerAddr::from_tcp(socket_addr), None);

        match event!(peers) {
            PeerAction::PeerAdded(peer_id) => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { peer_id, .. } => {
                assert_eq!(peer_id, peer);
            }
            _ => unreachable!(),
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        // simulate new connection drops with error
        loop {
            peers.on_active_session_dropped(
                &socket_addr,
                &peer,
                &EthStreamError::InvalidMessage(reth_eth_wire::message::MessageError::Invalid(
                    reth_eth_wire::EthVersion::Eth68,
                    reth_eth_wire::EthMessageID::Status,
                )),
            );

            if peers.peers.get(&peer).unwrap().is_banned() {
                break;
            }

            // The dropped peer is backed off instead of redialed.
            assert!(peers.peers.get(&peer).unwrap().is_backed_off());
            assert!(poll_now(&mut peers).is_pending());

            assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
            peers.on_incoming_session_established(peer, socket_addr);
        }

        assert!(peers.peers.get(&peer).unwrap().is_banned());
        assert!(peers.ban_list.is_banned_peer(&peer));
        match event!(peers) {
            PeerAction::BanPeer { peer_id } => assert_eq!(peer_id, peer),
            _ => unreachable!(),
        }

        // fill all incoming slots
        for _ in 0..peers.connection_info.config.max_inbound {
            assert!(peers.on_incoming_pending_session(socket_addr.ip()).is_ok());
            peers.on_incoming_session_established(peer, socket_addr);

            match event!(peers) {
                PeerAction::DisconnectBannedIncoming { peer_id } => {
                    assert_eq!(peer_id, peer);
                }
                _ => unreachable!(),
            }
        }

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        assert_eq!(peers.connection_info.num_inbound, 0);

        let new_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 3)), 8008);

        // Assert we can still accept new connections
        assert!(peers.on_incoming_pending_session(new_addr.ip()).is_ok());
        assert_eq!(peers.connection_info.num_pending_in, 1);

        // the triggered DisconnectBannedIncoming will result in dropped connections, assert that
        // connection info is updated via the peer's state which would be a noop here since the
        // banned peer's state is idle
        peers.on_active_session_gracefully_closed(peer);
        assert_eq!(peers.connection_info.num_inbound, 0);
    }

    #[reth_concurrency::test]
    async fn test_add_pending_connect() {
        let peer = PeerId::random();
        let socket_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let mut peers = PeersManager::default();
        peers.add_and_connect(peer, PeerAddr::from_tcp(socket_addr), None);
        assert_eq!(peers.peers.get(&peer).unwrap().state, PeerConnectionState::PendingOut);
        assert_eq!(peers.connection_info.num_pending_out, 1);
    }

    #[reth_concurrency::test]
    async fn test_dns_updates_peer_address() {
        let peer_id = PeerId::random();
        let initial_socket = SocketAddr::new("1.1.1.1".parse::<IpAddr>().unwrap(), 8008);
        let updated_ip = "2.2.2.2".parse::<IpAddr>().unwrap();

        let trusted = TrustedPeer {
            host: url::Host::Ipv4("2.2.2.2".parse().unwrap()),
            tcp_port: 8008,
            udp_port: 8008,
            id: peer_id,
        };

        let config = PeersConfig::test().with_trusted_nodes(vec![trusted.clone()]);
        let mut manager = PeersManager::new(config);
        manager.trusted_peers_resolver.set_interval(time::interval(Duration::from_millis(1)));

        manager.peers.insert(
            peer_id,
            Peer::trusted(PeerAddr::new_with_ports(initial_socket.ip(), 8008, Some(8008))),
        );

        for _ in 0..100 {
            let _ = event!(manager);
            if manager.peers.get(&peer_id).unwrap().addr.tcp().ip() == updated_ip {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }

        let updated_peer = manager.peers.get(&peer_id).unwrap();
        assert_eq!(updated_peer.addr.tcp().ip(), updated_ip);
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_blocks_inbound_connection() {
        use std::net::IpAddr;

        // Create a filter that only allows 192.168.0.0/16
        let ip_filter = IpFilter::from_cidr_string("192.168.0.0/16").unwrap();
        let config = PeersConfig::test().with_ip_filter(ip_filter);
        let mut peers = PeersManager::new(config);

        // Try to connect from an allowed IP
        let allowed_ip: IpAddr = "192.168.1.100".parse().unwrap();
        assert!(peers.on_incoming_pending_session(allowed_ip).is_ok());

        // Try to connect from a disallowed IP
        let disallowed_ip: IpAddr = "10.0.0.1".parse().unwrap();
        assert!(peers.on_incoming_pending_session(disallowed_ip).is_err());
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_blocks_outbound_connection() {
        use std::net::SocketAddr;

        // Create a filter that only allows 192.168.0.0/16
        let ip_filter = IpFilter::from_cidr_string("192.168.0.0/16").unwrap();
        let config = PeersConfig::test().with_ip_filter(ip_filter);
        let mut peers = PeersManager::new(config);

        let peer_id = PeerId::repeat_byte(1);

        // Try to add a peer with an allowed IP
        let allowed_addr: SocketAddr = "192.168.1.100:30303".parse().unwrap();
        peers.add_peer(peer_id, PeerAddr::from_tcp(allowed_addr), None);
        assert!(peers.peers.contains_key(&peer_id));

        // Try to add a peer with a disallowed IP
        let peer_id2 = PeerId::repeat_byte(2);
        let disallowed_addr: SocketAddr = "10.0.0.1:30303".parse().unwrap();
        peers.add_peer(peer_id2, PeerAddr::from_tcp(disallowed_addr), None);
        assert!(!peers.peers.contains_key(&peer_id2));
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_ipv6() {
        use std::net::IpAddr;

        // Create a filter that only allows IPv6 range 2001:db8::/32
        let ip_filter = IpFilter::from_cidr_string("2001:db8::/32").unwrap();
        let config = PeersConfig::test().with_ip_filter(ip_filter);
        let mut peers = PeersManager::new(config);

        // Try to connect from an allowed IPv6 address
        let allowed_ip: IpAddr = "2001:db8::1".parse().unwrap();
        assert!(peers.on_incoming_pending_session(allowed_ip).is_ok());

        // Try to connect from a disallowed IPv6 address
        let disallowed_ip: IpAddr = "2001:db9::1".parse().unwrap();
        assert!(peers.on_incoming_pending_session(disallowed_ip).is_err());
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_multiple_ranges() {
        use std::net::IpAddr;

        // Create a filter that allows multiple ranges
        let ip_filter = IpFilter::from_cidr_string("192.168.0.0/16,10.0.0.0/8").unwrap();
        let config = PeersConfig::test().with_ip_filter(ip_filter);
        let mut peers = PeersManager::new(config);

        // Try IPs from both allowed ranges
        let ip1: IpAddr = "192.168.1.1".parse().unwrap();
        let ip2: IpAddr = "10.5.10.20".parse().unwrap();
        assert!(peers.on_incoming_pending_session(ip1).is_ok());
        assert!(peers.on_incoming_pending_session(ip2).is_ok());

        // Try IP from disallowed range
        let disallowed_ip: IpAddr = "172.16.0.1".parse().unwrap();
        assert!(peers.on_incoming_pending_session(disallowed_ip).is_err());
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_no_restriction() {
        use std::net::IpAddr;

        // Create a filter with no restrictions (allow all)
        let ip_filter = IpFilter::allow_all();
        let config = PeersConfig::test().with_ip_filter(ip_filter);
        let mut peers = PeersManager::new(config);

        // All IPs should be allowed
        let ip1: IpAddr = "192.168.1.1".parse().unwrap();
        let ip2: IpAddr = "10.0.0.1".parse().unwrap();
        let ip3: IpAddr = "8.8.8.8".parse().unwrap();
        assert!(peers.on_incoming_pending_session(ip1).is_ok());
        assert!(peers.on_incoming_pending_session(ip2).is_ok());
        assert!(peers.on_incoming_pending_session(ip3).is_ok());
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_skips_configured_peers() {
        let allowed = NodeRecord::new("192.168.1.1:30303".parse().unwrap(), PeerId::random());
        let trusted = NodeRecord::new("10.0.0.1:30303".parse().unwrap(), PeerId::random());
        let persisted = NodeRecord::new("10.0.0.2:30303".parse().unwrap(), PeerId::random());
        let basic = NodeRecord::new("10.0.0.3:30303".parse().unwrap(), PeerId::random());

        let mut config = PeersConfig::test()
            .with_ip_filter(IpFilter::from_cidr_string("192.168.0.0/16").unwrap())
            .with_trusted_nodes(vec![trusted.into()])
            .with_basic_nodes(std::iter::once(basic).collect());
        config.persisted_peers =
            [allowed, persisted].into_iter().map(PersistedPeerInfo::from_node_record).collect();
        let mut peers = PeersManager::new(config);

        assert_eq!(peers.peers.keys().collect::<Vec<_>>(), [&allowed.id]);
        assert!(peers.trusted_peer_ids.contains(&trusted.id));
        assert_eq!(
            peers.persistable_peers().map(|peer| peer.record).collect::<Vec<_>>(),
            [allowed]
        );
        peers.fill_outbound_slots();
        assert!(
            matches!(peers.queued_actions.pop_front(), Some(PeerAction::Connect { peer_id, remote_addr })
            if peer_id == allowed.id && remote_addr == allowed.tcp_addr())
        );
        assert!(peers.queued_actions.is_empty());

        peers.on_resolved_peer(trusted.id, trusted);
        assert!(!peers.peers.contains_key(&trusted.id));
        let resolved = NodeRecord::new("192.168.1.2:30303".parse().unwrap(), trusted.id);
        peers.on_resolved_peer(trusted.id, resolved);
        peers.on_resolved_peer(trusted.id, trusted);
        assert_eq!(peers.peers[&trusted.id].addr.tcp(), resolved.tcp_addr());
    }

    #[reth_concurrency::test]
    async fn test_best_unconnected_prefers_fork_id_as_tiebreaker() {
        let mut peers = PeersManager::default();
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8008);

        let fork_id = ForkId { hash: ForkHash([0xaa, 0xbb, 0xcc, 0xdd]), next: 0 };

        // add two peers with equal reputation, only one has a fork_id
        let no_fork = PeerId::random();
        peers.add_peer(no_fork, PeerAddr::from_tcp(addr), None);

        let with_fork = PeerId::random();
        peers.add_peer(with_fork, PeerAddr::from_tcp(addr), None);
        peers.peers.get_mut(&with_fork).unwrap().fork_id = Some(Box::new(fork_id));

        let (best_id, _) = peers.best_unconnected(false).unwrap();
        assert_eq!(best_id, with_fork, "fork_id should break tie when reputation is equal");
    }

    #[reth_concurrency::test]
    async fn test_add_peer_without_fork_id_keeps_known_fork_id() {
        let mut peers = PeersManager::default();
        let peer_id = PeerId::random();
        let fork_id = ForkId { hash: ForkHash([0xaa, 0xbb, 0xcc, 0xdd]), next: 0 };
        let old = PeerAddr::from_tcp(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 9));
        let new = PeerAddr::from_tcp(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 30303));

        peers.add_peer(peer_id, old, Some(fork_id));
        peers.add_peer(peer_id, new, None);

        let peer = &peers.peers[&peer_id];
        assert_eq!(peer.addr, new);
        assert_eq!(peer.fork_id.as_deref(), Some(&fork_id));
    }

    #[reth_concurrency::test]
    async fn test_add_discovered_peer_keeps_known_addr() {
        let mut peers = PeersManager::default();
        let real = PeerAddr::from_tcp(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 30303));
        let forged = PeerAddr::from_tcp(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 9));
        let relay = PeerAddr::from_tcp("10.0.0.1:30303".parse().unwrap());
        let new_port = PeerAddr::from_tcp("[::ffff:127.0.0.1]:30304".parse().unwrap());
        let fork_id = ForkId { hash: ForkHash([0xaa, 0xbb, 0xcc, 0xdd]), next: 0 };

        for kind in [PeerKind::Basic, PeerKind::Static, PeerKind::Trusted] {
            let known = PeerId::random();
            peers.add_peer_kind(known, Some(kind), real, None);

            // A referral may name a forged TCP port, so it only sets the fork ID.
            peers.add_discovered_peer(known, forged, Some(fork_id), AddrTrust::Referred);
            assert_eq!(peers.peers[&known].addr, real);
            assert_eq!(peers.peers[&known].fork_id.as_deref(), Some(&fork_id));

            // A relay can answer for the node at another IP, so only the port may change.
            peers.add_discovered_peer(known, relay, None, AddrTrust::Port);
            assert_eq!(peers.peers[&known].addr, real);
            peers.add_discovered_peer(known, new_port, None, AddrTrust::Port);
            assert_eq!(peers.peers[&known].addr, new_port);

            peers.add_discovered_peer(known, relay, None, AddrTrust::Endpoint);
            assert_eq!(peers.peers[&known].addr, relay);
            assert_eq!(peers.peers[&known].kind, kind);
        }

        let unknown = PeerId::random();
        peers.add_discovered_peer(unknown, forged, None, AddrTrust::Referred);
        assert_eq!(peers.peers[&unknown].addr, forged);

        // A referral supplies the first dial address for an inbound-only peer.
        let inbound = PeerId::random();
        peers.on_incoming_pending_session(forged.tcp().ip()).unwrap();
        peers.on_incoming_session_established(inbound, forged.tcp());
        peers.add_discovered_peer(inbound, real, None, AddrTrust::Referred);
        peers.add_discovered_peer(inbound, forged, None, AddrTrust::Referred);
        peers.on_active_session_gracefully_closed(inbound);
        assert_eq!(peers.peers[&inbound].addr, real);
    }

    #[reth_concurrency::test]
    async fn test_port_update_moves_only_failing_basic_peer() {
        let mut peers = PeersManager::default();
        let old = PeerAddr::from_tcp("10.0.0.1:30303".parse().unwrap());
        let new = PeerAddr::from_tcp("10.0.0.2:30303".parse().unwrap());

        for (kind, state, severe_backoffs, dial_failures, expected) in [
            (PeerKind::Basic, PeerConnectionState::Idle, 0, 0, old),
            (PeerKind::Basic, PeerConnectionState::Idle, 1, 0, new),
            (PeerKind::Basic, PeerConnectionState::Idle, 0, 1, new),
            (PeerKind::Basic, PeerConnectionState::Out, 1, 0, old),
            (PeerKind::Static, PeerConnectionState::Idle, 1, 0, old),
            (PeerKind::Trusted, PeerConnectionState::Idle, 1, 0, old),
        ] {
            let peer_id = PeerId::random();
            let mut peer = Peer::with_kind(old, kind);
            peer.state = state;
            peer.severe_backoff_counter = severe_backoffs;
            peer.unauthenticated_dial_failures = dial_failures;
            peers.peers.insert(peer_id, peer);

            peers.add_discovered_peer(peer_id, new, None, AddrTrust::Port);
            assert_eq!(
                peers.peers[&peer_id].addr, expected,
                "{kind:?} {state:?} {severe_backoffs} {dial_failures}"
            );
        }
    }

    #[reth_concurrency::test]
    async fn test_enforce_enr_fork_id_only_updates_known_peers() {
        let mut peers = PeersManager::new(PeersConfig::test().with_enforce_enr_fork_id(true));
        let real = PeerAddr::from_tcp(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 30303));
        let new_port = PeerAddr::from_tcp(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 30304));
        let fork_id = ForkId { hash: ForkHash([0xaa, 0xbb, 0xcc, 0xdd]), next: 0 };

        // Without a fork ID, a record adds no peer but still updates a known one.
        let peer = PeerId::random();
        peers.add_discovered_peer(peer, real, None, AddrTrust::Port);
        assert!(!peers.peers.contains_key(&peer));
        peers.add_discovered_peer(peer, real, Some(fork_id), AddrTrust::Referred);
        peers.add_discovered_peer(peer, new_port, None, AddrTrust::Port);
        assert_eq!(peers.peers[&peer].addr, new_port);
        assert_eq!(peers.peers[&peer].fork_id.as_deref(), Some(&fork_id));

        // It does not keep an inbound-only peer, which is removed after its session.
        let inbound = PeerId::random();
        peers.on_incoming_pending_session(real.tcp().ip()).unwrap();
        peers.on_incoming_session_established(inbound, real.tcp());
        peers.add_discovered_peer(inbound, new_port, None, AddrTrust::Port);
        peers.on_active_session_gracefully_closed(inbound);
        assert!(!peers.peers.contains_key(&inbound));
    }

    #[reth_concurrency::test]
    async fn test_add_trusted_peer_node_resolves_absent_peer() {
        let peer_id = PeerId::random();
        let trusted = TrustedPeer {
            host: url::Host::Domain("example.invalid".to_string()),
            tcp_port: 30303,
            udp_port: 30303,
            id: peer_id,
        };

        let mut manager = PeersManager::default();
        manager.add_trusted_peer_node(trusted);

        assert!(manager.trusted_peer_ids.contains(&peer_id));
        assert_eq!(manager.trusted_peers_resolver.trusted_peers.len(), 1);
        assert!(!manager.peers.contains_key(&peer_id));

        let resolved = NodeRecord {
            address: "10.0.0.1".parse::<IpAddr>().unwrap(),
            tcp_port: 30303,
            udp_port: 30303,
            id: peer_id,
        };
        manager.on_resolved_peer(peer_id, resolved);

        let peer = manager.peers.get(&peer_id).expect("peer should be added after resolution");
        assert!(peer.kind.is_trusted());
        assert_eq!(peer.addr.tcp().ip(), "10.0.0.1".parse::<IpAddr>().unwrap());
    }

    #[reth_concurrency::test]
    async fn test_configured_trusted_peer_resolves_after_startup_failure() {
        let peer_id = PeerId::random();
        let trusted = TrustedPeer::new(Host::Domain("example.invalid".into()), 30303, peer_id);
        let mut manager = PeersManager::new(PeersConfig::test().with_trusted_nodes(vec![trusted]));
        assert!(!manager.peers.contains_key(&peer_id));

        let addr = "10.0.0.1:30303".parse::<SocketAddr>().unwrap();
        manager.on_resolved_peer(peer_id, NodeRecord::new(addr, peer_id));
        let peer = manager.peers.get(&peer_id).expect("peer should be added after resolution");
        assert!(peer.is_trusted());
        assert_eq!(peer.addr.tcp(), addr);
    }

    #[reth_concurrency::test]
    async fn test_unresolved_trusted_peer_promotes_persisted_entry() {
        let peer_id = PeerId::random();
        let trusted = TrustedPeer::new(Host::Domain("example.invalid".into()), 30303, peer_id);
        let mut config = PeersConfig::test().with_trusted_nodes(vec![trusted]);
        config.persisted_peers.push(PersistedPeerInfo {
            record: NodeRecord::new("10.0.0.1:30303".parse().unwrap(), peer_id),
            kind: PeerKind::Basic,
            fork_id: None,
            reputation: 0,
        });
        let manager = PeersManager::new(config);
        assert!(manager.trusted_peer_ids.contains(&peer_id));
        assert!(manager.peers.get(&peer_id).unwrap().is_trusted());
    }

    #[reth_concurrency::test]
    async fn test_unresolved_trusted_peer_inbound_then_resolved() {
        let peer_id = PeerId::random();
        let trusted = TrustedPeer::new(Host::Domain("example.invalid".into()), 30303, peer_id);
        let mut manager = PeersManager::new(
            PeersConfig::test().with_trusted_nodes(vec![trusted]).with_trusted_nodes_only(true),
        );

        let inbound = "10.0.0.1:41234".parse::<SocketAddr>().unwrap();
        assert!(manager.on_incoming_pending_session(inbound.ip()).is_ok());
        manager.on_incoming_session_established(peer_id, inbound);
        assert!(manager.peers.get(&peer_id).unwrap().is_trusted());

        let addr = "10.0.0.1:30303".parse::<SocketAddr>().unwrap();
        manager.on_resolved_peer(peer_id, NodeRecord::new(addr, peer_id));
        let peer = manager.peers.get(&peer_id).unwrap();
        assert!(peer.is_trusted());
        assert!(!peer.remove_after_disconnect);
        assert_eq!(peer.addr.tcp(), addr);
    }

    #[reth_concurrency::test]
    async fn test_removed_trusted_peer_ignores_late_resolution() {
        let peer_id = PeerId::random();
        let trusted = TrustedPeer {
            host: url::Host::Domain("example.invalid".to_string()),
            tcp_port: 30303,
            udp_port: 30303,
            id: peer_id,
        };

        let mut manager = PeersManager::default();
        manager.add_trusted_peer_node(trusted);
        manager.remove_peer_from_trusted_set(peer_id);

        let resolved = NodeRecord {
            address: "10.0.0.1".parse::<IpAddr>().unwrap(),
            tcp_port: 30303,
            udp_port: 30303,
            id: peer_id,
        };
        manager.on_resolved_peer(peer_id, resolved);

        assert!(!manager.peers.contains_key(&peer_id));
        assert!(!manager.trusted_peer_ids.contains(&peer_id));
    }

    #[reth_concurrency::test]
    async fn test_resolution_promotes_basic_trusted_peer() {
        let peer_id = PeerId::random();
        let trusted = TrustedPeer {
            host: url::Host::Domain("example.invalid".to_string()),
            tcp_port: 30303,
            udp_port: 30303,
            id: peer_id,
        };
        let addr = "10.0.0.1:30303".parse::<SocketAddr>().unwrap();

        let mut manager = PeersManager::default();
        manager.add_trusted_peer_node(trusted);
        manager.add_peer_kind(peer_id, Some(PeerKind::Basic), PeerAddr::from_tcp(addr), None);
        assert_eq!(manager.peers[&peer_id].kind, PeerKind::Basic);
        manager.on_resolved_peer(peer_id, NodeRecord::new(addr, peer_id));
        assert!(manager.peers[&peer_id].is_trusted());
    }

    #[reth_concurrency::test]
    async fn test_rotation_disconnects_eligible_peer() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        let peer = PeerId::random();
        let mut peers = PeersManager::new(
            PeersConfig::test()
                .with_max_outbound(1)
                .with_peer_rotation_interval(Some(Duration::from_millis(50))),
        );

        peers.add_peer(peer, PeerAddr::from_tcp(addr), None);
        match event!(peers) {
            PeerAction::PeerAdded(_) => {}
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }
        peers.on_active_outgoing_established(peer);

        set_connected_at(
            &mut peers,
            peer,
            reth_concurrency::sync::time::Instant::now() - Duration::from_secs(11 * 60),
        );

        time::sleep(Duration::from_millis(100)).await;

        match event!(peers) {
            PeerAction::Disconnect { peer_id, reason } => {
                assert_eq!(peer_id, peer);
                assert_eq!(reason, Some(DisconnectReason::UselessPeer));
            }
            _ => unreachable!(),
        }
    }

    #[reth_concurrency::test]
    async fn test_rotation_then_remove_uses_active_session_removal() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 7)), 8008);
        let peer = PeerId::random();
        let mut peers = PeersManager::new(
            PeersConfig::test()
                .with_max_outbound(1)
                .with_peer_rotation_interval(Some(Duration::from_millis(50))),
        );

        peers.add_peer(peer, PeerAddr::from_tcp(addr), None);
        match event!(peers) {
            PeerAction::PeerAdded(_) => {}
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }
        peers.on_active_outgoing_established(peer);
        set_connected_at(
            &mut peers,
            peer,
            reth_concurrency::sync::time::Instant::now() - Duration::from_secs(11 * 60),
        );

        time::sleep(Duration::from_millis(100)).await;

        match event!(peers) {
            PeerAction::Disconnect { peer_id, reason } => {
                assert_eq!(peer_id, peer);
                assert_eq!(reason, Some(DisconnectReason::UselessPeer));
            }
            _ => unreachable!(),
        }
        assert_eq!(peers.peers.get(&peer).unwrap().state, PeerConnectionState::Out);
        assert_eq!(peers.connection_info.num_outbound, 1);

        peers.remove_peer(peer);
        match event!(peers) {
            PeerAction::PeerRemoved(peer_id) => assert_eq!(peer_id, peer),
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Disconnect { peer_id, reason } => {
                assert_eq!(peer_id, peer);
                assert_eq!(reason, Some(DisconnectReason::DisconnectRequested));
            }
            _ => unreachable!(),
        }

        let p = peers.peers.get(&peer).unwrap();
        assert_eq!(p.state, PeerConnectionState::DisconnectingOut);
        assert!(p.remove_after_disconnect);
        assert_eq!(peers.connection_info.num_outbound, 1);

        peers.on_active_session_gracefully_closed(peer);
        assert_eq!(peers.connection_info.num_outbound, 0);
        assert!(!peers.peers.contains_key(&peer));
    }

    #[reth_concurrency::test]
    async fn test_rotation_skips_trusted_peers() {
        let _addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 3)), 8008);
        let peer = PeerId::random();
        let trusted = TrustedPeer {
            host: Host::Ipv4(Ipv4Addr::new(127, 0, 1, 3)),
            tcp_port: 8008,
            udp_port: 8008,
            id: peer,
        };
        let mut peers = PeersManager::new(
            PeersConfig::test()
                .with_max_outbound(1)
                .with_trusted_nodes(vec![trusted])
                .with_peer_rotation_interval(Some(Duration::from_millis(50))),
        );

        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }
        peers.on_active_outgoing_established(peer);
        set_connected_at(
            &mut peers,
            peer,
            reth_concurrency::sync::time::Instant::now() - Duration::from_secs(11 * 60),
        );

        time::sleep(Duration::from_millis(100)).await;

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending(), "trusted peer must not be rotated");
            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_rotation_skips_recently_connected_peers() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 4)), 8008);
        let peer = PeerId::random();
        let mut peers = PeersManager::new(
            PeersConfig::test()
                .with_max_outbound(1)
                .with_peer_rotation_interval(Some(Duration::from_millis(50))),
        );

        peers.add_peer(peer, PeerAddr::from_tcp(addr), None);
        match event!(peers) {
            PeerAction::PeerAdded(_) => {}
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }
        peers.on_active_outgoing_established(peer);

        time::sleep(Duration::from_millis(100)).await;

        poll_fn(|cx| {
            assert!(peers.poll(cx).is_pending(), "recently connected peer must not be rotated");
            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_rotation_skips_when_slots_available() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 5)), 8008);
        let peer = PeerId::random();
        let mut peers = PeersManager::new(
            PeersConfig::test()
                .with_max_outbound(2)
                .with_peer_rotation_interval(Some(Duration::from_millis(50))),
        );

        peers.add_peer(peer, PeerAddr::from_tcp(addr), None);
        match event!(peers) {
            PeerAction::PeerAdded(_) => {}
            _ => unreachable!(),
        }
        match event!(peers) {
            PeerAction::Connect { .. } => {}
            _ => unreachable!(),
        }
        peers.on_active_outgoing_established(peer);
        set_connected_at(
            &mut peers,
            peer,
            reth_concurrency::sync::time::Instant::now() - Duration::from_secs(11 * 60),
        );

        time::sleep(Duration::from_millis(100)).await;

        poll_fn(|cx| {
            assert!(
                peers.poll(cx).is_pending(),
                "rotation must not fire when outbound slots are available"
            );
            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_rotation_disconnects_inbound_peer() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 6)), 8008);
        let peer = PeerId::random();
        let mut peers = PeersManager::new(
            PeersConfig::test()
                .with_max_inbound(1)
                .with_peer_rotation_interval(Some(Duration::from_millis(50))),
        );

        assert!(peers.on_incoming_pending_session(addr.ip()).is_ok());
        peers.on_incoming_session_established(peer, addr);

        match event!(peers) {
            PeerAction::PeerAdded(_) => {}
            _ => unreachable!(),
        }

        set_connected_at(
            &mut peers,
            peer,
            reth_concurrency::sync::time::Instant::now() - Duration::from_secs(11 * 60),
        );

        time::sleep(Duration::from_millis(100)).await;

        match event!(peers) {
            PeerAction::Disconnect { peer_id, reason } => {
                assert_eq!(peer_id, peer);
                assert_eq!(reason, Some(DisconnectReason::UselessPeer));
            }
            _ => unreachable!(),
        }
    }

    // Ensures explicitly added peers are dialed right away, while discovered peers wait for the
    // next refill tick.
    #[reth_concurrency::test]
    async fn test_requested_peer_is_dialed_before_refill_tick() {
        let mut peers = PeersManager::new(PeersConfig {
            refill_slots_interval: Duration::from_secs(60),
            ..PeersConfig::test()
        });
        // consume the initial refill tick
        assert!(poll_now(&mut peers).is_pending());

        let discovered = PeerId::random();
        let discovered_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 1)), 8008);
        peers.add_peer(discovered, PeerAddr::from_tcp(discovered_addr), None);
        assert!(
            matches!(poll_now(&mut peers), Poll::Ready(PeerAction::PeerAdded(id)) if id == discovered)
        );
        assert!(poll_now(&mut peers).is_pending());

        let requested = PeerId::random();
        let requested_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 1, 2)), 8008);
        peers.handle().add_peer(requested, requested_addr);
        assert!(
            matches!(poll_now(&mut peers), Poll::Ready(PeerAction::PeerAdded(id)) if id == requested)
        );

        // the requested peer fills all free outbound slots, including one for the discovered peer
        let mut dialed = Vec::new();
        while let Poll::Ready(PeerAction::Connect { peer_id, .. }) = poll_now(&mut peers) {
            dialed.push(peer_id);
        }
        dialed.sort();
        let mut expected = vec![discovered, requested];
        expected.sort();
        assert_eq!(dialed, expected);
    }

    #[reth_concurrency::test]
    async fn test_revoke_trust_independent_of_peer_kind() {
        for kind in [None, Some(PeerKind::Basic), Some(PeerKind::Static), Some(PeerKind::Trusted)] {
            let mut peers = PeersManager::new(PeersConfig::test());
            let peer_id = PeerId::random();
            peers.add_trusted_peer_id(peer_id);
            if let Some(kind) = kind {
                peers.add_peer_kind(
                    peer_id,
                    Some(kind),
                    PeerAddr::from_tcp("127.0.0.1:8008".parse().unwrap()),
                    None,
                );
            }
            peers.remove_peer_from_trusted_set(peer_id);
            assert!(!peers.trusted_peer_ids.contains(&peer_id));
            assert_eq!(
                peers.peers.get(&peer_id).map(|peer| peer.kind),
                kind.map(|kind| if kind == PeerKind::Trusted { PeerKind::Basic } else { kind })
            );
            // Revocation also removes the administrative ban exemption.
            peers.ban_peer_by_admin(peer_id);
            assert!(peers.ban_list.is_banned_peer(&peer_id));
        }
    }

    #[reth_concurrency::test]
    async fn test_persisted_trust_controls_inbound_admission() {
        for kind in [PeerKind::Basic, PeerKind::Static, PeerKind::Trusted] {
            for trusted_only in [false, true] {
                let peer_id = PeerId::random();
                let addr = "127.0.0.1:8008".parse::<SocketAddr>().unwrap();
                let mut config = PeersConfig::test().with_trusted_nodes_only(trusted_only);
                config.connection_info.max_inbound = 0;
                config.persisted_peers.push(PersistedPeerInfo {
                    record: NodeRecord::new(addr, peer_id),
                    kind,
                    fork_id: None,
                    reputation: 0,
                });
                let mut peers = PeersManager::new(config);
                assert_eq!(peers.trusted_peer_ids.contains(&peer_id), kind.is_trusted());
                peers.connection_info.inc_pending_in();
                peers.on_incoming_session_established(peer_id, addr);
                if kind.is_trusted() {
                    assert!(peers.queued_actions.is_empty());
                    assert_eq!(peers.connection_info.num_inbound, 1);
                } else if trusted_only {
                    assert!(matches!(peers.queued_actions.pop_front(),
                        Some(PeerAction::DisconnectUntrustedIncoming { peer_id: id }) if id == peer_id));
                } else {
                    assert!(matches!(peers.queued_actions.pop_front(),
                        Some(PeerAction::Disconnect { peer_id: id, reason: Some(DisconnectReason::TooManyPeers) }) if id == peer_id));
                }
            }
        }
    }

    #[reth_concurrency::test]
    async fn test_filtered_persisted_peer_does_not_restore_trust() {
        let peer_id = PeerId::random();
        let mut config = PeersConfig::test();
        config.enforce_enr_fork_id = true;
        config.persisted_peers.push(PersistedPeerInfo {
            record: NodeRecord::new("127.0.0.1:8008".parse().unwrap(), peer_id),
            kind: PeerKind::Trusted,
            fork_id: None,
            reputation: 0,
        });
        let peers = PeersManager::new(config);
        assert!(!peers.trusted_peer_ids.contains(&peer_id));
        assert!(!peers.peers.contains_key(&peer_id));
    }
    #[reth_concurrency::test]
    async fn test_pending_dials_reserve_outbound_capacity() {
        for max_outbound in [0, 1, 3] {
            let mut peers = PeersManager::new(PeersConfig::test().with_max_outbound(max_outbound));
            let addr = PeerAddr::from_tcp("127.0.0.1:8008".parse().unwrap());
            for _ in 0..30 {
                peers.add_peer(PeerId::random(), addr, None);
            }
            peers.fill_outbound_slots();
            let dialed = peers
                .queued_actions
                .iter()
                .filter_map(|action| match action {
                    PeerAction::Connect { peer_id, .. } => Some(*peer_id),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(dialed.len(), max_outbound);
            peers.queued_actions.clear();
            for peer in dialed {
                peers.on_active_outgoing_established(peer);
                peers.fill_outbound_slots();
                assert!(peers.queued_actions.is_empty());
            }
            assert_eq!(peers.connection_info.num_outbound, max_outbound);
            assert_eq!(peers.connection_info.num_pending_out, 0);
        }
    }

    #[reth_concurrency::test]
    async fn test_surplus_outbound_completion() {
        for kind in [PeerKind::Basic, PeerKind::Trusted, PeerKind::Static] {
            let mut peers = PeersManager::new(PeersConfig::test().with_max_outbound(0));
            let peer = PeerId::random();
            let addr = PeerAddr::from_tcp("127.0.0.1:8008".parse().unwrap());
            peers.add_and_connect_kind(peer, kind, addr, None);
            peers.queued_actions.clear();
            peers.on_active_outgoing_established(peer);
            if kind == PeerKind::Basic {
                assert!(matches!(
                    peers.queued_actions.pop_front(),
                    Some(PeerAction::Disconnect {
                        peer_id,
                        reason: Some(DisconnectReason::TooManyPeers),
                    }) if peer_id == peer
                ));
            } else {
                assert!(peers.queued_actions.is_empty());
            }
            // The closing session releases the accounting reserved at establishment.
            peers.on_active_session_gracefully_closed(peer);
            assert_eq!(peers.connection_info.num_outbound, 0);
            assert_eq!(peers.connection_info.num_pending_out, 0);
        }
    }

    #[reth_concurrency::test]
    async fn test_surplus_outbound_preserves_id_trusted_peers() {
        for hostname in [false, true] {
            let mut peers = PeersManager::new(PeersConfig::test().with_max_outbound(0));
            let peer_id = PeerId::random();
            let addr = PeerAddr::from_tcp("127.0.0.1:8008".parse().unwrap());
            if hostname {
                peers.add_peer(peer_id, addr, None);
                peers.add_trusted_peer_node(TrustedPeer {
                    host: Host::Domain("example.invalid".to_string()),
                    tcp_port: 8008,
                    udp_port: 8008,
                    id: peer_id,
                });
            } else {
                peers.add_trusted_peer_id(peer_id);
            }
            peers.add_and_connect_kind(peer_id, PeerKind::Basic, addr, None);
            assert_eq!(peers.peers[&peer_id].kind, PeerKind::Basic);
            peers.queued_actions.clear();

            peers.on_active_outgoing_established(peer_id);

            assert!(peers.queued_actions.is_empty());
            assert_eq!(peers.num_outbound_connections(), 1);
            peers.on_active_session_gracefully_closed(peer_id);
            assert_eq!(peers.num_outbound_connections(), 0);
            assert_eq!(peers.num_pending_outbound_connections(), 0);
        }
    }

    #[reth_concurrency::test]
    async fn test_pending_outbound_cleanup_preserves_incoming_session() {
        let mut peers = PeersManager::new(PeersConfig::test());
        let peer_id = PeerId::random();
        let addr = "127.0.0.1:8008".parse::<SocketAddr>().unwrap();
        peers.add_and_connect_kind(peer_id, PeerKind::Basic, PeerAddr::from_tcp(addr), None);
        peers.on_incoming_pending_session(addr.ip()).unwrap();
        peers.on_incoming_session_established(peer_id, addr);
        let connected_at = peers.peers[&peer_id].connected_at;

        peers.on_outgoing_pending_session_gracefully_closed(&peer_id);

        assert_eq!(peers.peers[&peer_id].state, PeerConnectionState::In);
        assert_eq!(peers.peers[&peer_id].connected_at, connected_at);
        assert_eq!(peers.connection_info.num_inbound, 1);
        assert_eq!(peers.num_pending_outbound_connections(), 0);
    }

    #[reth_concurrency::test]
    async fn test_inbound_capacity_preserves_pending_outbound_and_trusted_exemption() {
        for trusted in [false, true] {
            let mut peers = PeersManager::new(PeersConfig::test().with_max_inbound(0));
            let peer_id = PeerId::random();
            let addr = "127.0.0.1:8008".parse().unwrap();
            peers.add_and_connect_kind(peer_id, PeerKind::Basic, PeerAddr::from_tcp(addr), None);
            if trusted {
                peers.add_trusted_peer_id(peer_id);
            }
            assert_eq!(peers.has_inbound_capacity(peer_id), trusted);
            assert_eq!(peers.peers[&peer_id].state, PeerConnectionState::PendingOut);
            assert_eq!(peers.connection_info.num_pending_out, 1);
        }
    }

    #[reth_concurrency::test]
    async fn test_incoming_without_inbound_slots_admits_up_to_trusted_count() {
        let mut peers = PeersManager::new(PeersConfig::test().with_max_inbound(0));
        // The cap is `max(trusted_peer_ids.len(), max_inbound)` and also counts trusted ids
        // without a peer entry.
        peers.add_trusted_peer(
            PeerId::random(),
            PeerAddr::from_tcp("127.0.0.1:8008".parse().unwrap()),
        );
        peers.add_trusted_peer_id(PeerId::random());

        for i in 1..=2 {
            assert!(peers.on_incoming_pending_session(Ipv4Addr::new(127, 0, 2, i).into()).is_ok());
        }
        assert_eq!(peers.connection_info.num_pending_in, 2);
        assert!(matches!(
            peers.on_incoming_pending_session(Ipv4Addr::new(127, 0, 2, 3).into()),
            Err(InboundConnectionError::ExceedsCapacity)
        ));
    }

    #[reth_concurrency::test]
    async fn test_unauthenticated_outbound_errors_do_not_ban_identity() {
        for error in [
            PendingSessionHandshakeError::Timeout,
            PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
                P2PStreamError::HandshakeError(P2PHandshakeError::Timeout),
            )),
            PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
                P2PStreamError::HandshakeError(P2PHandshakeError::NoResponse),
            )),
            PendingSessionHandshakeError::Ecies(ECIESErrorImpl::InvalidAckData.into()),
            PendingSessionHandshakeError::Ecies(ECIESErrorImpl::TagCheckDecryptFailed.into()),
            PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(P2PStreamError::Io(
                io::Error::other("invalid frame MAC"),
            ))),
        ] {
            let mut peers = PeersManager::new(PeersConfig::test());
            let peer_id = PeerId::random();
            let addr = "8.8.8.8:30303".parse::<SocketAddr>().unwrap();
            peers.add_and_connect_kind(peer_id, PeerKind::Basic, PeerAddr::from_tcp(addr), None);
            peers.queued_actions.clear();
            let reputation = peers.peers[&peer_id].reputation;
            for _ in 0..=peers.max_backoff_count + 1 {
                peers.add_and_connect_kind(
                    peer_id,
                    PeerKind::Basic,
                    PeerAddr::from_tcp(addr),
                    None,
                );
                peers.queued_actions.clear();
                peers.on_outgoing_pending_session_dropped(&addr, &peer_id, &error);
                assert_eq!(peers.peers[&peer_id].reputation, reputation);
            }
            let peer = &peers.peers[&peer_id];
            assert_eq!(peer.state, PeerConnectionState::Idle);
            assert_eq!(peer.reputation, reputation);
            assert_eq!(peer.severe_backoff_counter, 0);
            assert!(peer.backed_off);
            assert!(!peers.ban_list.is_banned_peer(&peer_id));
            assert!(matches!(
                peers.queued_actions.make_contiguous(),
                [PeerAction::RetryDiscovered(retried)] if *retried == peer_id
            ));
            assert_eq!(peers.connection_info.num_pending_out, 0);

            // Inbound errors remain attributable to the actual remote IP.
            if matches!(&error, PendingSessionHandshakeError::Ecies(_)) {
                peers.connection_info.inc_pending_in();
                peers.on_incoming_pending_session_dropped(addr, &error);
                assert!(peers.ban_list.is_banned_ip(&addr.ip()));
            }
        }
    }

    #[reth_concurrency::test]
    async fn test_unattributable_backoff_respects_maximum() {
        let mut config = PeersConfig::test();
        config.backoff_durations.low = Duration::from_secs(60);
        config.backoff_durations.max = Duration::from_secs(1);
        let mut peers = PeersManager::new(config);
        let peer_id = PeerId::random();
        let addr = "8.8.8.8:30303".parse::<SocketAddr>().unwrap();
        peers.add_and_connect_kind(peer_id, PeerKind::Basic, PeerAddr::from_tcp(addr), None);
        peers.peers.get_mut(&peer_id).unwrap().severe_backoff_counter = 3;
        let before = reth_concurrency::sync::time::Instant::now();
        peers.on_outgoing_pending_session_dropped(
            &addr,
            &peer_id,
            &PendingSessionHandshakeError::Timeout,
        );
        let after = reth_concurrency::sync::time::Instant::now();
        let until = peers.backed_off_peers[&peer_id];
        assert!(until >= before + Duration::from_secs(1));
        assert!(until <= after + Duration::from_secs(1));
        assert_eq!(peers.peers[&peer_id].severe_backoff_counter, 3);
    }

    #[reth_concurrency::test]
    async fn test_unauthenticated_dial_failures_escalate_backoff() {
        let mut config = PeersConfig::test();
        config.backoff_durations.low = Duration::from_secs(10);
        config.backoff_durations.max = Duration::from_secs(60 * 60);
        let addr = "8.8.8.8:30303".parse::<SocketAddr>().unwrap();
        let assert_backoff_after_failure = |peers: &mut PeersManager, peer_id: PeerId, secs| {
            peers.peers.get_mut(&peer_id).unwrap().state = PeerConnectionState::PendingOut;
            peers.connection_info.inc_pending_out();
            let remote_addr = peers.peers[&peer_id].addr.tcp();
            let before = reth_concurrency::sync::time::Instant::now();
            peers.on_outgoing_pending_session_dropped(
                &remote_addr,
                &peer_id,
                &PendingSessionHandshakeError::Timeout,
            );
            let after = reth_concurrency::sync::time::Instant::now();
            let until = peers.backed_off_peers[&peer_id];
            let backoff = Duration::from_secs(secs);
            assert!(until >= before + backoff && until <= after + backoff);
        };

        let mut peers = PeersManager::new(config.clone());
        let peer_id = PeerId::random();
        peers.add_peer_kind(peer_id, Some(PeerKind::Basic), PeerAddr::from_tcp(addr), None);
        assert_backoff_after_failure(&mut peers, peer_id, 10);
        assert_backoff_after_failure(&mut peers, peer_id, 20);
        assert_backoff_after_failure(&mut peers, peer_id, 30);
        let peer = &peers.peers[&peer_id];
        assert_eq!(peer.reputation, DEFAULT_REPUTATION);
        assert_eq!(peer.severe_backoff_counter, 0);

        // An established session resets the escalation.
        peers.peers.get_mut(&peer_id).unwrap().state = PeerConnectionState::PendingOut;
        peers.connection_info.inc_pending_out();
        peers.on_active_outgoing_established(peer_id);
        peers.on_active_session_gracefully_closed(peer_id);
        assert_backoff_after_failure(&mut peers, peer_id, 10);

        // A severe failure replaces the escalated backoff and clears the counter, so a later reset
        // can't shorten it.
        peers.peers.get_mut(&peer_id).unwrap().state = PeerConnectionState::PendingOut;
        peers.connection_info.inc_pending_out();
        peers.on_outgoing_connection_failure(
            &addr,
            &peer_id,
            &io::Error::new(io::ErrorKind::ConnectionRefused, ""),
        );
        assert_eq!(peers.peers[&peer_id].unauthenticated_dial_failures, 0);
        let until = peers.backed_off_peers[&peer_id];
        let other_addr = PeerAddr::from_tcp("1.1.1.1:30303".parse().unwrap());
        peers.add_peer_kind(peer_id, None, other_addr, None);
        assert_eq!(peers.backed_off_peers[&peer_id], until);
        peers.add_peer_kind(peer_id, None, PeerAddr::from_tcp(addr), None);
        assert_backoff_after_failure(&mut peers, peer_id, 10);

        // A new address resets the escalation and shortens the pending backoff.
        assert_backoff_after_failure(&mut peers, peer_id, 20);
        let new_addr = PeerAddr::from_tcp("8.8.4.4:30303".parse().unwrap());
        peers.add_peer_kind(peer_id, None, new_addr, None);
        assert!(
            peers.backed_off_peers[&peer_id] <=
                reth_concurrency::sync::time::Instant::now() + Duration::from_secs(10)
        );
        assert_eq!(peers.peers[&peer_id].unauthenticated_dial_failures, 0);

        // A late failure from the previous address isn't counted for the new one.
        peers.peers.get_mut(&peer_id).unwrap().state = PeerConnectionState::PendingOut;
        peers.connection_info.inc_pending_out();
        peers.on_outgoing_pending_session_dropped(
            &addr,
            &peer_id,
            &PendingSessionHandshakeError::Timeout,
        );
        assert_eq!(peers.peers[&peer_id].unauthenticated_dial_failures, 0);

        // So does becoming trusted.
        assert_backoff_after_failure(&mut peers, peer_id, 10);
        assert_backoff_after_failure(&mut peers, peer_id, 20);
        peers.add_trusted_peer_id(peer_id);
        assert!(
            peers.backed_off_peers[&peer_id] <=
                reth_concurrency::sync::time::Instant::now() + Duration::from_secs(10)
        );

        for (kind, trusted_id) in
            [(PeerKind::Static, false), (PeerKind::Trusted, false), (PeerKind::Basic, true)]
        {
            let mut peers = PeersManager::new(config.clone());
            let peer_id = PeerId::random();
            peers.add_peer_kind(peer_id, Some(kind), PeerAddr::from_tcp(addr), None);
            if trusted_id {
                // DNS-resolved trusted IDs keep their discovered kind.
                peers.trusted_peer_ids.insert(peer_id);
            }
            assert_backoff_after_failure(&mut peers, peer_id, 10);
            assert_backoff_after_failure(&mut peers, peer_id, 10);
        }
    }

    #[reth_concurrency::test]
    async fn test_dns_trusted_ids_bypass_outbound_capacity() {
        for register_first in [false, true] {
            let mut peers = PeersManager::new(PeersConfig::test().with_max_outbound(0));
            let peer_id = PeerId::random();
            let addr = "127.0.0.1:30303".parse::<SocketAddr>().unwrap();
            let trusted =
                TrustedPeer::new(Host::Domain("trusted.invalid".into()), addr.port(), peer_id);
            if register_first {
                peers.add_trusted_peer_node(trusted.clone());
            }
            peers.add_peer(peer_id, PeerAddr::from_tcp(addr), None);
            if !register_first {
                peers.add_trusted_peer_node(trusted);
            }
            assert_eq!(peers.peers[&peer_id].kind, PeerKind::Trusted);
            peers.queued_actions.clear();
            peers.fill_outbound_slots();
            assert!(
                matches!(peers.queued_actions.pop_front(), Some(PeerAction::Connect { peer_id: id, remote_addr }) if id == peer_id && remote_addr == addr)
            );
            assert!(peers.queued_actions.is_empty());
        }
    }

    #[reth_concurrency::test]
    async fn test_trusted_bypass_respects_shared_dial_limit() {
        let mut peers = PeersManager::new(
            PeersConfig::test().with_max_outbound(1).with_max_concurrent_dials(1),
        );
        let addr = "127.0.0.1:30303".parse().unwrap();
        let basic = PeerId::random();
        peers.add_peer(basic, PeerAddr::from_tcp(addr), None);
        peers.fill_outbound_slots();
        assert_eq!(peers.connection_info.num_pending_out, 1);
        for _ in 0..2 {
            peers.add_trusted_peer(PeerId::random(), PeerAddr::from_tcp(addr));
        }
        peers.queued_actions.clear();
        peers.fill_outbound_slots();
        assert!(peers.queued_actions.is_empty());
        peers.on_active_outgoing_established(basic);
        peers.fill_outbound_slots();
        assert!(
            matches!(peers.queued_actions.pop_front(), Some(PeerAction::Connect { peer_id, .. }) if peers.peers[&peer_id].is_trusted())
        );
        assert!(peers.queued_actions.is_empty());
        assert_eq!(peers.connection_info.num_pending_out, 1);
        assert_eq!(peers.connection_info.num_outbound, 1);
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_preserves_trust_on_rediscovery() {
        for persisted in [false, true] {
            let blocked = NodeRecord::new("10.0.0.1:30303".parse().unwrap(), PeerId::random());
            let allowed = NodeRecord::new("192.168.1.1:30303".parse().unwrap(), blocked.id);
            let mut config = PeersConfig::test()
                .with_ip_filter(IpFilter::from_cidr_string("192.168.0.0/16").unwrap());
            if persisted {
                config.persisted_peers.push(PersistedPeerInfo {
                    kind: PeerKind::Trusted,
                    ..PersistedPeerInfo::from_node_record(blocked)
                });
            } else {
                config.trusted_nodes.push(blocked.into());
            }
            let mut peers = PeersManager::new(config);
            assert!(peers.peers.is_empty());
            assert!(peers.trusted_peer_ids.contains(&blocked.id));
            peers.add_peer(blocked.id, PeerAddr::from_tcp(blocked.tcp_addr()), None);
            assert!(peers.peers.is_empty());

            peers.add_peer(allowed.id, PeerAddr::from_tcp(allowed.tcp_addr()), None);
            assert_eq!(peers.peers[&allowed.id].kind, PeerKind::Trusted);
            peers.apply_reputation_change(&allowed.id, ReputationChangeKind::Timeout);
            assert_eq!(peers.peers[&allowed.id].reputation, DEFAULT_REPUTATION);
            peers.remove_peer(allowed.id);
            assert!(peers.peers.contains_key(&allowed.id));
            assert_eq!(peers.persistable_peers().next().unwrap().kind, PeerKind::Trusted);

            peers.remove_peer_from_trusted_set(allowed.id);
            peers.remove_peer(allowed.id);
            peers.add_peer(allowed.id, PeerAddr::from_tcp(allowed.tcp_addr()), None);
            assert_eq!(peers.peers[&allowed.id].kind, PeerKind::Basic);
        }
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_preserves_trust_with_startup_fallback() {
        for persisted_trust in [false, true] {
            for persisted_fallback in [false, true] {
                let blocked = NodeRecord::new("10.0.0.1:30303".parse().unwrap(), PeerId::random());
                let allowed = NodeRecord::new("192.168.1.1:30303".parse().unwrap(), blocked.id);
                let mut config = PeersConfig::test()
                    .with_ip_filter(IpFilter::from_cidr_string("192.168.0.0/16").unwrap());
                if persisted_trust {
                    config.persisted_peers.push(PersistedPeerInfo {
                        kind: PeerKind::Trusted,
                        ..PersistedPeerInfo::from_node_record(blocked)
                    });
                } else {
                    config.trusted_nodes.push(blocked.into());
                }
                if persisted_fallback {
                    config.persisted_peers.push(PersistedPeerInfo::from_node_record(allowed));
                } else {
                    config.basic_nodes.insert(allowed);
                }
                let peers = PeersManager::new(config);
                assert_eq!(peers.peers.len(), 1);
                assert!(peers.trusted_peer_ids.contains(&allowed.id));
                assert_eq!(peers.peers[&allowed.id].kind, PeerKind::Trusted);
                assert_eq!(peers.peers[&allowed.id].addr.tcp(), allowed.tcp_addr());
            }
        }
    }

    #[reth_concurrency::test]
    async fn test_ip_filter_startup_ipv6_and_allowed_metadata() {
        for kind in [PeerKind::Basic, PeerKind::Static, PeerKind::Trusted] {
            let allowed = NodeRecord::new("[2001:db8::1]:30303".parse().unwrap(), PeerId::random());
            let blocked = NodeRecord::new("[2001:db9::1]:30303".parse().unwrap(), PeerId::random());
            let fork_id = ForkId { hash: ForkHash([1, 2, 3, 4]), next: 0 };
            let mut config = PeersConfig::test()
                .with_ip_filter(IpFilter::from_cidr_string("2001:db8::/32").unwrap());
            config.persisted_peers = [allowed, blocked]
                .into_iter()
                .map(|record| PersistedPeerInfo {
                    record,
                    kind,
                    fork_id: Some(fork_id),
                    reputation: 10,
                })
                .collect();
            let mut peers = PeersManager::new(config);
            assert_eq!(peers.peers.len(), 1);
            assert_eq!(peers.trusted_peer_ids.contains(&blocked.id), kind.is_trusted());
            assert_eq!(
                peers.persistable_peers().collect::<Vec<_>>(),
                [PersistedPeerInfo {
                    record: allowed,
                    kind,
                    fork_id: Some(fork_id),
                    reputation: 10,
                }]
            );
            peers.fill_outbound_slots();
            assert!(
                matches!(peers.queued_actions.pop_front(), Some(PeerAction::Connect { peer_id, remote_addr })
                if peer_id == allowed.id && remote_addr == allowed.tcp_addr())
            );
            assert!(peers.queued_actions.is_empty());
        }
    }

    #[reth_concurrency::test]
    async fn test_temporary_peer_removed_after_dropped_session() {
        let mut peers = PeersManager::new(PeersConfig::test());
        let inbound = PeerId::random();
        let socket_addr = "5.6.7.8:40404".parse().unwrap();
        assert!(peers.on_incoming_pending_session(IpAddr::V4(Ipv4Addr::new(5, 6, 7, 8))).is_ok());
        peers.on_incoming_session_established(inbound, socket_addr);
        assert!(peers.peers[&inbound].remove_after_disconnect);
        // its source port is not a listening endpoint, so it is not saved
        let persisted =
            |peers: &PeersManager, id| peers.persistable_peers().any(|peer| peer.record.id == id);
        assert!(!persisted(&peers, inbound));

        peers.on_active_session_dropped(
            &socket_addr,
            &inbound,
            &EthStreamError::P2PStreamError(P2PStreamError::Disconnected(
                DisconnectReason::TooManyPeers,
            )),
        );
        assert!(!peers.peers.contains_key(&inbound));

        // unless it is trusted by id, so the trust survives a restart
        let trusted = PeerId::random();
        assert!(peers.on_incoming_pending_session(IpAddr::V4(Ipv4Addr::new(5, 6, 7, 9))).is_ok());
        peers.on_incoming_session_established(trusted, "5.6.7.9:40404".parse().unwrap());
        peers.add_trusted_peer_id(trusted);
        assert!(persisted(&peers, trusted));
    }

    #[reth_concurrency::test]
    async fn test_peer_added_as_static_is_kept() {
        let mut peers = PeersManager::new(PeersConfig::test());
        let addr = PeerAddr::from_tcp("5.6.7.8:30303".parse().unwrap());

        // an inbound peer, once the operator supplies its listening endpoint
        let inbound = PeerId::random();
        assert!(peers.on_incoming_pending_session(IpAddr::V4(Ipv4Addr::new(5, 6, 7, 8))).is_ok());
        peers.on_incoming_session_established(inbound, "5.6.7.8:40404".parse().unwrap());
        peers.add_and_connect_kind(inbound, PeerKind::Static, addr, None);
        assert!(peers.persistable_peers().any(|peer| peer.record.id == inbound));

        // a peer removed while it was dialed, then added again before the dial fails
        let dialed = PeerId::random();
        peers.add_and_connect_kind(dialed, PeerKind::Basic, addr, None);
        peers.remove_peer(dialed);
        peers.add_and_connect_kind(dialed, PeerKind::Static, addr, None);
        peers.on_outgoing_connection_failure(
            &addr.tcp(),
            &dialed,
            &io::Error::new(io::ErrorKind::ConnectionRefused, ""),
        );
        assert!(peers.peers[&dialed].is_static());

        // but not one already being disconnected, whose removal was reported
        peers.remove_peer(inbound);
        peers.add_and_connect_kind(inbound, PeerKind::Static, addr, None);
        peers.on_active_session_gracefully_closed(inbound);
        assert!(!peers.peers.contains_key(&inbound));
    }

    #[reth_concurrency::test]
    async fn test_skipped_persisted_peers_reserve_no_capacity() {
        let rows = 10_000;
        let mut config = PeersConfig::test();
        config.enforce_enr_fork_id = true;
        // records without a fork id are skipped when the fork id is enforced
        config.persisted_peers = (0..rows)
            .map(|_| {
                PersistedPeerInfo::from_node_record(NodeRecord::new(
                    "1.2.3.4:30303".parse().unwrap(),
                    PeerId::random(),
                ))
            })
            .collect();

        let peers = PeersManager::new(config);
        assert!(peers.peers.is_empty());
        assert!(peers.peers.capacity() < rows);
    }

    #[reth_concurrency::test]
    async fn test_peer_removed_while_dialed() {
        let mut peers = PeersManager::new(PeersConfig::test());
        let addr = "5.6.7.8:30303".parse::<SocketAddr>().unwrap();

        let closed = PeerId::random();
        peers.add_and_connect_kind(closed, PeerKind::Basic, PeerAddr::from_tcp(addr), None);
        peers.remove_peer(closed);
        peers.queued_actions.clear();
        peers.on_outgoing_pending_session_gracefully_closed(&closed);
        assert!(matches!(
            peers.queued_actions.pop_front(),
            Some(PeerAction::PeerRemoved(peer_id)) if peer_id == closed
        ));

        let timed_out = PeerId::random();
        peers.add_and_connect_kind(timed_out, PeerKind::Basic, PeerAddr::from_tcp(addr), None);
        peers.remove_peer(timed_out);
        peers.on_outgoing_pending_session_dropped(
            &addr,
            &timed_out,
            &PendingSessionHandshakeError::Timeout,
        );

        let established = PeerId::random();
        peers.add_and_connect_kind(established, PeerKind::Basic, PeerAddr::from_tcp(addr), None);
        peers.remove_peer(established);
        peers.queued_actions.clear();
        peers.on_active_outgoing_established(established);
        assert_eq!(peers.peers[&established].state, PeerConnectionState::DisconnectingOut);
        assert!(matches!(
            peers.queued_actions.pop_front(),
            Some(PeerAction::Disconnect {
                peer_id,
                reason: Some(DisconnectReason::DisconnectRequested),
            }) if peer_id == established
        ));
        peers.on_active_session_gracefully_closed(established);

        assert!(peers.peers.is_empty());
        assert_eq!(peers.num_pending_outbound_connections(), 0);
        assert_eq!(peers.num_outbound_connections(), 0);
    }
}
