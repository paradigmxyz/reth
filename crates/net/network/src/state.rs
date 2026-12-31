//! Keeps track of the state of the network.

use crate::{
    cache::LruCache,
    discovery::{AddrTrust, Discovery, QueuedDiscoveryEvent},
    fetch::{BlockResponseOutcome, FetchAction, NewPeerInfo, StateFetcher},
    message::{BlockRequest, NewBlockMessage, PeerResponse, PeerResponseResult},
    peers::{PeerAction, PeersManager},
    session::BlockRangeInfo,
    FetchClient,
};
use alloy_consensus::BlockHeader;
use alloy_primitives::{
    map::{FbBuildHasher, HashMap},
    B256,
};
use reth_eth_wire::{
    BlockHashNumber, Capabilities, DisconnectReason, EthNetworkPrimitives, EthVersion,
    GetReceipts70, NetworkPrimitives, NewBlockHashes, NewBlockPayload, UnifiedStatus,
};
use reth_ethereum_forks::ForkId;
use reth_network_api::{DiscoveredEvent, DiscoveryEvent, PeerRequest, PeerRequestSender};
use reth_network_p2p::{error::RequestError, receipts::client::ReceiptsResponse};
use reth_network_peers::PeerId;
use reth_network_types::{PeerAddr, PeerKind};
use reth_primitives_traits::Block;
use std::{
    collections::VecDeque,
    fmt,
    net::{IpAddr, SocketAddr},
    ops::Deref,
    sync::{
        atomic::{AtomicU64, AtomicUsize},
        Arc,
    },
    task::{Context, Poll},
};
use tokio::sync::{mpsc::error::TrySendError, oneshot};
use tracing::{debug, trace};

/// Cache limit of blocks to keep track of for a single peer.
const PEER_BLOCK_CACHE_LIMIT: u32 = 512;

/// Wrapper type for the [`BlockNumReader`] trait.
pub(crate) struct BlockNumReader(Box<dyn reth_storage_api::BlockNumReader>);

impl BlockNumReader {
    /// Create a new instance with the given reader.
    pub fn new(reader: impl reth_storage_api::BlockNumReader + 'static) -> Self {
        Self(Box::new(reader))
    }
}

impl fmt::Debug for BlockNumReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockNumReader").field("inner", &"<dyn BlockNumReader>").finish()
    }
}

impl Deref for BlockNumReader {
    type Target = Box<dyn reth_storage_api::BlockNumReader>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// The [`NetworkState`] keeps track of the state of all peers in the network.
///
/// This includes:
///   - [`Discovery`]: manages the discovery protocol, essentially a stream of discovery updates
///   - [`PeersManager`]: keeps track of connected peers and issues new outgoing connections
///     depending on the configured capacity.
///   - [`StateFetcher`]: streams download request (received from outside via channel) which are
///     then send to the session of the peer.
///
/// This type is also responsible for responding for received request.
#[derive(Debug)]
pub struct NetworkState<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// All active peers and their state.
    active_peers: HashMap<PeerId, ActivePeer<N>, FbBuildHasher<64>>,
    /// The response receivers for currently active requests, at most one per active peer.
    ///
    /// Separate from the active peers, because few of them have a request in flight once synced.
    pending_responses: HashMap<PeerId, PeerResponse<N>, FbBuildHasher<64>>,
    /// Manages connections to peers.
    peers_manager: PeersManager,
    /// Buffered messages until polled.
    queued_messages: VecDeque<StateAction<N>>,
    /// The client type that can interact with the chain.
    ///
    /// This type is used to fetch the block number after we established a session and received the
    /// [`UnifiedStatus`] block hash.
    client: BlockNumReader,
    /// Network discovery.
    discovery: Discovery,
    /// The type that handles requests.
    ///
    /// The fetcher streams `RLPx` related requests on a per-peer basis to this type. This type
    /// will then queue in the request and notify the fetcher once the result has been
    /// received.
    state_fetcher: StateFetcher<N>,
}

impl<N: NetworkPrimitives> NetworkState<N> {
    /// Create a new state instance with the given params
    pub(crate) fn new(
        client: BlockNumReader,
        discovery: Discovery,
        peers_manager: PeersManager,
        num_active_peers: Arc<AtomicUsize>,
    ) -> Self {
        let state_fetcher = StateFetcher::new(peers_manager.handle(), num_active_peers);
        Self {
            active_peers: Default::default(),
            pending_responses: Default::default(),
            peers_manager,
            queued_messages: Default::default(),
            client,
            discovery,
            state_fetcher,
        }
    }

    /// Returns mutable access to the [`PeersManager`]
    pub(crate) const fn peers_mut(&mut self) -> &mut PeersManager {
        &mut self.peers_manager
    }

    /// Returns mutable access to the [`Discovery`]
    pub(crate) const fn discovery_mut(&mut self) -> &mut Discovery {
        &mut self.discovery
    }

    /// Returns access to the [`PeersManager`]
    pub(crate) const fn peers(&self) -> &PeersManager {
        &self.peers_manager
    }

    /// Returns a new [`FetchClient`]
    pub(crate) fn fetch_client(&self) -> FetchClient<N> {
        self.state_fetcher.client()
    }

    /// How many peers we're currently connected to.
    pub fn num_active_peers(&self) -> usize {
        self.active_peers.len()
    }

    /// Event hook for an activated session for the peer.
    ///
    /// Returns `Ok` if the session is valid, returns an `Err` if the session is not accepted and
    /// should be rejected.
    pub(crate) fn on_session_activated(&mut self, activation: SessionActivation<N>) {
        let SessionActivation {
            peer,
            capabilities,
            version,
            status,
            request_tx,
            timeout,
            range_info,
            supports_snap,
        } = activation;

        debug_assert!(!self.active_peers.contains_key(&peer), "Already connected; not possible");

        // Use the block number from the peer's status (eth/69+) if available,
        // otherwise fall back to a local lookup by hash.
        let block_number = status.latest_block.unwrap_or_else(|| {
            self.client.block_number(status.blockhash).ok().flatten().unwrap_or_default()
        });
        self.state_fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: status.blockhash,
            best_number: block_number,
            capabilities: Arc::clone(&capabilities),
            timeout,
            range_info,
            supports_snap,
        });

        self.active_peers.insert(
            peer,
            ActivePeer {
                best_hash: status.blockhash,
                version,
                request_tx,
                blocks: LruCache::new(PEER_BLOCK_CACHE_LIMIT),
            },
        );
    }

    /// Event hook for a disconnected session for the given peer.
    ///
    /// This will remove the peer from the available set of peers and close all inflight requests.
    pub(crate) fn on_session_closed(&mut self, peer: PeerId) {
        self.active_peers.remove(&peer);
        self.pending_responses.remove(&peer);
        self.state_fetcher.on_session_closed(&peer);
    }

    /// Starts propagating the new block to peers that haven't reported the block yet.
    ///
    /// This is supposed to be invoked after the block was validated.
    ///
    /// > It then sends the block to a small fraction of connected peers (usually the square root of
    /// > the total number of peers) using the `NewBlock` message.
    ///
    /// See also <https://github.com/ethereum/devp2p/blob/master/caps/eth.md>
    pub(crate) fn announce_new_block(&mut self, msg: NewBlockMessage<N::NewBlockPayload>) {
        // send a `NewBlock` message to a fraction of the connected peers (square root of the total
        // number of peers)
        let num_propagate = (self.active_peers.len() as f64).sqrt() as u64 + 1;

        let number = msg.block.block().header().number();
        let mut count = 0;

        // Shuffle to propagate to a random sample of peers on every block announcement
        let mut peers: Vec<_> = self.active_peers.iter_mut().collect();
        crate::shuffle_peers(&mut peers);

        for (peer_id, peer) in peers {
            if peer.blocks.contains(&msg.hash) {
                // skip peers which already reported the block
                continue
            }

            // Queue a `NewBlock` message for the peer
            if count < num_propagate {
                self.queued_messages
                    .push_back(StateAction::NewBlock { peer_id: *peer_id, block: msg.clone() });

                // update peer block info
                if self.state_fetcher.update_peer_block(peer_id, msg.hash, number) {
                    peer.best_hash = msg.hash;
                }

                // mark the block as seen by the peer
                peer.blocks.insert(msg.hash);

                count += 1;
            }

            if count >= num_propagate {
                break
            }
        }
    }

    /// Completes the block propagation process started in [`NetworkState::announce_new_block()`]
    /// but sending `NewBlockHash` broadcast to all peers that haven't seen it yet.
    pub(crate) fn announce_new_block_hash(&mut self, msg: NewBlockMessage<N::NewBlockPayload>) {
        let number = msg.block.block().header().number();
        let hashes = NewBlockHashes(vec![BlockHashNumber { hash: msg.hash, number }]);
        for (peer_id, peer) in &mut self.active_peers {
            if peer.blocks.contains(&msg.hash) {
                // skip peers which already reported the block
                continue
            }

            if self.state_fetcher.update_peer_block(peer_id, msg.hash, number) {
                peer.best_hash = msg.hash;
            }

            self.queued_messages.push_back(StateAction::NewBlockHashes {
                peer_id: *peer_id,
                hashes: hashes.clone(),
            });
        }
    }

    /// Updates the block information for the peer.
    pub(crate) fn update_peer_block(&mut self, peer_id: &PeerId, hash: B256, number: u64) {
        if let Some(peer) = self.active_peers.get_mut(peer_id) {
            peer.best_hash = hash;
        }
        self.state_fetcher.update_peer_block(peer_id, hash, number);
    }

    /// Invoked when a new [`ForkId`] is activated.
    pub(crate) fn update_fork_id(&self, fork_id: ForkId) {
        self.discovery.update_fork_id(fork_id)
    }

    /// Invoked after a `NewBlock` message was received by the peer.
    ///
    /// This will keep track of blocks we know a peer has
    pub(crate) fn on_new_block(&mut self, peer_id: PeerId, hash: B256) {
        // Mark the blocks as seen
        if let Some(peer) = self.active_peers.get_mut(&peer_id) {
            peer.blocks.insert(hash);
        }
    }

    /// Invoked for a `NewBlockHashes` broadcast message.
    pub(crate) fn on_new_block_hashes(&mut self, peer_id: PeerId, hashes: Vec<BlockHashNumber>) {
        // Mark the blocks as seen
        if let Some(peer) = self.active_peers.get_mut(&peer_id) {
            peer.blocks.extend(hashes.into_iter().map(|b| b.hash));
        }
    }

    /// Bans the [`IpAddr`] in the discovery service.
    pub(crate) fn ban_ip_discovery(&self, ip: IpAddr) {
        trace!(target: "net", ?ip, "Banning discovery");
        self.discovery.ban_ip(ip, self.peers_manager.ban_duration())
    }

    /// Bans the [`PeerId`] and [`IpAddr`] in the discovery service.
    pub(crate) fn ban_discovery(&self, peer_id: PeerId, ip: IpAddr) {
        trace!(target: "net", ?peer_id, ?ip, "Banning discovery");
        self.discovery.ban(peer_id, ip, self.peers_manager.ban_duration())
    }

    /// Marks the given peer as trusted.
    pub(crate) fn add_trusted_peer_id(&mut self, peer_id: PeerId) {
        self.peers_manager.add_trusted_peer_id(peer_id)
    }

    /// Adds a trusted peer that may use a hostname, with periodic DNS re-resolution.
    pub(crate) fn add_trusted_peer_node(&mut self, trusted: reth_network_peers::TrustedPeer) {
        self.peers_manager.add_trusted_peer_node(trusted)
    }

    /// Adds a peer and its address with the given kind to the peerset and dials it if there's an
    /// outbound slot.
    pub(crate) fn add_peer_kind(
        &mut self,
        peer_id: PeerId,
        kind: Option<PeerKind>,
        addr: PeerAddr,
    ) {
        self.peers_manager.add_requested_peer(peer_id, kind, addr)
    }

    /// Connects a peer and its address with the given kind
    pub(crate) fn add_and_connect(&mut self, peer_id: PeerId, kind: PeerKind, addr: PeerAddr) {
        self.peers_manager.add_and_connect_kind(peer_id, kind, addr, None)
    }

    /// Removes a peer and its address with the given kind from the peerset.
    pub(crate) fn remove_peer_kind(&mut self, peer_id: PeerId, kind: PeerKind) {
        match kind {
            PeerKind::Basic | PeerKind::Static => self.peers_manager.remove_peer(peer_id),
            PeerKind::Trusted => self.peers_manager.remove_peer_from_trusted_set(peer_id),
        }
    }

    /// Event hook for events received from the discovery service.
    fn on_discovery_event(&mut self, event: QueuedDiscoveryEvent) {
        let QueuedDiscoveryEvent { event, trust } = event;
        match event {
            DiscoveryEvent::NewNode(DiscoveredEvent::EventQueued { peer_id, addr, fork_id }) => {
                self.queued_messages.push_back(StateAction::DiscoveredNode {
                    peer_id,
                    addr,
                    fork_id,
                    trust,
                });
            }
            DiscoveryEvent::EnrForkId(record, fork_id) => {
                let peer_id = record.id;
                let tcp_addr = record.tcp_addr();
                if tcp_addr.port() == 0 {
                    return
                }
                let udp_addr = record.udp_addr();
                let addr = PeerAddr::new(tcp_addr, Some(udp_addr));
                self.queued_messages.push_back(StateAction::DiscoveredEnrForkId {
                    peer_id,
                    addr,
                    fork_id,
                });
            }
        }
    }

    /// Event hook for new actions derived from the peer management set.
    fn on_peer_action(&mut self, action: PeerAction) {
        match action {
            PeerAction::Connect { peer_id, remote_addr } => {
                self.queued_messages.push_back(StateAction::Connect { peer_id, remote_addr });
            }
            PeerAction::Disconnect { peer_id, reason } => {
                self.state_fetcher.on_pending_disconnect(&peer_id);
                self.queued_messages.push_back(StateAction::Disconnect { peer_id, reason });
            }
            PeerAction::DisconnectBannedIncoming { peer_id } |
            PeerAction::DisconnectUntrustedIncoming { peer_id } => {
                self.state_fetcher.on_pending_disconnect(&peer_id);
                self.queued_messages.push_back(StateAction::Disconnect { peer_id, reason: None });
            }
            PeerAction::DiscoveryBanPeerId { peer_id, ip_addr } => {
                self.ban_discovery(peer_id, ip_addr)
            }
            PeerAction::DiscoveryBanIp { ip_addr } => self.ban_ip_discovery(ip_addr),
            PeerAction::PeerAdded(peer_id) => {
                self.queued_messages.push_back(StateAction::PeerAdded(peer_id))
            }
            PeerAction::PeerRemoved(peer_id) => {
                self.queued_messages.push_back(StateAction::PeerRemoved(peer_id))
            }
            PeerAction::RetryDiscovered(peer_id) => {
                // Only an unproven IP is ignored for the known one. A proven address that the peer
                // doesn't have was rejected, e.g. for its fork ID.
                if let Some((addr, AddrTrust::Port)) = self.discovery.discovered_addr(&peer_id) {
                    self.peers_manager.add_discovered_peer(peer_id, addr, None, AddrTrust::Port);
                }
            }
            PeerAction::BanPeer { .. } | PeerAction::UnBanPeer { .. } => {}
        }
    }

    /// Sends The message to the peer's session and queues in a response.
    ///
    /// Caution: this will replace an already pending response. It's the responsibility of the
    /// caller to select the peer.
    fn handle_block_request(&mut self, peer_id: PeerId, request: BlockRequest) {
        if let Some(peer) = self.active_peers.get(&peer_id) {
            let (request, response) = match request {
                BlockRequest::GetBlockHeaders(request) => {
                    let (response, rx) = oneshot::channel();
                    let request = PeerRequest::GetBlockHeaders { request, response };
                    let response = PeerResponse::BlockHeaders { response: rx };
                    (request, response)
                }
                BlockRequest::GetBlockBodies(request) => {
                    let (response, rx) = oneshot::channel();
                    let request = PeerRequest::GetBlockBodies { request, response };
                    let response = PeerResponse::BlockBodies { response: rx };
                    (request, response)
                }
                BlockRequest::GetBlockAccessLists(request) => {
                    let (response, rx) = oneshot::channel();
                    let request = PeerRequest::GetBlockAccessLists { request, response };
                    let response = PeerResponse::BlockAccessLists { response: rx };
                    (request, response)
                }
                BlockRequest::GetReceipts(request) => {
                    if peer.version >= EthVersion::Eth70 {
                        let (response, rx) = oneshot::channel();
                        let request = PeerRequest::GetReceipts70 {
                            request: GetReceipts70 {
                                first_block_receipt_index: 0,
                                block_hashes: request.0,
                            },
                            response,
                        };
                        let response = PeerResponse::Receipts70 { response: rx };
                        (request, response)
                    } else if peer.version == EthVersion::Eth69 {
                        let (response, rx) = oneshot::channel();
                        let request = PeerRequest::GetReceipts69 { request, response };
                        let response = PeerResponse::Receipts69 { response: rx };
                        (request, response)
                    } else {
                        let (response, rx) = oneshot::channel();
                        let request = PeerRequest::GetReceipts { request, response };
                        let response = PeerResponse::Receipts { response: rx };
                        (request, response)
                    }
                }
                BlockRequest::GetSnap(request) => {
                    let (response, rx) = oneshot::channel();
                    let request = PeerRequest::GetSnap { request: *request, response };
                    let response = PeerResponse::Snap { response: rx };
                    (request, response)
                }
            };
            // A dropped request would read as a closed session, although this one is only busy.
            if let Err(TrySendError::Full(request)) =
                peer.request_tx.to_session_tx.try_send(request)
            {
                request.send_err_response(RequestError::ConnectionDropped);
            }
            self.pending_responses.insert(peer_id, response);
        }
    }

    /// Handle the outcome of processed response, for example directly queue another request.
    fn on_block_response_outcome(&mut self, outcome: BlockResponseOutcome) {
        match outcome {
            BlockResponseOutcome::Request(peer, request) => {
                self.handle_block_request(peer, request);
            }
            BlockResponseOutcome::BadResponse(peer, reputation_change) => {
                self.peers_manager.apply_reputation_change(&peer, reputation_change);
            }
        }
    }

    /// Invoked when received a response from a connected peer.
    ///
    /// Delegates the response result to the fetcher which may return an outcome specific
    /// instruction that needs to be handled in [`Self::on_block_response_outcome`]. This could be
    /// a follow-up request or an instruction to slash the peer's reputation.
    fn on_eth_response(&mut self, peer: PeerId, resp: PeerResponseResult<N>) {
        let outcome = match resp {
            PeerResponseResult::BlockHeaders(res) => {
                self.state_fetcher.on_block_headers_response(peer, res)
            }
            PeerResponseResult::BlockBodies(res) => {
                self.state_fetcher.on_block_bodies_response(peer, res)
            }
            PeerResponseResult::Receipts(res) => {
                // Legacy eth/66-68: strip bloom filters and wrap in ReceiptsResponse
                let normalized = res.map(|blocks| {
                    let receipts = blocks
                        .into_iter()
                        .map(|block_receipts| {
                            block_receipts.into_iter().map(|rwb| rwb.receipt).collect()
                        })
                        .collect();
                    ReceiptsResponse::new(receipts)
                });
                self.state_fetcher.on_receipts_response(peer, normalized)
            }
            PeerResponseResult::Receipts69(res) => {
                let normalized = res.map(ReceiptsResponse::new);
                self.state_fetcher.on_receipts_response(peer, normalized)
            }
            PeerResponseResult::Receipts70(res) => {
                let normalized = res.map(ReceiptsResponse::from);
                self.state_fetcher.on_receipts_response(peer, normalized)
            }
            PeerResponseResult::BlockAccessLists(res) => {
                self.state_fetcher.on_block_access_lists_response(peer, res)
            }
            PeerResponseResult::Snap(res) => self.state_fetcher.on_snap_response(peer, res),
            _ => None,
        };

        if let Some(outcome) = outcome {
            self.on_block_response_outcome(outcome);
        }
    }

    /// Returns the request channel for the peer's active session, if any.
    pub(crate) fn session_requests(
        &self,
        peer_id: &PeerId,
    ) -> Option<&PeerRequestSender<PeerRequest<N>>> {
        self.active_peers.get(peer_id).map(|peer| &peer.request_tx)
    }

    /// Advances the state
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<StateAction<N>> {
        loop {
            // drain buffered messages
            if let Some(message) = self.queued_messages.pop_front() {
                return Poll::Ready(message)
            }

            while let Poll::Ready(discovery) = self.discovery.poll(cx) {
                self.on_discovery_event(discovery);
            }

            while let Poll::Ready(action) = self.state_fetcher.poll(cx) {
                match action {
                    FetchAction::BlockRequest { peer_id, request } => {
                        self.handle_block_request(peer_id, request)
                    }
                }
            }

            let mut responded = false;
            loop {
                // need to buffer results here to make borrow checker happy
                let mut closed_sessions = Vec::new();
                let mut received_responses = Vec::new();

                // poll all pending responses and keep those that aren't ready yet
                self.pending_responses.retain(|id, response| {
                    let Poll::Ready(res) = response.poll(cx) else { return true };
                    // check if the error is due to a closed channel to the session
                    if res.err().is_some_and(|err| err.is_channel_closed()) {
                        debug!(
                            target: "net",
                            ?id,
                            "Request canceled, response channel from session closed."
                        );
                        // if the channel is closed, this means the peer session is also
                        // closed, in which case we can invoke the
                        // [Self::on_closed_session]
                        // immediately, preventing followup requests and propagate the
                        // connection dropped error
                        closed_sessions.push(*id);
                    } else {
                        received_responses.push((*id, res));
                    }
                    false
                });

                responded |= !closed_sessions.is_empty() || !received_responses.is_empty();

                for peer in closed_sessions {
                    self.on_session_closed(peer)
                }

                if received_responses.is_empty() {
                    break;
                }

                for (peer_id, resp) in received_responses {
                    self.on_eth_response(peer_id, resp);
                }
            }

            // poll peer manager
            while let Poll::Ready(action) = self.peers_manager.poll(cx) {
                self.on_peer_action(action);
            }

            // We need to poll again in case we have received any responses because they may have
            // triggered follow-up requests, or left a queued request without the peer it waited
            // for.
            if self.queued_messages.is_empty() && !responded {
                return Poll::Pending
            }
        }
    }
}

/// Tracks the state of a Peer with an active Session.
///
/// For example known blocks,so we can decide what to announce.
#[derive(Debug)]
pub(crate) struct ActivePeer<N: NetworkPrimitives> {
    /// Best block of the peer.
    pub(crate) best_hash: B256,
    /// The negotiated eth protocol version of the session.
    pub(crate) version: EthVersion,
    /// A communication channel directly to the session task.
    pub(crate) request_tx: PeerRequestSender<PeerRequest<N>>,
    /// Blocks we know the peer has.
    pub(crate) blocks: LruCache<B256>,
}

/// Everything [`NetworkState::on_session_activated`] needs to register a newly established
/// session.
pub(crate) struct SessionActivation<N: NetworkPrimitives> {
    /// The remote peer's identifier.
    pub(crate) peer: PeerId,
    /// The capabilities the peer announced.
    pub(crate) capabilities: Arc<Capabilities>,
    /// The negotiated eth protocol version of the session.
    pub(crate) version: EthVersion,
    /// The `Status` message the peer sent during the `eth` handshake.
    pub(crate) status: Arc<UnifiedStatus>,
    /// A communication channel directly to the session task.
    pub(crate) request_tx: PeerRequestSender<PeerRequest<N>>,
    /// The maximum time the session waits for a response from the peer.
    pub(crate) timeout: Arc<AtomicU64>,
    /// The range info for the peer.
    pub(crate) range_info: Option<BlockRangeInfo>,
    /// Whether the connection negotiated `snap/2` and can serve [`PeerRequest::GetSnap`].
    pub(crate) supports_snap: bool,
}

/// Message variants triggered by the [`NetworkState`]
#[derive(Debug)]
pub(crate) enum StateAction<N: NetworkPrimitives> {
    /// Dispatch a `NewBlock` message to the peer
    NewBlock {
        /// Target of the message
        peer_id: PeerId,
        /// The `NewBlock` message
        block: NewBlockMessage<N::NewBlockPayload>,
    },
    NewBlockHashes {
        /// Target of the message
        peer_id: PeerId,
        /// `NewBlockHashes` message to send to the peer.
        hashes: NewBlockHashes,
    },
    /// Create a new connection to the given node.
    Connect { remote_addr: SocketAddr, peer_id: PeerId },
    /// Disconnect an existing connection
    Disconnect {
        peer_id: PeerId,
        /// Why the disconnect was initiated
        reason: Option<DisconnectReason>,
    },
    /// Retrieved a [`ForkId`] from the peer via ENR request, See <https://eips.ethereum.org/EIPS/eip-868>
    DiscoveredEnrForkId {
        peer_id: PeerId,
        /// The address of the peer.
        addr: PeerAddr,
        /// The reported [`ForkId`] by this peer.
        fork_id: ForkId,
    },
    /// A new node was found through the discovery, possibly with a `ForkId`
    DiscoveredNode {
        peer_id: PeerId,
        addr: PeerAddr,
        fork_id: Option<ForkId>,
        /// How much of `addr` may replace the one of a known peer.
        trust: AddrTrust,
    },
    /// A peer was added
    PeerAdded(PeerId),
    /// A peer was dropped
    PeerRemoved(PeerId),
}

#[cfg(test)]
mod tests {
    use crate::{
        discovery::{AddrTrust, Discovery},
        fetch::StateFetcher,
        peers::PeersManager,
        state::{BlockNumReader, NetworkState, SessionActivation},
        PeerRequest, PendingSessionHandshakeError,
    };
    use alloy_consensus::Header;
    use alloy_primitives::B256;
    use futures::FutureExt;
    use reth_eth_wire::{
        snap::{ByteCodesMessage, GetByteCodesMessage},
        BlockBodies, Capabilities, Capability, EthNetworkPrimitives, EthVersion,
    };
    use reth_ethereum_primitives::BlockBody;
    use reth_network_api::PeerRequestSender;
    use reth_network_p2p::{
        bodies::client::BodiesClient,
        error::RequestError,
        snap::client::{SnapClient, SnapResponse},
    };
    use reth_network_peers::{NodeRecord, PeerId};
    use reth_network_types::PeerAddr;
    use reth_storage_api::noop::NoopProvider;
    use std::{
        future::poll_fn,
        io,
        sync::{atomic::AtomicU64, Arc},
        task::Context,
    };
    use test_case::test_case;
    use tokio::sync::mpsc;
    use tokio_stream::{wrappers::ReceiverStream, StreamExt};

    /// Returns a testing instance of the [`NetworkState`].
    fn state() -> NetworkState<EthNetworkPrimitives> {
        let peers = PeersManager::default();
        let handle = peers.handle();
        NetworkState {
            active_peers: Default::default(),
            pending_responses: Default::default(),
            peers_manager: Default::default(),
            queued_messages: Default::default(),
            client: BlockNumReader(Box::new(NoopProvider::default())),
            discovery: Discovery::noop(),
            state_fetcher: StateFetcher::new(handle, Default::default()),
        }
    }

    fn capabilities() -> Arc<Capabilities> {
        Arc::new(vec![Capability::from(EthVersion::Eth67)].into())
    }

    // tests that ongoing requests are answered with connection dropped if the session that received
    // that request is drops the request object.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_dropped_active_session() {
        let mut state = state();
        let client = state.fetch_client();

        let peer_id = PeerId::random();
        let (tx, session_rx) = mpsc::channel(1);
        let peer_tx = PeerRequestSender::new(peer_id, tx);

        state.on_session_activated(SessionActivation {
            peer: peer_id,
            capabilities: capabilities(),
            version: EthVersion::Eth67,
            status: Arc::default(),
            request_tx: peer_tx,
            timeout: Arc::new(AtomicU64::new(1)),
            range_info: None,
            supports_snap: false,
        });

        assert!(state.active_peers.contains_key(&peer_id));

        let body = BlockBody { ommers: vec![Header::default()], ..Default::default() };

        let body_response = body.clone();

        // this mimics an active session that receives the requests from the state
        reth_concurrency::_async::task::spawn(async move {
            let mut stream = ReceiverStream::new(session_rx);
            let resp = stream.next().await.unwrap();
            match resp {
                PeerRequest::GetBlockBodies { response, .. } => {
                    response.send(Ok(BlockBodies(vec![body_response]))).unwrap();
                }
                _ => unreachable!(),
            }

            // wait for the next request, then drop
            let _resp = stream.next().await.unwrap();
        });

        // spawn the state as future
        reth_concurrency::_async::task::spawn(async move {
            loop {
                poll_fn(|cx| state.poll(cx)).await;
            }
        });

        // send requests to the state via the client
        let (peer, bodies) = client.get_block_bodies(vec![B256::random()]).await.unwrap().split();
        assert_eq!(peer, peer_id);
        assert_eq!(bodies, vec![body]);

        let resp = client.get_block_bodies(vec![B256::random()]).await;
        assert!(resp.is_err());
        assert_eq!(resp.unwrap_err(), RequestError::ConnectionDropped);
    }

    // The session is only busy, so the request it has no place for fails without losing the peer.
    #[reth_concurrency::test]
    async fn a_full_session_channel_fails_the_request_and_keeps_the_peer() {
        let mut state = state();
        let client = state.fetch_client();
        let peer = PeerId::random();
        let (tx, mut session) = mpsc::channel(1);
        let taken = tx.clone().try_reserve_owned().unwrap();
        state.on_session_activated(SessionActivation {
            peer,
            capabilities: capabilities(),
            version: EthVersion::Eth67,
            status: Arc::default(),
            request_tx: PeerRequestSender::new(peer, tx),
            timeout: Arc::new(AtomicU64::new(1)),
            range_info: None,
            supports_snap: false,
        });
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let rejected = client.get_block_bodies(vec![B256::ZERO]);
        assert!(state.poll(&mut cx).is_pending());
        assert_eq!(rejected.now_or_never().unwrap().unwrap_err(), RequestError::ConnectionDropped);

        // Once the session has room again, the peer takes the next request.
        drop(taken);
        let _next = client.get_block_bodies(vec![B256::ZERO]);
        assert!(state.poll(&mut cx).is_pending());
        assert!(matches!(session.try_recv(), Ok(PeerRequest::GetBlockBodies { .. })));
    }

    // A held request has no waker of its own, so the response that ends its wait must dispatch it.
    #[test_case(true; "answers empty")]
    #[test_case(false; "disconnects")]
    #[reth_concurrency::test]
    async fn a_held_snap_request_is_sent_when_the_awaited_peer(answers: bool) {
        let mut state = state();
        let client = state.fetch_client();
        let mut sessions = Vec::new();
        for _ in 0..2 {
            let peer = PeerId::random();
            let (tx, session_rx) = mpsc::channel(1);
            state.on_session_activated(SessionActivation {
                peer,
                capabilities: capabilities(),
                version: EthVersion::Eth67,
                status: Arc::default(),
                request_tx: PeerRequestSender::new(peer, tx),
                timeout: Arc::new(AtomicU64::new(1)),
                range_info: None,
                supports_snap: true,
            });
            sessions.push(session_rx);
        }
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let request = || {
            client.get_byte_codes(GetByteCodesMessage {
                request_id: 1,
                hashes: vec![],
                response_bytes: 0,
            })
        };
        let answer_empty = |request| {
            let PeerRequest::GetSnap { response, .. } = request else {
                panic!("not a snap request")
            };
            let empty = ByteCodesMessage { request_id: 1, codes: vec![] };
            response.send(Ok(SnapResponse::ByteCodes(empty))).unwrap();
        };

        // The first peer asked answers empty, so the second one gets the request.
        let _first = request();
        assert!(state.poll(&mut cx).is_pending());
        if sessions[0].is_empty() {
            sessions.swap(0, 1);
        }
        answer_empty(sessions[0].try_recv().unwrap());
        assert!(state.poll(&mut cx).is_pending());
        let awaited = sessions[1].try_recv().unwrap();
        let _held = request();
        assert!(state.poll(&mut cx).is_pending());
        assert!(sessions[0].is_empty());

        if answers {
            answer_empty(awaited);
        } else {
            drop(awaited);
        }
        assert!(state.poll(&mut cx).is_pending());

        // No better peer is left, so the one that failed first is asked again.
        assert!(matches!(sessions[0].try_recv(), Ok(PeerRequest::GetSnap { .. })));
    }

    // The response channel of a closed session must not end the peer's next session.
    #[reth_concurrency::test]
    async fn a_reconnected_peer_outlives_the_request_of_its_closed_session() {
        let mut state = state();
        let client = state.fetch_client();
        let peer = PeerId::random();
        let activate = |state: &mut NetworkState<_>| {
            let (tx, session) = mpsc::channel(1);
            state.on_session_activated(SessionActivation {
                peer,
                capabilities: capabilities(),
                version: EthVersion::Eth67,
                status: Arc::default(),
                request_tx: PeerRequestSender::new(peer, tx),
                timeout: Arc::new(AtomicU64::new(1)),
                range_info: None,
                supports_snap: false,
            });
            session
        };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());

        let mut closed = activate(&mut state);
        let _response = client.get_block_bodies(vec![B256::ZERO]);
        assert!(state.poll(&mut cx).is_pending());
        let request = closed.try_recv().unwrap();
        state.on_session_closed(peer);

        let _session = activate(&mut state);
        drop(request);
        assert!(state.poll(&mut cx).is_pending());
        assert!(state.active_peers.contains_key(&peer));
    }

    // A new IP that was ignored while the dials worked is used once one doesn't reach the peer.
    #[reth_concurrency::test]
    async fn a_failed_dial_moves_the_peer_to_its_discovered_address() {
        let old = NodeRecord::new("10.0.0.1:30303".parse().unwrap(), PeerId::random());
        let new = NodeRecord::new("10.0.0.2:30303".parse().unwrap(), old.id);
        for (timed_out, trust, expected) in [
            (false, AddrTrust::Port, new),
            (true, AddrTrust::Port, new),
            (true, AddrTrust::Endpoint, old),
        ] {
            let mut state = state();
            state.discovery = Discovery::noop_with_node(new, trust);
            state.peers_manager.add_and_connect(old.id, PeerAddr::from_tcp(old.tcp_addr()), None);

            if timed_out {
                state.peers_manager.on_outgoing_pending_session_dropped(
                    &old.tcp_addr(),
                    &old.id,
                    &PendingSessionHandshakeError::Timeout,
                );
            } else {
                state.peers_manager.on_outgoing_connection_failure(
                    &old.tcp_addr(),
                    &old.id,
                    &io::Error::from(io::ErrorKind::ConnectionRefused),
                );
            }

            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            while state.poll(&mut cx).is_ready() {}
            let (record, _) = state.peers_manager.peer_by_id(old.id).unwrap();
            assert_eq!(record.tcp_addr(), expected.tcp_addr(), "{timed_out} {trust:?}");
        }
    }
}
