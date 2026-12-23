//! Fetch data from the network.

mod client;

pub use client::FetchClient;

use crate::{eth_requests::SOFT_RESPONSE_LIMIT, message::BlockRequest, session::BlockRangeInfo};
use alloy_primitives::B256;
use alloy_rlp::Encodable;
use futures::StreamExt;
use reth_concurrency::_async::time::Instant;
use reth_eth_wire::{
    snap::SnapProtocolMessage, BlockAccessLists, Capabilities, EthNetworkPrimitives, EthVersion,
    GetBlockAccessLists, GetBlockBodies, GetBlockHeaders, GetReceipts, NetworkPrimitives,
};
use reth_network_api::test_utils::PeersHandle;
use reth_network_p2p::{
    block_access_lists::client::BalRequirement,
    error::{EthResponseValidator, PeerRequestResult, RequestError, RequestResult},
    headers::client::HeadersRequest,
    priority::Priority,
    receipts::client::ReceiptsResponse,
    snap::client::SnapResponse,
};
use reth_network_peers::PeerId;
use reth_network_types::{session::config::INITIAL_REQUEST_TIMEOUT, ReputationChangeKind};
use std::{
    collections::{HashMap, VecDeque},
    ops::RangeInclusive,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
};
use tokio::sync::{
    mpsc::{self, UnboundedSender},
    oneshot,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

/// Maximum number of concurrent Snap requests to one peer.
///
/// At most [`MAX_INFLIGHT_SNAP_STATE_RANGES`] of them are account or storage ranges.
const MAX_INFLIGHT_SNAP_REQUESTS: usize = 4;

/// Maximum number of account and storage ranges among a peer's concurrent Snap requests.
///
/// A serving peer runs one range per requester and queues one more, so the second starts as soon
/// as the first is served. It answers any further range empty, which the snap client reads as the
/// root being unavailable.
const MAX_INFLIGHT_SNAP_STATE_RANGES: usize = 2;

/// A `snap/2` response leaving part of its request unserved is likely bad below this fraction of
/// the byte budget. The margin covers servers estimating sizes loosely, and bounds how much a peer
/// serving small pages can slow a download.
const MIN_PARTIAL_SNAP_RESPONSE_DIVISOR: u64 = 8;

type InflightHeadersRequest<H> = Request<HeadersRequest, PeerRequestResult<Vec<H>>>;
type InflightBodiesRequest<B> = Request<(), PeerRequestResult<Vec<B>>>;
type InflightReceiptsRequest<R> = Request<(), PeerRequestResult<ReceiptsResponse<R>>>;
type InflightBlockAccessListsRequest = Request<(), PeerRequestResult<BlockAccessLists>>;

/// Manages data fetching operations.
///
/// This type is hooked into the staged sync pipeline and delegates download request to available
/// peers and sends the response once ready.
///
/// This type maintains a list of connected peers that are available for requests.
#[derive(Debug)]
pub struct StateFetcher<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Currently active [`GetBlockHeaders`] requests
    inflight_headers_requests: HashMap<PeerId, InflightHeadersRequest<N::BlockHeader>>,
    /// Currently active [`GetBlockBodies`] requests
    inflight_bodies_requests: HashMap<PeerId, InflightBodiesRequest<N::BlockBody>>,
    /// Currently active [`GetBlockAccessLists`] requests
    inflight_bals_requests: HashMap<PeerId, InflightBlockAccessListsRequest>,
    /// Currently active `GetReceipts` requests
    inflight_receipts_requests: HashMap<PeerId, InflightReceiptsRequest<N::Receipt>>,
    /// Currently active `snap/2` requests and the peers that recently failed one
    snap_requests: SnapRequests,
    /// The list of _available_ peers for requests.
    peers: HashMap<PeerId, Peer>,
    /// The handle to the peers manager
    peers_handle: PeersHandle,
    /// Number of active peer sessions the node's currently handling.
    num_active_peers: Arc<AtomicUsize>,
    /// Requests queued for processing
    queued_requests: VecDeque<DownloadRequest<N>>,
    /// Receiver for new incoming download requests
    download_requests_rx: UnboundedReceiverStream<DownloadRequest<N>>,
    /// Sender for download requests, used to detach a [`FetchClient`]
    download_requests_tx: UnboundedSender<DownloadRequest<N>>,
}

// === impl StateSyncer ===

impl<N: NetworkPrimitives> StateFetcher<N> {
    pub(crate) fn new(peers_handle: PeersHandle, num_active_peers: Arc<AtomicUsize>) -> Self {
        let (download_requests_tx, download_requests_rx) = mpsc::unbounded_channel();
        Self {
            inflight_headers_requests: Default::default(),
            inflight_bodies_requests: Default::default(),
            inflight_bals_requests: Default::default(),
            inflight_receipts_requests: Default::default(),
            snap_requests: Default::default(),
            peers: Default::default(),
            peers_handle,
            num_active_peers,
            queued_requests: Default::default(),
            download_requests_rx: UnboundedReceiverStream::new(download_requests_rx),
            download_requests_tx,
        }
    }

    /// Invoked when connected to a new peer.
    pub(crate) fn new_active_peer(&mut self, peer: NewPeerInfo) {
        let NewPeerInfo {
            peer_id,
            best_hash,
            best_number,
            capabilities,
            timeout,
            range_info,
            supports_snap,
        } = peer;
        self.peers.insert(
            peer_id,
            Peer {
                state: PeerState::Idle,
                best_hash,
                best_number,
                capabilities,
                timeout,
                last_bad_response: None,
                range_info,
                supports_snap,
            },
        );
    }

    /// Removes the peer from the peer list, after which it is no longer available for future
    /// requests.
    ///
    /// Invoked when an active session was closed.
    ///
    /// This cancels also inflight request and sends an error to the receiver.
    pub(crate) fn on_session_closed(&mut self, peer: &PeerId) {
        self.peers.remove(peer);
        if let Some(req) = self.inflight_headers_requests.remove(peer) {
            let _ = req.response.send(Err(RequestError::ConnectionDropped));
        }
        if let Some(req) = self.inflight_bodies_requests.remove(peer) {
            let _ = req.response.send(Err(RequestError::ConnectionDropped));
        }
        if let Some(req) = self.inflight_bals_requests.remove(peer) {
            let _ = req.response.send(Err(RequestError::ConnectionDropped));
        }
        if let Some(req) = self.inflight_receipts_requests.remove(peer) {
            let _ = req.response.send(Err(RequestError::ConnectionDropped));
        }
        for req in self.snap_requests.remove_peer(peer) {
            let _ = req.response.send(Err(RequestError::ConnectionDropped));
        }
    }

    /// Updates the block information for the peer.
    ///
    /// Returns `true` if this a newer block
    pub(crate) fn update_peer_block(&mut self, peer_id: &PeerId, hash: B256, number: u64) -> bool {
        if let Some(peer) = self.peers.get_mut(peer_id) &&
            number > peer.best_number
        {
            peer.best_hash = hash;
            peer.best_number = number;
            return true
        }
        false
    }

    /// Invoked when an active session is about to be disconnected.
    pub(crate) fn on_pending_disconnect(&mut self, peer_id: &PeerId) {
        if let Some(peer) = self.peers.get_mut(peer_id) {
            peer.state = PeerState::Closing;
        }
    }

    /// Returns the best peer with capacity for the request.
    ///
    /// Prefers a usable last response, then better history coverage for the request, then a
    /// lower timeout. If all eligible peers are flagged, the one flagged longest ago wins.
    fn next_best_peer(&self, requirement: BestPeerRequirements) -> Option<PeerId> {
        // Filter out peers without capacity or the required capabilities.
        let mut available = self.peers.iter().filter(|(_, peer)| self.has_room(peer, &requirement));

        let mut best_peer = available.next()?;

        for maybe_better in available {
            // Prefer a usable response. If every eligible peer is flagged, retry the one
            // flagged longest ago so peers that catch up get another chance.
            if maybe_better.1.last_bad_response < best_peer.1.last_bad_response {
                best_peer = maybe_better;
                continue
            }
            if maybe_better.1.last_bad_response > best_peer.1.last_bad_response {
                continue
            }

            // replace best peer if this peer meets the requirements better
            if maybe_better.1.is_better(best_peer.1, &requirement) {
                best_peer = maybe_better;
                continue
            }

            // A lower timeout only breaks ties between peers with equal range quality.
            if maybe_better.1.timeout() < best_peer.1.timeout() &&
                !best_peer.1.is_better(maybe_better.1, &requirement)
            {
                best_peer = maybe_better;
            }
        }

        Some(*best_peer.0)
    }

    /// Returns whether any connected peer can serve BAL requests.
    fn has_eth71_peer(&self) -> bool {
        self.peers.values().any(|peer| {
            !matches!(peer.state, PeerState::Closing) &&
                peer.capabilities.supports_eth_at_least(&EthVersion::Eth71)
        })
    }

    /// Returns whether `peer` is finishing its `snap/2` requests for a queued download it can
    /// serve, which needs it idle.
    ///
    /// Such a peer takes no more `snap/2` requests, since it only becomes idle once all of them
    /// are answered.
    fn is_draining(&self, peer: &Peer) -> bool {
        !peer.state.is_idle() &&
            self.queued_requests
                .iter()
                .any(|req| !req.is_snap() && peer.satisfies(&req.best_peer_requirements()))
    }

    /// Returns whether `peer` can take the request now.
    fn has_room(&self, peer: &Peer, requirement: &BestPeerRequirements) -> bool {
        peer.can_request(requirement) && !self.is_draining(peer)
    }

    /// Returns whether a `snap/2` request should stay queued because every peer with room for it
    /// recently failed one and a peer that has not is only busy.
    ///
    /// The busy peer answers or times out within [`INITIAL_REQUEST_TIMEOUT`]. Older failures don't
    /// count, so peers that caught up are asked again.
    fn awaits_busy_snap_peer(&self, requirement: &BestPeerRequirements) -> bool {
        let mut awaits = false;
        for (peer_id, peer) in self.peers.iter().filter(|(_, peer)| peer.supports_snap) {
            if matches!(peer.state, PeerState::Closing) ||
                self.snap_requests.failed_recently(peer_id)
            {
                continue
            }
            if self.has_room(peer, requirement) {
                return false
            }
            awaits = true;
        }
        awaits
    }

    /// Returns which queued `snap/2` requests stay queued for a busy peer.
    fn held_snap_requests(&self) -> HeldSnapRequests {
        if !self.queued_requests.iter().any(|req| req.is_snap()) {
            return HeldSnapRequests::default()
        }
        HeldSnapRequests {
            state_ranges: self.awaits_busy_snap_peer(&BestPeerRequirements::SnapStateRange),
            others: self.awaits_busy_snap_peer(&BestPeerRequirements::SupportsSnap),
        }
    }

    /// Returns the next action to return
    fn poll_action(&mut self) -> PollAction {
        let held = self.held_snap_requests();
        let Some(request) = std::iter::from_fn(|| {
            // Requests waiting for a busy peer keep their place without blocking those behind.
            let next = self
                .queued_requests
                .iter()
                .position(|req| req.is_canceled() || !held.contains(req))?;
            self.queued_requests.remove(next)
        })
        .find(|req| !req.is_canceled()) else {
            return PollAction::NoRequests
        };
        let Some(peer_id) = self.next_best_peer(request.best_peer_requirements()) else {
            // Optional BAL/snap requests can lose their capable peer while queued; complete them
            // instead of waiting for future peer churn.
            if self.should_fail_fast(&request) {
                request.send_err_response(RequestError::UnsupportedCapability);
            } else {
                // no peer matches this request's requirements; requeue at the back so other
                // queued requests get a chance on the next poll instead of head-of-line blocking.
                self.queued_requests.push_back(request);
            }
            return PollAction::NoPeersAvailable
        };

        let request = self.prepare_block_request(peer_id, request);

        PollAction::Ready(FetchAction::BlockRequest { peer_id, request })
    }

    /// Advance the state the syncer
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<FetchAction> {
        // drain buffered actions first
        loop {
            if let PollAction::Ready(action) = self.poll_action() {
                return Poll::Ready(action)
            }
            let mut received = false;

            loop {
                // poll incoming requests
                match self.download_requests_rx.poll_next_unpin(cx) {
                    Poll::Ready(Some(request)) => {
                        // Optional BAL/snap requests should not wait for future peer churn if no
                        // connected peer can serve them right now.
                        if self.should_fail_fast(&request) {
                            request.send_err_response(RequestError::UnsupportedCapability);
                            continue
                        }
                        received = true;

                        match request.get_priority() {
                            Priority::High => {
                                // find first normal request and queue before it; add this request
                                // to the back of the high-priority queue
                                let pos = self
                                    .queued_requests
                                    .iter()
                                    .position(|req| req.is_normal_priority())
                                    .unwrap_or(0);
                                self.queued_requests.insert(pos, request);
                            }
                            Priority::Normal => {
                                self.queued_requests.push_back(request);
                            }
                        }
                    }
                    Poll::Ready(None) => {
                        unreachable!("channel can't close")
                    }
                    Poll::Pending => break,
                }
            }

            // Only new requests are worth another round, the rest wait for the next poll.
            if !received {
                return Poll::Pending
            }
        }
    }

    /// Returns whether any connected peer negotiated `snap/2`.
    fn has_snap_peer(&self) -> bool {
        self.peers
            .values()
            .any(|peer| !matches!(peer.state, PeerState::Closing) && peer.supports_snap)
    }

    /// Returns `true` if `request` cannot be served by any currently connected peer and should
    /// fail immediately instead of waiting for future peer churn.
    fn should_fail_fast(&self, request: &DownloadRequest<N>) -> bool {
        (request.is_optional_bal() && !self.has_eth71_peer()) ||
            (request.is_snap() && !self.has_snap_peer())
    }

    /// Handles a new request to a peer.
    ///
    /// Caution: this assumes the peer exists and has capacity for this request.
    fn prepare_block_request(&mut self, peer_id: PeerId, req: DownloadRequest<N>) -> BlockRequest {
        // update the peer's state
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            debug_assert!(peer.can_request(&req.best_peer_requirements()));
            if let PeerState::GetSnap { inflight, state_ranges } = &mut peer.state &&
                req.is_snap()
            {
                *inflight += 1;
                *state_ranges += req.is_snap_state_range() as usize;
            } else {
                peer.state = req.peer_state();
            }
        }

        self.prepare_inflight_block_request(peer_id, req)
    }

    /// Tracks an inflight request and converts it into a peer request.
    fn prepare_inflight_block_request(
        &mut self,
        peer_id: PeerId,
        req: DownloadRequest<N>,
    ) -> BlockRequest {
        match req {
            DownloadRequest::GetBlockHeaders { request, response, .. } => {
                let inflight = Request { request: request.clone(), response };
                self.inflight_headers_requests.insert(peer_id, inflight);
                let HeadersRequest { start, limit, direction } = request;
                BlockRequest::GetBlockHeaders(GetBlockHeaders {
                    start_block: start,
                    limit,
                    skip: 0,
                    direction,
                })
            }
            DownloadRequest::GetBlockBodies { request, response, .. } => {
                let inflight = Request { request: (), response };
                self.inflight_bodies_requests.insert(peer_id, inflight);
                BlockRequest::GetBlockBodies(GetBlockBodies(request))
            }
            DownloadRequest::GetBlockAccessLists { request, response, .. } => {
                let inflight = Request { request: (), response };
                self.inflight_bals_requests.insert(peer_id, inflight);
                BlockRequest::GetBlockAccessLists(GetBlockAccessLists(request))
            }
            DownloadRequest::GetReceipts { request, response, .. } => {
                let inflight = Request { request: (), response };
                self.inflight_receipts_requests.insert(peer_id, inflight);
                BlockRequest::GetReceipts(GetReceipts(request))
            }
            DownloadRequest::GetSnap { request, response, .. } => {
                let inflight = InflightSnapRequest {
                    request: request.clone(),
                    response,
                    sent: Instant::now(),
                };
                self.snap_requests.inflight.entry(peer_id).or_default().push_back(inflight);
                BlockRequest::GetSnap(Box::new(request))
            }
        }
    }

    /// Returns the first non-canceled queued request the peer can serve.
    ///
    /// This is an immediate scheduling shortcut after a successful response. It skips queued
    /// requests whose hard requirements do not match this peer and held `snap/2` requests, leaving
    /// them for the regular peer selection path.
    ///
    /// Caution: this expects that the peer is _not_ closed.
    fn followup_request(&mut self, peer_id: PeerId) -> Option<BlockResponseOutcome> {
        let peer = self.peers.get(&peer_id)?;
        if self.is_draining(peer) {
            return None
        }
        let held = self.held_snap_requests();
        let req_idx = self.queued_requests.iter().position(|req| {
            // Find the first queued request this peer can serve within its capacity.
            !req.is_canceled() &&
                !held.contains(req) &&
                peer.can_request(&req.best_peer_requirements())
        })?;
        let req = self.queued_requests.remove(req_idx).expect("valid request index");
        let req = self.prepare_block_request(peer_id, req);
        Some(BlockResponseOutcome::Request(peer_id, req))
    }

    /// Called on a `GetBlockHeaders` response from a peer.
    ///
    /// This delegates the response and returns a [`BlockResponseOutcome`] to either queue in a
    /// direct followup request or get the peer reported if the response was a
    /// [`EthResponseValidator::reputation_change_err`]
    pub(crate) fn on_block_headers_response(
        &mut self,
        peer_id: PeerId,
        res: RequestResult<Vec<N::BlockHeader>>,
    ) -> Option<BlockResponseOutcome> {
        let is_error = res.is_err();
        let maybe_reputation_change = res.reputation_change_err();

        let resp = self.inflight_headers_requests.remove(&peer_id);

        let is_likely_bad_response =
            resp.as_ref().is_some_and(|r| res.is_likely_bad_headers_response(&r.request));

        if let Some(resp) = resp {
            // delegate the response
            let _ = resp.response.send(res.map(|h| (peer_id, h).into()));
        }

        if let Some(peer) = self.peers.get_mut(&peer_id) {
            // update the peer's response state
            peer.last_bad_response = is_likely_bad_response.then(Instant::now);

            // If the peer is still ready to accept new requests, we try to send a followup
            // request immediately.
            if peer.state.on_request_finished() && !is_error && !is_likely_bad_response {
                return self.followup_request(peer_id)
            }
        }

        // if the response was an `Err` worth reporting the peer for then we return a `BadResponse`
        // outcome
        maybe_reputation_change
            .map(|reputation_change| BlockResponseOutcome::BadResponse(peer_id, reputation_change))
    }

    /// Called on a `GetBlockBodies` response from a peer
    pub(crate) fn on_block_bodies_response(
        &mut self,
        peer_id: PeerId,
        res: RequestResult<Vec<N::BlockBody>>,
    ) -> Option<BlockResponseOutcome> {
        let is_likely_bad_response = res.as_ref().map_or(true, |bodies| bodies.is_empty());

        if let Some(resp) = self.inflight_bodies_requests.remove(&peer_id) {
            let _ = resp.response.send(res.map(|b| (peer_id, b).into()));
        }
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            // update the peer's response state
            peer.last_bad_response = is_likely_bad_response.then(Instant::now);

            if peer.state.on_request_finished() && !is_likely_bad_response {
                return self.followup_request(peer_id)
            }
        }
        None
    }

    /// Called on a `GetBlockAccessLists` response from a peer
    pub(crate) fn on_block_access_lists_response(
        &mut self,
        peer_id: PeerId,
        res: RequestResult<BlockAccessLists>,
    ) -> Option<BlockResponseOutcome> {
        let is_likely_bad_response = res.is_err();

        if let Some(resp) = self.inflight_bals_requests.remove(&peer_id) {
            let _ = resp.response.send(res.map(|b| (peer_id, b).into()));
        }
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.last_bad_response = is_likely_bad_response.then(Instant::now);

            if peer.state.on_request_finished() && !is_likely_bad_response {
                return self.followup_request(peer_id)
            }
        }
        None
    }

    /// Called on a `GetReceipts` response from a peer.
    ///
    /// All receipt variants (legacy with bloom, eth/69, eth/70) are expected to be normalized
    /// to [`ReceiptsResponse`] by the caller before invoking this method.
    pub(crate) fn on_receipts_response(
        &mut self,
        peer_id: PeerId,
        res: RequestResult<ReceiptsResponse<N::Receipt>>,
    ) -> Option<BlockResponseOutcome> {
        let is_likely_bad_response = res.as_ref().map_or(true, |resp| resp.receipts.is_empty());

        if let Some(resp) = self.inflight_receipts_requests.remove(&peer_id) {
            let _ = resp.response.send(res.map(|r| (peer_id, r).into()));
        }
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.last_bad_response = is_likely_bad_response.then(Instant::now);

            if peer.state.on_request_finished() && !is_likely_bad_response {
                return self.followup_request(peer_id)
            }
        }
        None
    }

    /// Called on a `snap/2` response from a peer.
    pub(crate) fn on_snap_response(
        &mut self,
        peer_id: PeerId,
        res: RequestResult<SnapResponse>,
    ) -> Option<BlockResponseOutcome> {
        // NetworkState delivers this peer's receivers in request order, including errors.
        let requests = self.snap_requests.inflight.get_mut(&peer_id)?;
        let resp = requests.pop_front()?;
        if requests.is_empty() {
            self.snap_requests.inflight.remove(&peer_id);
        }
        // Unavailable data and short partial pages are valid answers, but another peer should serve
        // next. Missing BAL entries can also block ordered catch-up despite later lists.
        let is_failure = res.as_ref().map_or(true, |response| response.is_missing_data());
        let is_likely_bad_response = is_failure ||
            res.as_ref().is_ok_and(|response| resp.is_short_partial_response(response));
        let was_state_range = is_snap_state_range(&resp.request);

        let _ = resp.response.send(res.map(|r| (peer_id, r).into()));
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            update_flag(&mut peer.last_bad_response, is_likely_bad_response, resp.sent);
            self.snap_requests.record_response(peer_id, is_failure, resp.sent);

            if peer.state.on_snap_request_finished(was_state_range) &&
                peer.last_bad_response.is_none()
            {
                return self.followup_request(peer_id)
            }
        }
        None
    }

    /// Returns a new [`FetchClient`] that can send requests to this type.
    pub(crate) fn client(&self) -> FetchClient<N> {
        FetchClient {
            request_tx: self.download_requests_tx.clone(),
            peers_handle: self.peers_handle.clone(),
            num_active_peers: Arc::clone(&self.num_active_peers),
        }
    }
}

/// The outcome of [`StateFetcher::poll_action`]
enum PollAction {
    Ready(FetchAction),
    NoRequests,
    NoPeersAvailable,
}

/// Everything [`StateFetcher::new_active_peer`] needs to register a newly connected peer.
#[derive(Debug)]
pub(crate) struct NewPeerInfo {
    /// The remote peer's identifier.
    pub(crate) peer_id: PeerId,
    /// Best known hash that the peer has.
    pub(crate) best_hash: B256,
    /// The best block number of the peer.
    pub(crate) best_number: u64,
    /// Capabilities announced by the peer.
    pub(crate) capabilities: Arc<Capabilities>,
    /// The current timeout value to use for the peer.
    pub(crate) timeout: Arc<AtomicU64>,
    /// The range info for the peer.
    pub(crate) range_info: Option<BlockRangeInfo>,
    /// Whether the connection negotiated `snap/2` and can serve [`DownloadRequest::GetSnap`].
    pub(crate) supports_snap: bool,
}

/// Represents a connected peer
#[derive(Debug)]
struct Peer {
    /// The state this peer currently resides in.
    state: PeerState,
    /// Best known hash that the peer has
    best_hash: B256,
    /// Tracks the best number of the peer.
    best_number: u64,
    /// Capabilities announced by the peer.
    #[allow(dead_code)]
    capabilities: Arc<Capabilities>,
    /// Tracks the current timeout value we use for the peer.
    timeout: Arc<AtomicU64>,
    /// When the peer's last response was flagged. Empty replies near the tip can be valid,
    /// so they lower fetch priority until a usable response clears this field.
    last_bad_response: Option<Instant>,
    /// Tracks the range info for the peer.
    range_info: Option<BlockRangeInfo>,
    /// Whether the connection negotiated `snap/2` and can serve [`DownloadRequest::GetSnap`].
    supports_snap: bool,
}

impl Peer {
    fn timeout(&self) -> u64 {
        self.timeout.load(Ordering::Relaxed)
    }

    /// Returns the earliest block number available from the peer.
    fn earliest(&self) -> u64 {
        self.range_info.as_ref().map_or(0, |info| info.earliest())
    }

    /// Returns true if the peer has the full history available.
    fn has_full_history(&self) -> bool {
        self.earliest() == 0
    }

    fn range(&self) -> Option<RangeInclusive<u64>> {
        self.range_info.as_ref().map(|info| info.range())
    }

    /// Returns whether this peer can serve requests with the given hard requirements.
    fn satisfies(&self, requirement: &BestPeerRequirements) -> bool {
        match requirement {
            BestPeerRequirements::EthVersion(ver) => self.capabilities.supports_eth_at_least(ver),
            BestPeerRequirements::SupportsSnap | BestPeerRequirements::SnapStateRange => {
                self.supports_snap
            }
            BestPeerRequirements::None |
            BestPeerRequirements::FullBlock |
            BestPeerRequirements::FullBlockRange(_) => true,
        }
    }

    /// Returns true if this peer has a better range than the other peer for serving the requested
    /// range.
    ///
    /// A peer has a "better range" if:
    /// 1. It can fully cover the requested range while the other cannot
    /// 2. None can fully cover the range, but this peer has lower start value
    /// 3. If a peer doesn't announce a range we assume it has full history, but check the other's
    ///    range and treat that as better if it can cover the range
    fn has_better_range(&self, other: &Self, range: &RangeInclusive<u64>) -> bool {
        let self_range = self.range();
        let other_range = other.range();

        match (self_range, other_range) {
            (Some(self_r), Some(other_r)) => {
                // Check if each peer can fully cover the requested range
                let self_covers = self_r.contains(range.start()) && self_r.contains(range.end());
                let other_covers = other_r.contains(range.start()) && other_r.contains(range.end());

                #[expect(clippy::match_same_arms)]
                match (self_covers, other_covers) {
                    (true, false) => true,  // Only self covers the range
                    (false, true) => false, // Only other covers the range
                    (true, true) => false,  // Both cover
                    (false, false) => {
                        // neither covers - prefer if peer has lower (better) start range
                        self_r.start() < other_r.start()
                    }
                }
            }
            (Some(self_r), None) => {
                // Self has range info, other doesn't (treated as full history with unknown latest)
                // Self is better only if it covers the range
                self_r.contains(range.start()) && self_r.contains(range.end())
            }
            (None, Some(other_r)) => {
                // Self has no range info (full history), other has range info
                // Self is better only if other doesn't cover the range
                !(other_r.contains(range.start()) && other_r.contains(range.end()))
            }
            (None, None) => false, // Neither has range info - no one is better
        }
    }

    /// Returns true if this peer is better than the other peer based on the given requirements.
    fn is_better(&self, other: &Self, requirement: &BestPeerRequirements) -> bool {
        match requirement {
            BestPeerRequirements::FullBlockRange(range) => self.has_better_range(other, range),
            BestPeerRequirements::FullBlock => self.has_full_history() && !other.has_full_history(),
            // Version/capability-based filtering happens in `next_best_peer`, so by the time we
            // get here both peers already satisfy the requirement.
            BestPeerRequirements::None |
            BestPeerRequirements::EthVersion(_) |
            BestPeerRequirements::SupportsSnap |
            BestPeerRequirements::SnapStateRange => false,
        }
    }

    // Snap can share its connection within a fixed bound. Other downloads remain exclusive.
    fn can_request(&self, requirement: &BestPeerRequirements) -> bool {
        if !self.satisfies(requirement) {
            return false
        }
        if self.state.is_idle() {
            return true
        }
        let PeerState::GetSnap { inflight, state_ranges } = &self.state else { return false };
        *inflight < MAX_INFLIGHT_SNAP_REQUESTS &&
            match requirement {
                BestPeerRequirements::SupportsSnap => true,
                BestPeerRequirements::SnapStateRange => {
                    *state_ranges < MAX_INFLIGHT_SNAP_STATE_RANGES
                }
                _ => false,
            }
    }
}

/// Tracks the state of an individual peer
#[derive(Debug)]
enum PeerState {
    /// Peer is currently not handling requests and is available.
    Idle,
    /// Peer is handling a `GetBlockHeaders` request.
    GetBlockHeaders,
    /// Peer is handling a `GetBlockBodies` request.
    GetBlockBodies,
    /// Peer is handling a `GetBlockAccessLists` request.
    GetBlockAccessLists,
    /// Peer is handling a `GetReceipts` request.
    GetReceipts,
    /// Peer is handling a bounded pipeline of `snap/2` requests.
    GetSnap {
        /// Requests awaiting their response.
        inflight: usize,
        /// Account and storage ranges among them, at most [`MAX_INFLIGHT_SNAP_STATE_RANGES`].
        state_ranges: usize,
    },
    /// Peer session is about to close
    Closing,
}

// === impl PeerState ===

impl PeerState {
    /// Returns true if the peer is currently idle.
    const fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// Resets the state on a received response.
    ///
    /// If the state was already marked as `Closing` do nothing.
    ///
    /// Returns `true` if the peer is ready for another request.
    const fn on_request_finished(&mut self) -> bool {
        if !matches!(self, Self::Closing) {
            *self = Self::Idle;
            return true
        }
        false
    }

    /// Releases the place of a finished `snap/2` request, and its range place if it held one.
    ///
    /// Returns `true` if the peer is ready for another request.
    const fn on_snap_request_finished(&mut self, was_state_range: bool) -> bool {
        if let Self::GetSnap { inflight, state_ranges } = self &&
            *inflight > 1
        {
            *inflight -= 1;
            *state_ranges -= was_state_range as usize;
            return true
        }
        self.on_request_finished()
    }
}

/// A request that waits for a response from the network, so it can send it back through the
/// response channel.
#[derive(Debug)]
struct Request<Req, Resp> {
    /// The issued request object
    // TODO: this can be attached to the response in error case
    request: Req,
    response: oneshot::Sender<Resp>,
}

// Tracks `snap/2` requests per peer, apart from the state shared by all request types.
#[derive(Debug, Default)]
struct SnapRequests {
    // Currently active requests, oldest first.
    inflight: HashMap<PeerId, VecDeque<InflightSnapRequest>>,
    // When a peer's last request failed or returned no data. Unlike `Peer::last_bad_response`,
    // short pages don't set it and replies to other requests don't clear it.
    failures: HashMap<PeerId, Instant>,
}

impl SnapRequests {
    // Records whether the peer's request sent at `sent` failed, see `update_flag`.
    fn record_response(&mut self, peer_id: PeerId, is_failure: bool, sent: Instant) {
        let mut failure = self.failures.remove(&peer_id);
        update_flag(&mut failure, is_failure, sent);
        if let Some(failed) = failure {
            self.failures.insert(peer_id, failed);
        }
    }

    // Returns whether the peer's last request failed within `INITIAL_REQUEST_TIMEOUT`.
    fn failed_recently(&self, peer_id: &PeerId) -> bool {
        self.failures.get(peer_id).is_some_and(|failed| failed.elapsed() < INITIAL_REQUEST_TIMEOUT)
    }

    // Forgets a disconnected peer and returns its active requests.
    fn remove_peer(&mut self, peer_id: &PeerId) -> VecDeque<InflightSnapRequest> {
        self.failures.remove(peer_id);
        self.inflight.remove(peer_id).unwrap_or_default()
    }
}

// A `snap/2` request awaiting its response.
#[derive(Debug)]
struct InflightSnapRequest {
    request: SnapProtocolMessage,
    response: oneshot::Sender<PeerRequestResult<SnapResponse>>,
    // When the request was sent. Replies to requests sent before the peer was flagged keep the
    // flag.
    sent: Instant,
}

// The kinds of queued `snap/2` requests waiting for a busy peer.
#[derive(Debug, Default)]
struct HeldSnapRequests {
    // Whether account and storage ranges wait.
    state_ranges: bool,
    // Whether bytecode and access list requests wait.
    others: bool,
}

impl HeldSnapRequests {
    // Returns whether `req` is one of them.
    const fn contains<N: NetworkPrimitives>(&self, req: &DownloadRequest<N>) -> bool {
        if req.is_snap_state_range() {
            self.state_ranges
        } else {
            self.others && req.is_snap()
        }
    }
}

// Flags a peer after a bad response to a request sent at `sent`. A good one clears the flag only if
// the request was sent since, as one pipelined earlier doesn't show the peer caught up.
fn update_flag(flag: &mut Option<Instant>, is_bad: bool, sent: Instant) {
    if is_bad {
        *flag = Some(Instant::now());
    } else if flag.is_some_and(|flagged| flagged <= sent) {
        *flag = None;
    }
}

/// Returns `true` for account and storage range requests, which a peer serves one at a time.
const fn is_snap_state_range(request: &SnapProtocolMessage) -> bool {
    matches!(
        request,
        SnapProtocolMessage::GetAccountRange(_) | SnapProtocolMessage::GetStorageRanges(_)
    )
}

impl InflightSnapRequest {
    /// Returns whether `response` leaves part of this request unserved while its payload is far
    /// below the byte budget. Honest servers stop early only once the budget is spent.
    fn is_short_partial_response(&self, response: &SnapResponse) -> bool {
        let (unserved, response_bytes, payload_bytes) = match (&self.request, response) {
            // A proof marks a range that was cut short or ends before its limit. Telling the two
            // apart needs the proof verified, so the byte check below only spares full pages.
            (
                SnapProtocolMessage::GetAccountRange(request),
                SnapResponse::AccountRange(response),
            ) => (
                !response.proof.is_empty() &&
                    response
                        .accounts
                        .last()
                        .is_some_and(|account| account.hash < request.limit_hash),
                request.response_bytes,
                response.accounts.length(),
            ),
            (
                SnapProtocolMessage::GetStorageRanges(request),
                SnapResponse::StorageRanges(response),
            ) => {
                // The request's limit applies only to the first account.
                let max = B256::repeat_byte(0xff);
                let limit =
                    if response.slots.len() == 1 { request.limit_hash.unwrap_or(max) } else { max };
                let partial = !response.proof.is_empty() &&
                    response
                        .slots
                        .last()
                        .and_then(|slots| slots.last())
                        .is_some_and(|slot| slot.hash < limit);
                // A proof without ranges proves the first account's suffix empty, as the
                // downloader reads it.
                let served = response.slots.len().max(usize::from(!response.proof.is_empty()));
                (
                    served < request.account_hashes.len() || partial,
                    request.response_bytes,
                    response.slots.length(),
                )
            }
            (SnapProtocolMessage::GetByteCodes(request), SnapResponse::ByteCodes(response)) => (
                response.codes.len() < request.hashes.len(),
                request.response_bytes,
                response.codes.length(),
            ),
            _ => return false,
        };
        let budget = response_bytes.min(SOFT_RESPONSE_LIMIT as u64);
        unserved && (payload_bytes as u64) < budget / MIN_PARTIAL_SNAP_RESPONSE_DIVISOR
    }
}

/// Requests that can be sent to the Syncer from a [`FetchClient`]
#[derive(Debug)]
#[expect(clippy::enum_variant_names)]
pub(crate) enum DownloadRequest<N: NetworkPrimitives> {
    /// Download the requested headers and send response through channel
    GetBlockHeaders {
        request: HeadersRequest,
        response: oneshot::Sender<PeerRequestResult<Vec<N::BlockHeader>>>,
        priority: Priority,
    },
    /// Download the requested bodies and send response through channel
    GetBlockBodies {
        request: Vec<B256>,
        response: oneshot::Sender<PeerRequestResult<Vec<N::BlockBody>>>,
        priority: Priority,
        range_hint: Option<RangeInclusive<u64>>,
    },
    /// Download the requested access lists and send response through channel
    GetBlockAccessLists {
        request: Vec<B256>,
        response: oneshot::Sender<PeerRequestResult<BlockAccessLists>>,
        priority: Priority,
        requirement: BalRequirement,
    },
    /// Download receipts for the given block hashes and send response through channel
    GetReceipts {
        request: Vec<B256>,
        response: oneshot::Sender<PeerRequestResult<ReceiptsResponse<N::Receipt>>>,
        priority: Priority,
    },
    /// Send a `snap/2` request and send response through channel
    GetSnap {
        request: SnapProtocolMessage,
        response: oneshot::Sender<PeerRequestResult<SnapResponse>>,
        priority: Priority,
    },
}

// === impl DownloadRequest ===

impl<N: NetworkPrimitives> DownloadRequest<N> {
    /// Returns the corresponding state for a peer that handles the request.
    const fn peer_state(&self) -> PeerState {
        match self {
            Self::GetBlockHeaders { .. } => PeerState::GetBlockHeaders,
            Self::GetBlockBodies { .. } => PeerState::GetBlockBodies,
            Self::GetBlockAccessLists { .. } => PeerState::GetBlockAccessLists,
            Self::GetReceipts { .. } => PeerState::GetReceipts,
            Self::GetSnap { .. } => PeerState::GetSnap {
                inflight: 1,
                state_ranges: self.is_snap_state_range() as usize,
            },
        }
    }

    /// Returns the requested priority of this request
    const fn get_priority(&self) -> &Priority {
        match self {
            Self::GetBlockHeaders { priority, .. } |
            Self::GetBlockBodies { priority, .. } |
            Self::GetBlockAccessLists { priority, .. } |
            Self::GetReceipts { priority, .. } |
            Self::GetSnap { priority, .. } => priority,
        }
    }

    /// Returns `true` if this request is normal priority.
    const fn is_normal_priority(&self) -> bool {
        self.get_priority().is_normal()
    }

    /// Returns `true` if this is an optional BAL request.
    const fn is_optional_bal(&self) -> bool {
        matches!(self, Self::GetBlockAccessLists { requirement: BalRequirement::Optional, .. })
    }

    /// Returns `true` if this is a `snap/2` request.
    const fn is_snap(&self) -> bool {
        matches!(self, Self::GetSnap { .. })
    }

    /// Returns `true` if this is a `snap/2` account or storage range request.
    const fn is_snap_state_range(&self) -> bool {
        matches!(self, Self::GetSnap { request, .. } if is_snap_state_range(request))
    }

    /// Returns whether the caller dropped the response future.
    fn is_canceled(&self) -> bool {
        match self {
            Self::GetBlockHeaders { response, .. } => response.is_closed(),
            Self::GetBlockBodies { response, .. } => response.is_closed(),
            Self::GetBlockAccessLists { response, .. } => response.is_closed(),
            Self::GetReceipts { response, .. } => response.is_closed(),
            Self::GetSnap { response, .. } => response.is_closed(),
        }
    }

    /// Sends an error response to the waiting caller.
    fn send_err_response(self, err: RequestError) {
        let _ = match self {
            Self::GetBlockHeaders { response, .. } => response.send(Err(err)).ok(),
            Self::GetBlockBodies { response, .. } => response.send(Err(err)).ok(),
            Self::GetBlockAccessLists { response, .. } => response.send(Err(err)).ok(),
            Self::GetReceipts { response, .. } => response.send(Err(err)).ok(),
            Self::GetSnap { response, .. } => response.send(Err(err)).ok(),
        };
    }

    /// Returns the best peer requirements for this request.
    fn best_peer_requirements(&self) -> BestPeerRequirements {
        match self {
            Self::GetBlockHeaders { .. } => BestPeerRequirements::None,
            Self::GetBlockAccessLists { .. } => BestPeerRequirements::EthVersion(EthVersion::Eth71),
            Self::GetBlockBodies { range_hint, .. } => {
                if let Some(range) = range_hint {
                    BestPeerRequirements::FullBlockRange(range.clone())
                } else {
                    BestPeerRequirements::FullBlock
                }
            }
            Self::GetReceipts { .. } => BestPeerRequirements::FullBlock,
            Self::GetSnap { .. } if self.is_snap_state_range() => {
                BestPeerRequirements::SnapStateRange
            }
            Self::GetSnap { .. } => BestPeerRequirements::SupportsSnap,
        }
    }
}

/// An action the syncer can emit.
pub(crate) enum FetchAction {
    /// Dispatch an eth request to the given peer.
    BlockRequest {
        /// The targeted recipient for the request
        peer_id: PeerId,
        /// The request to send
        request: BlockRequest,
    },
}

/// Outcome of a processed response.
///
/// Returned after processing a response.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BlockResponseOutcome {
    /// Continue with another request to the peer.
    Request(PeerId, BlockRequest),
    /// How to handle a bad response and the reputation change to apply, if any.
    BadResponse(PeerId, ReputationChangeKind),
}

/// Additional requirements for how to rank peers during selection.
enum BestPeerRequirements {
    /// No additional requirements
    None,
    /// Peer must have this block range available.
    FullBlockRange(RangeInclusive<u64>),
    /// Peer must have full range.
    FullBlock,
    /// Peer must support at least this eth protocol version.
    EthVersion(EthVersion),
    /// Peer must have negotiated `snap/2`.
    SupportsSnap,
    /// Peer must have negotiated `snap/2` and have room for another account or storage range.
    SnapStateRange,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{peers::PeersManager, PeersConfig};
    use alloy_consensus::Header;
    use alloy_primitives::{Bytes, B512, U256};
    use futures::task::noop_waker;
    use reth_concurrency::_async::time::advance;
    use reth_eth_wire::Capability;
    use reth_eth_wire_types::snap::{
        AccountData, AccountRangeMessage, BlockAccessListsMessage, ByteCodesMessage,
        GetAccountRangeMessage, GetByteCodesMessage, GetStorageRangesMessage, StorageData,
        StorageRangesMessage,
    };
    use reth_network_p2p::{bodies::client::BodiesClient, snap::client::SnapClient};
    use std::{
        future::poll_fn,
        task::{Context, Poll},
        time::Duration,
    };
    use test_case::test_case;

    // A fetcher with a busy snap peer and an idle one that just failed, in that order. The third
    // peer is busy too but without snap, so nothing waits for it.
    fn fetcher_with_busy_and_failed_snap_peers(
    ) -> (StateFetcher<EthNetworkPrimitives>, PeerId, PeerId) {
        let (mut fetcher, busy) = fetcher_with_peer();
        let (other, failed) = fetcher_with_peer();
        fetcher.peers.extend(other.peers);
        fetcher.peers.values_mut().for_each(|peer| peer.supports_snap = true);
        fetcher.peers.get_mut(&busy).unwrap().state =
            PeerState::GetSnap { inflight: MAX_INFLIGHT_SNAP_REQUESTS, state_ranges: 0 };
        let request = SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
            request_id: 0,
            hashes: vec![B256::ZERO],
            response_bytes: 0,
        });
        let (response, _) = oneshot::channel();
        fetcher
            .snap_requests
            .inflight
            .insert(busy, [InflightSnapRequest { request, response, sent: Instant::now() }].into());
        fetcher.peers.get_mut(&failed).unwrap().last_bad_response = Some(Instant::now());
        fetcher.snap_requests.record_response(failed, true, Instant::now());
        let (eth_only, eth_peer) = fetcher_with_peer();
        fetcher.peers.extend(eth_only.peers);
        fetcher.peers.get_mut(&eth_peer).unwrap().state = PeerState::GetBlockBodies;
        (fetcher, busy, failed)
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_poll_fetcher() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        poll_fn(move |cx| {
            assert!(fetcher.poll(cx).is_pending());
            let (tx, _rx) = oneshot::channel();
            fetcher.queued_requests.push_back(DownloadRequest::GetBlockBodies {
                request: vec![],
                response: tx,
                priority: Priority::default(),
                range_hint: None,
            });
            assert!(fetcher.poll(cx).is_pending());

            Poll::Ready(())
        })
        .await;
    }

    #[reth_concurrency::test]
    async fn test_peer_rotation() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        // Add a few random peers
        let peer1 = B512::random();
        let peer2 = B512::random();
        let capabilities = Arc::new(Capabilities::from(vec![]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer1,
            best_hash: B256::random(),
            best_number: 1,
            capabilities: Arc::clone(&capabilities),
            timeout: Arc::new(AtomicU64::new(1)),
            range_info: None,
            supports_snap: false,
        });
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer2,
            best_hash: B256::random(),
            best_number: 2,
            capabilities: Arc::clone(&capabilities),
            timeout: Arc::new(AtomicU64::new(1)),
            range_info: None,
            supports_snap: false,
        });

        let first_peer = fetcher.next_best_peer(BestPeerRequirements::None).unwrap();
        assert!(first_peer == peer1 || first_peer == peer2);
        // Pending disconnect for first_peer
        fetcher.on_pending_disconnect(&first_peer);
        // first_peer now isn't idle, so we should get other peer
        let second_peer = fetcher.next_best_peer(BestPeerRequirements::None).unwrap();
        assert!(first_peer == peer1 || first_peer == peer2);
        assert_ne!(first_peer, second_peer);
        // without idle peers, returns None
        fetcher.on_pending_disconnect(&second_peer);
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), None);
    }

    #[reth_concurrency::test]
    async fn test_peer_prioritization() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        // Add a few random peers
        let peer1 = B512::random();
        let peer2 = B512::random();
        let peer3 = B512::random();

        let peer2_timeout = Arc::new(AtomicU64::new(300));

        let capabilities = Arc::new(Capabilities::from(vec![]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer1,
            best_hash: B256::random(),
            best_number: 1,
            capabilities: Arc::clone(&capabilities),
            timeout: Arc::new(AtomicU64::new(30)),
            range_info: None,
            supports_snap: false,
        });
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer2,
            best_hash: B256::random(),
            best_number: 2,
            capabilities: Arc::clone(&capabilities),
            timeout: Arc::clone(&peer2_timeout),
            range_info: None,
            supports_snap: false,
        });
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer3,
            best_hash: B256::random(),
            best_number: 3,
            capabilities: Arc::clone(&capabilities),
            timeout: Arc::new(AtomicU64::new(50)),
            range_info: None,
            supports_snap: false,
        });

        // Must always get peer1 (lowest timeout)
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), Some(peer1));
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), Some(peer1));
        // peer2's timeout changes below peer1's
        peer2_timeout.store(10, Ordering::Relaxed);
        // Then we get peer 2 always (now lowest)
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), Some(peer2));
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), Some(peer2));
    }

    #[reth_concurrency::test]
    async fn prefers_history_over_lower_timeout() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let a = B512::random();
        let b = B512::random();

        // Swap roles on the same keys to exercise both traversal orders.
        for (full, fast) in [(a, b), (b, a)] {
            for (peer_id, earliest, timeout) in [(full, 0, 3000), (fast, 100, 2000)] {
                fetcher.new_active_peer(NewPeerInfo {
                    peer_id,
                    best_hash: B256::ZERO,
                    best_number: 500,
                    capabilities: Arc::new(Capabilities::new(vec![])),
                    timeout: Arc::new(AtomicU64::new(timeout)),
                    range_info: Some(BlockRangeInfo::new(earliest, 500, B256::ZERO)),
                    supports_snap: false,
                });
            }

            assert_eq!(
                fetcher.next_best_peer(BestPeerRequirements::FullBlockRange(20..=30)),
                Some(full)
            );
            assert_eq!(fetcher.next_best_peer(BestPeerRequirements::FullBlock), Some(full));
            assert_eq!(
                fetcher.next_best_peer(BestPeerRequirements::FullBlockRange(120..=130)),
                Some(fast)
            );

            // With full history on both peers, the lower timeout also wins for FullBlock.
            fetcher.peers[&fast].range_info.as_ref().unwrap().update(0, 500, B256::ZERO);
            assert_eq!(fetcher.next_best_peer(BestPeerRequirements::FullBlock), Some(fast));
        }
    }

    #[reth_concurrency::test]
    async fn test_on_block_headers_response() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peer_id = B512::random();

        assert_eq!(fetcher.on_block_headers_response(peer_id, Ok(vec![Header::default()])), None);

        assert_eq!(
            fetcher.on_block_headers_response(peer_id, Err(RequestError::Timeout)),
            Some(BlockResponseOutcome::BadResponse(peer_id, ReputationChangeKind::Timeout))
        );
        assert_eq!(
            fetcher.on_block_headers_response(peer_id, Err(RequestError::BadResponse)),
            None
        );
        assert_eq!(
            fetcher.on_block_headers_response(peer_id, Err(RequestError::ChannelClosed)),
            None
        );
        assert_eq!(
            fetcher.on_block_headers_response(peer_id, Err(RequestError::ConnectionDropped)),
            None
        );
        assert_eq!(
            fetcher.on_block_headers_response(peer_id, Err(RequestError::UnsupportedCapability)),
            None
        );
    }

    #[reth_concurrency::test]
    async fn test_header_response_outcome() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peer_id = B512::random();

        let request_pair = || {
            let (tx, _rx) = oneshot::channel();
            let req = Request {
                request: HeadersRequest {
                    start: 0u64.into(),
                    limit: 1,
                    direction: Default::default(),
                },
                response: tx,
            };
            let header = Header { number: 0, ..Default::default() };
            (req, header)
        };

        fetcher.new_active_peer(NewPeerInfo {
            peer_id,
            best_hash: Default::default(),
            best_number: Default::default(),
            capabilities: Arc::new(Capabilities::from(vec![])),
            timeout: Default::default(),
            range_info: None,
            supports_snap: false,
        });

        let (req, header) = request_pair();
        fetcher.inflight_headers_requests.insert(peer_id, req);

        let outcome = fetcher.on_block_headers_response(peer_id, Ok(vec![header]));
        assert!(outcome.is_none());
        assert!(fetcher.peers[&peer_id].state.is_idle());

        let outcome =
            fetcher.on_block_headers_response(peer_id, Err(RequestError::Timeout)).unwrap();

        assert!(EthResponseValidator::reputation_change_err(&Err::<Vec<Header>, _>(
            RequestError::Timeout
        ))
        .is_some());

        match outcome {
            BlockResponseOutcome::BadResponse(peer, _) => {
                assert_eq!(peer, peer_id)
            }
            BlockResponseOutcome::Request(_, _) => {
                unreachable!()
            }
        };

        assert!(fetcher.peers[&peer_id].state.is_idle());
    }

    #[reth_concurrency::test]
    async fn test_partial_header_response_triggers_followup() {
        let (mut fetcher, peer_id) = fetcher_with_peer();

        let (followup_tx, _followup_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetBlockHeaders {
            request: HeadersRequest::falling(1u64.into(), 1),
            response: followup_tx,
            priority: Priority::High,
        });

        let (response_tx, mut response_rx) = oneshot::channel();
        fetcher.inflight_headers_requests.insert(
            peer_id,
            Request { request: HeadersRequest::falling(2u64.into(), 2), response: response_tx },
        );
        fetcher.peers.get_mut(&peer_id).unwrap().state = PeerState::GetBlockHeaders;

        let header = Header { number: 2, ..Default::default() };
        let outcome = fetcher.on_block_headers_response(peer_id, Ok(vec![header]));

        let Some(BlockResponseOutcome::Request(
            dispatched_peer,
            BlockRequest::GetBlockHeaders(request),
        )) = outcome
        else {
            panic!("expected a header followup request")
        };
        assert_eq!(dispatched_peer, peer_id);
        assert_eq!(request.start_block, 1u64.into());
        assert_eq!(request.limit, 1);
        assert!(fetcher.peers[&peer_id].last_bad_response.is_none());
        assert!(response_rx.try_recv().is_ok());
    }

    #[test]
    fn test_peer_is_better_none_requirement() {
        let peer1 = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(0, 100, B256::random())),
            supports_snap: false,
        };

        let peer2 = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 50,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(20)),
            last_bad_response: None,
            range_info: None,
            supports_snap: false,
        };

        // With None requirement, is_better should always return false
        assert!(!peer1.is_better(&peer2, &BestPeerRequirements::None));
        assert!(!peer2.is_better(&peer1, &BestPeerRequirements::None));
    }

    #[test]
    fn test_peer_is_better_full_block_requirement() {
        // Peer with full history (earliest = 0)
        let peer_full = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(0, 100, B256::random())),
            supports_snap: false,
        };

        // Peer without full history (earliest = 50)
        let peer_partial = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(50, 100, B256::random())),
            supports_snap: false,
        };

        // Peer without range info (treated as full history)
        let peer_no_range = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: None,
            supports_snap: false,
        };

        // Peer with full history is better than peer without
        assert!(peer_full.is_better(&peer_partial, &BestPeerRequirements::FullBlock));
        assert!(!peer_partial.is_better(&peer_full, &BestPeerRequirements::FullBlock));

        // Peer without range info (full history) is better than partial
        assert!(peer_no_range.is_better(&peer_partial, &BestPeerRequirements::FullBlock));
        assert!(!peer_partial.is_better(&peer_no_range, &BestPeerRequirements::FullBlock));

        // Both have full history - no improvement
        assert!(!peer_full.is_better(&peer_no_range, &BestPeerRequirements::FullBlock));
        assert!(!peer_no_range.is_better(&peer_full, &BestPeerRequirements::FullBlock));
    }

    #[test]
    fn test_peer_is_better_full_block_range_requirement() {
        let range = RangeInclusive::new(40, 60);

        // Peer that covers the requested range
        let peer_covers = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(0, 100, B256::random())),
            supports_snap: false,
        };

        // Peer that doesn't cover the range (earliest too high)
        let peer_no_cover = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(70, 100, B256::random())),
            supports_snap: false,
        };

        // Peer that covers the requested range is better than one that doesn't
        assert!(peer_covers
            .is_better(&peer_no_cover, &BestPeerRequirements::FullBlockRange(range.clone())));
        assert!(
            !peer_no_cover.is_better(&peer_covers, &BestPeerRequirements::FullBlockRange(range))
        );
    }

    #[test]
    fn test_peer_is_better_both_cover_range() {
        let range = RangeInclusive::new(30, 50);

        // Peer with full history that covers the range
        let peer_full = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(0, 50, B256::random())),
            supports_snap: false,
        };

        // Peer without full history that also covers the range
        let peer_partial = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(30, 50, B256::random())),
            supports_snap: false,
        };

        // When both cover the range, prefer none
        assert!(!peer_full
            .is_better(&peer_partial, &BestPeerRequirements::FullBlockRange(range.clone())));
        assert!(!peer_partial.is_better(&peer_full, &BestPeerRequirements::FullBlockRange(range)));
    }

    #[test]
    fn test_peer_is_better_lower_start() {
        let range = RangeInclusive::new(30, 60);

        // Peer with full history that covers the range
        let peer_full = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(0, 50, B256::random())),
            supports_snap: false,
        };

        // Peer without full history that also covers the range
        let peer_partial = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(30, 50, B256::random())),
            supports_snap: false,
        };

        // When both cover the range, prefer lower start value
        assert!(peer_full
            .is_better(&peer_partial, &BestPeerRequirements::FullBlockRange(range.clone())));
        assert!(!peer_partial.is_better(&peer_full, &BestPeerRequirements::FullBlockRange(range)));
    }

    #[test]
    fn test_peer_is_better_neither_covers_range() {
        let range = RangeInclusive::new(40, 60);

        // Peer with full history that doesn't cover the range (latest too low)
        let peer_full = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 30,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(0, 30, B256::random())),
            supports_snap: false,
        };

        // Peer without full history that also doesn't cover the range
        let peer_partial = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 30,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(10, 30, B256::random())),
            supports_snap: false,
        };

        // When neither covers the range, prefer full history
        assert!(peer_full
            .is_better(&peer_partial, &BestPeerRequirements::FullBlockRange(range.clone())));
        assert!(!peer_partial.is_better(&peer_full, &BestPeerRequirements::FullBlockRange(range)));
    }

    #[test]
    fn test_peer_is_better_no_range_info() {
        let range = RangeInclusive::new(40, 60);

        // Peer with range info
        let peer_with_range = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(30, 100, B256::random())),
            supports_snap: false,
        };

        // Peer without range info
        let peer_no_range = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: None,
            supports_snap: false,
        };

        // Peer without range info is not better (we prefer peers with known ranges)
        assert!(!peer_no_range
            .is_better(&peer_with_range, &BestPeerRequirements::FullBlockRange(range.clone())));

        // Peer with range info is better than peer without
        assert!(
            peer_with_range.is_better(&peer_no_range, &BestPeerRequirements::FullBlockRange(range))
        );
    }

    #[test]
    fn test_peer_is_better_one_peer_no_range_covers() {
        let range = RangeInclusive::new(40, 60);

        // Peer with range info that covers the requested range
        let peer_with_range_covers = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(30, 100, B256::random())),
            supports_snap: false,
        };

        // Peer without range info (treated as full history with unknown latest)
        let peer_no_range = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: None,
            supports_snap: false,
        };

        // Peer with range that covers is better than peer without range info
        assert!(peer_with_range_covers
            .is_better(&peer_no_range, &BestPeerRequirements::FullBlockRange(range.clone())));

        // Peer without range info is not better when other covers
        assert!(!peer_no_range
            .is_better(&peer_with_range_covers, &BestPeerRequirements::FullBlockRange(range)));
    }

    #[test]
    fn test_peer_is_better_one_peer_no_range_doesnt_cover() {
        let range = RangeInclusive::new(40, 60);

        // Peer with range info that does NOT cover the requested range (too high)
        let peer_with_range_no_cover = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(70, 100, B256::random())),
            supports_snap: false,
        };

        // Peer without range info (treated as full history)
        let peer_no_range = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: None,
            supports_snap: false,
        };

        // Peer with range that doesn't cover is not better
        assert!(!peer_with_range_no_cover
            .is_better(&peer_no_range, &BestPeerRequirements::FullBlockRange(range.clone())));

        // Peer without range info (full history) is better when other doesn't cover
        assert!(peer_no_range
            .is_better(&peer_with_range_no_cover, &BestPeerRequirements::FullBlockRange(range)));
    }

    #[test]
    fn test_peer_is_better_edge_cases() {
        // Test exact range boundaries
        let range = RangeInclusive::new(50, 100);

        // Peer that exactly covers the range
        let peer_exact = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(50, 100, B256::random())),
            supports_snap: false,
        };

        // Peer that's one block short at the start
        let peer_short_start = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(51, 100, B256::random())),
            supports_snap: false,
        };

        // Peer that's one block short at the end
        let peer_short_end = Peer {
            state: PeerState::Idle,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            last_bad_response: None,
            range_info: Some(BlockRangeInfo::new(50, 99, B256::random())),
            supports_snap: false,
        };

        // Exact coverage is better than short coverage
        assert!(peer_exact
            .is_better(&peer_short_start, &BestPeerRequirements::FullBlockRange(range.clone())));
        assert!(peer_exact
            .is_better(&peer_short_end, &BestPeerRequirements::FullBlockRange(range.clone())));

        // Short coverage is not better than exact coverage
        assert!(!peer_short_start
            .is_better(&peer_exact, &BestPeerRequirements::FullBlockRange(range.clone())));
        assert!(
            !peer_short_end.is_better(&peer_exact, &BestPeerRequirements::FullBlockRange(range))
        );
    }

    /// Creates a `StateFetcher` with a single idle peer and returns both.
    fn fetcher_with_peer() -> (StateFetcher<EthNetworkPrimitives>, PeerId) {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peer_id = B512::random();

        fetcher.new_active_peer(NewPeerInfo {
            peer_id,
            best_hash: Default::default(),
            best_number: Default::default(),
            capabilities: Arc::new(Capabilities::from(vec![])),
            timeout: Default::default(),
            range_info: None,
            supports_snap: false,
        });
        (fetcher, peer_id)
    }

    /// Inserts an inflight receipts request into the fetcher and returns the
    /// `oneshot::Receiver` that the final response will be sent through.
    fn insert_inflight_receipts(
        fetcher: &mut StateFetcher<EthNetworkPrimitives>,
        peer_id: PeerId,
    ) -> oneshot::Receiver<PeerRequestResult<ReceiptsResponse<reth_ethereum_primitives::Receipt>>>
    {
        let (tx, rx) = oneshot::channel();
        fetcher.inflight_receipts_requests.insert(peer_id, Request { request: (), response: tx });
        fetcher.peers.get_mut(&peer_id).unwrap().state = PeerState::GetReceipts;
        rx
    }

    // ---- Receipts: basic dispatch ----

    #[reth_concurrency::test]
    async fn test_poll_dispatches_receipts_to_peer() {
        let (mut fetcher, peer_id) = fetcher_with_peer();

        poll_fn(move |cx| {
            let (tx, _rx) = oneshot::channel();
            fetcher.queued_requests.push_back(DownloadRequest::GetReceipts {
                request: vec![B256::ZERO],
                response: tx,
                priority: Priority::default(),
            });

            let Poll::Ready(FetchAction::BlockRequest { peer_id: dispatched_peer, request }) =
                fetcher.poll(cx)
            else {
                panic!("expected Ready(BlockRequest)");
            };
            assert_eq!(dispatched_peer, peer_id);
            assert!(matches!(request, BlockRequest::GetReceipts(_)));

            // Peer should now be in GetReceipts state
            assert!(matches!(fetcher.peers[&peer_id].state, PeerState::GetReceipts));
            // Inflight request should be tracked
            assert!(fetcher.inflight_receipts_requests.contains_key(&peer_id));

            Poll::Ready(())
        })
        .await;
    }

    // ---- Receipts: response handling ----

    #[reth_concurrency::test]
    async fn test_receipts_complete_response_resolves_and_idles_peer() {
        let (mut fetcher, peer_id) = fetcher_with_peer();

        let rx = insert_inflight_receipts(&mut fetcher, peer_id);

        let resp = ReceiptsResponse::new(vec![vec![]]);
        let outcome = fetcher.on_receipts_response(peer_id, Ok(resp));

        // No queued requests, so no followup
        assert!(outcome.is_none());
        // Peer back to idle
        assert!(fetcher.peers[&peer_id].state.is_idle());
        // Inflight cleaned up
        assert!(!fetcher.inflight_receipts_requests.contains_key(&peer_id));

        // Caller receives the response
        let result = rx.await.unwrap().unwrap();
        assert_eq!(result.1.receipts.len(), 1);
    }

    #[reth_concurrency::test]
    async fn test_receipts_empty_response_marks_peer_bad() {
        let (mut fetcher, peer_id) = fetcher_with_peer();
        let _rx = insert_inflight_receipts(&mut fetcher, peer_id);

        let resp = ReceiptsResponse::new(vec![]);
        let _ = fetcher.on_receipts_response(peer_id, Ok(resp));

        assert!(fetcher.peers[&peer_id].last_bad_response.is_some());
    }

    #[reth_concurrency::test]
    async fn test_receipts_error_forwards_and_marks_peer_bad() {
        let (mut fetcher, peer_id) = fetcher_with_peer();
        let rx = insert_inflight_receipts(&mut fetcher, peer_id);

        let _ = fetcher.on_receipts_response(peer_id, Err(RequestError::Timeout));

        assert!(fetcher.peers[&peer_id].last_bad_response.is_some());
        // Error is forwarded to the caller
        let result = rx.await.unwrap();
        assert_eq!(result.unwrap_err(), RequestError::Timeout);
    }

    #[reth_concurrency::test]
    async fn test_session_closed_cancels_inflight_receipts() {
        let (mut fetcher, peer_id) = fetcher_with_peer();
        let rx = insert_inflight_receipts(&mut fetcher, peer_id);

        fetcher.on_session_closed(&peer_id);

        assert!(!fetcher.peers.contains_key(&peer_id));
        assert!(!fetcher.inflight_receipts_requests.contains_key(&peer_id));

        let result = rx.await.unwrap();
        assert_eq!(result.unwrap_err(), RequestError::ConnectionDropped);
    }

    #[reth_concurrency::test]
    async fn test_receipts_response_triggers_followup() {
        let (mut fetcher, peer_id) = fetcher_with_peer();

        // Queue a bodies request as a followup candidate
        let (followup_tx, _followup_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetBlockBodies {
            request: vec![B256::random()],
            response: followup_tx,
            priority: Priority::default(),
            range_hint: None,
        });

        let _rx = insert_inflight_receipts(&mut fetcher, peer_id);

        let resp = ReceiptsResponse::new(vec![vec![]]);
        let outcome = fetcher.on_receipts_response(peer_id, Ok(resp));

        assert!(matches!(outcome, Some(BlockResponseOutcome::Request(pid, _)) if pid == peer_id));
    }

    #[reth_concurrency::test]
    async fn test_followup_skips_request_peer_cannot_serve() {
        let (mut fetcher, peer_id) = fetcher_with_peer();

        let peer_71 = B512::random();
        let caps_71 = Arc::new(Capabilities::from(vec![Capability::new("eth".into(), 71)]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_71,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_71,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });
        fetcher.peers.get_mut(&peer_71).expect("peer exists").state = PeerState::GetBlockHeaders;

        let (followup_tx, _followup_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetBlockAccessLists {
            request: vec![B256::random()],
            response: followup_tx,
            priority: Priority::Normal,
            requirement: BalRequirement::Optional,
        });

        let _rx = insert_inflight_receipts(&mut fetcher, peer_id);

        let resp = ReceiptsResponse::new(vec![vec![]]);
        assert!(fetcher.on_receipts_response(peer_id, Ok(resp)).is_none());
        assert!(fetcher.peers[&peer_id].state.is_idle());
        assert!(!fetcher.inflight_bals_requests.contains_key(&peer_id));
        assert!(matches!(
            fetcher.queued_requests.front(),
            Some(DownloadRequest::GetBlockAccessLists {
                requirement: BalRequirement::Optional,
                ..
            })
        ));
    }

    #[reth_concurrency::test]
    async fn test_followup_uses_first_satisfiable_request() {
        let (mut fetcher, peer_id) = fetcher_with_peer();

        let peer_71 = B512::random();
        let caps_71 = Arc::new(Capabilities::from(vec![Capability::new("eth".into(), 71)]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_71,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_71,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });
        fetcher.peers.get_mut(&peer_71).expect("peer exists").state = PeerState::GetBlockHeaders;

        let (bal_tx, _bal_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetBlockAccessLists {
            request: vec![B256::random()],
            response: bal_tx,
            priority: Priority::Normal,
            requirement: BalRequirement::Optional,
        });

        let (bodies_tx, _bodies_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetBlockBodies {
            request: vec![B256::random()],
            response: bodies_tx,
            priority: Priority::Normal,
            range_hint: None,
        });

        let _rx = insert_inflight_receipts(&mut fetcher, peer_id);

        let resp = ReceiptsResponse::new(vec![vec![]]);
        let outcome = fetcher.on_receipts_response(peer_id, Ok(resp));

        assert!(matches!(
            outcome,
            Some(BlockResponseOutcome::Request(pid, BlockRequest::GetBlockBodies(_))) if pid == peer_id
        ));
        assert!(fetcher.inflight_bodies_requests.contains_key(&peer_id));
        assert!(matches!(fetcher.peers[&peer_id].state, PeerState::GetBlockBodies));
        assert_eq!(fetcher.queued_requests.len(), 1);
        assert!(matches!(
            fetcher.queued_requests.front(),
            Some(DownloadRequest::GetBlockAccessLists {
                requirement: BalRequirement::Optional,
                ..
            })
        ));
    }

    #[reth_concurrency::test]
    async fn test_prepare_block_request_creates_inflight_receipts() {
        let (mut fetcher, peer_id) = fetcher_with_peer();
        let hashes = vec![B256::with_last_byte(1), B256::with_last_byte(2)];

        let (tx, _rx) = oneshot::channel();
        let req = DownloadRequest::GetReceipts {
            request: hashes.clone(),
            response: tx,
            priority: Priority::default(),
        };

        let block_request = fetcher.prepare_block_request(peer_id, req);

        // Returns a GetReceipts block request with the same hashes
        match block_request {
            BlockRequest::GetReceipts(ref get) => {
                assert_eq!(get.0, hashes);
            }
            other => panic!("expected GetReceipts, got {other:?}"),
        }

        // Peer state transitions to GetReceipts
        assert!(matches!(fetcher.peers[&peer_id].state, PeerState::GetReceipts));

        // Inflight request is tracked
        assert!(fetcher.inflight_receipts_requests.contains_key(&peer_id));
    }
    #[reth_concurrency::test]
    async fn test_next_best_peer_eth71_no_support() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer = B512::random();

        // Capabilities WITHOUT eth71
        let capabilities = Arc::new(Capabilities::new(vec![]));

        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::random(),
            best_number: 100,
            capabilities,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        // Should return None because peer doesn't support eth71
        assert_eq!(
            fetcher.next_best_peer(BestPeerRequirements::EthVersion(EthVersion::Eth71)),
            None
        );
    }

    #[reth_concurrency::test]
    async fn test_next_best_peer_eth71_supported() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer = B512::random();

        // Build capability list that includes Eth71
        let capabilities = Arc::new(Capabilities::from(vec![Capability::new("eth".into(), 71)]));

        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::random(),
            best_number: 100,
            capabilities,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        assert_eq!(
            fetcher.next_best_peer(BestPeerRequirements::EthVersion(EthVersion::Eth71)),
            Some(peer)
        );
    }

    #[reth_concurrency::test]
    async fn test_next_best_peer_eth71_filters_correctly() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer_no_71 = B512::random();
        let peer_with_71 = B512::random();

        // Peer without eth71
        let caps_old = Arc::new(Capabilities::new(vec![]));

        // Peer with eth71
        let caps_71 = Arc::new(Capabilities::from(vec![Capability::new("eth".into(), 71)]));

        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_no_71,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_old,
            timeout: Arc::new(AtomicU64::new(5)),
            range_info: None,
            supports_snap: false,
        });

        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_with_71,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_71,
            timeout: Arc::new(AtomicU64::new(50)),
            range_info: None,
            supports_snap: false,
        });

        // Even though peer_no_71 has lower timeout,
        // it must NOT be selected.
        assert_eq!(
            fetcher.next_best_peer(BestPeerRequirements::EthVersion(EthVersion::Eth71)),
            Some(peer_with_71)
        );
    }

    #[reth_concurrency::test]
    async fn test_wakes_when_eth71_peer_connects() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        // Queue Eth71-required request
        let (tx, _rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetBlockAccessLists {
            request: vec![],
            response: tx,
            priority: Priority::Normal,
            requirement: BalRequirement::Mandatory,
        });

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        // No peers -> must be Pending
        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));

        // Add peer WITHOUT Eth71 support
        let peer_old = B512::random();
        let caps_old = Arc::new(Capabilities::new(vec![]));

        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_old,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_old,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        // Still Pending
        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));

        // Add peer WITH Eth71 support
        let peer_71 = B512::random();
        let caps_71 = Arc::new(Capabilities::from(vec![Capability::new("eth".into(), 71)]));

        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_71,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_71,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        // Now we must get Ready(BlockRequest)
        if let Poll::Ready(FetchAction::BlockRequest { peer_id, .. }) = fetcher.poll(&mut cx) {
            assert_eq!(peer_id, peer_71);
        }
    }

    #[reth_concurrency::test]
    async fn test_optional_bal_request_rejected_without_eth71_peer() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer_old = B512::random();
        let caps_old = Arc::new(Capabilities::new(vec![]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_old,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_old,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        let (tx, rx) = oneshot::channel();
        fetcher
            .download_requests_tx
            .send(DownloadRequest::GetBlockAccessLists {
                request: vec![],
                response: tx,
                priority: Priority::Normal,
                requirement: BalRequirement::Optional,
            })
            .unwrap();

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));
        assert!(fetcher.queued_requests.is_empty());
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::UnsupportedCapability);
    }

    #[reth_concurrency::test]
    async fn test_optional_bal_request_waits_for_busy_eth71_peer() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer_71 = B512::random();
        let caps_71 = Arc::new(Capabilities::from(vec![Capability::new("eth".into(), 71)]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_71,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_71,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });
        fetcher.peers.get_mut(&peer_71).expect("peer exists").state = PeerState::GetBlockHeaders;

        let (tx, _rx) = oneshot::channel();
        fetcher
            .download_requests_tx
            .send(DownloadRequest::GetBlockAccessLists {
                request: vec![],
                response: tx,
                priority: Priority::Normal,
                requirement: BalRequirement::Optional,
            })
            .unwrap();

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));
        assert_eq!(fetcher.queued_requests.len(), 1);
    }

    #[reth_concurrency::test]
    async fn test_queued_optional_bal_request_rejected_after_eth71_disconnect() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer_old = B512::random();
        let caps_old = Arc::new(Capabilities::new(vec![]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_old,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_old,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        let peer_71 = B512::random();
        let caps_71 = Arc::new(Capabilities::from(vec![Capability::new("eth".into(), 71)]));
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_71,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: caps_71,
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });
        fetcher.peers.get_mut(&peer_71).expect("peer exists").state = PeerState::GetBlockHeaders;

        let (tx, rx) = oneshot::channel();
        fetcher
            .download_requests_tx
            .send(DownloadRequest::GetBlockAccessLists {
                request: vec![],
                response: tx,
                priority: Priority::Normal,
                requirement: BalRequirement::Optional,
            })
            .unwrap();

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));
        assert_eq!(fetcher.queued_requests.len(), 1);

        fetcher.on_session_closed(&peer_71);

        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));
        assert!(fetcher.queued_requests.is_empty());
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::UnsupportedCapability);
    }

    #[reth_concurrency::test]
    async fn test_next_best_peer_snap_no_support() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer = B512::random();
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SupportsSnap), None);
    }

    #[reth_concurrency::test]
    async fn test_next_best_peer_snap_filters_correctly() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer_no_snap = B512::random();
        let peer_with_snap = B512::random();

        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_no_snap,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(5)),
            range_info: None,
            supports_snap: false,
        });
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer_with_snap,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(50)),
            range_info: None,
            supports_snap: true,
        });

        // Even though peer_no_snap has a lower timeout, it must NOT be selected.
        assert_eq!(
            fetcher.next_best_peer(BestPeerRequirements::SupportsSnap),
            Some(peer_with_snap)
        );
    }

    #[reth_concurrency::test]
    async fn test_snap_request_rejected_without_snap_peer() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        // Only an eth-only peer is connected.
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: B512::random(),
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: false,
        });

        let (tx, rx) = oneshot::channel();
        fetcher
            .download_requests_tx
            .send(DownloadRequest::GetSnap {
                request: SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                    request_id: 0,
                    root_hash: B256::ZERO,
                    starting_hash: B256::ZERO,
                    limit_hash: B256::ZERO,
                    response_bytes: 0,
                }),
                response: tx,
                priority: Priority::Normal,
            })
            .unwrap();

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));
        assert!(fetcher.queued_requests.is_empty());
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::UnsupportedCapability);
    }

    #[test_case(SnapResponse::AccountRange(AccountRangeMessage {
        request_id: 1, accounts: vec![], proof: vec![Bytes::from_static(&[0xc0])],
    }); "account proof")]
    #[test_case(SnapResponse::StorageRanges(StorageRangesMessage {
        request_id: 1, slots: vec![], proof: vec![Bytes::from_static(&[0xc0])],
    }); "storage proof")]
    #[test_case(SnapResponse::ByteCodes(ByteCodesMessage {
        request_id: 1, codes: vec![Bytes::new()],
    }); "empty bytecode")]
    #[test_case(SnapResponse::BlockAccessLists(BlockAccessListsMessage {
        request_id: 1,
        block_access_lists: BlockAccessLists(vec![Some(Bytes::from_static(&[alloy_rlp::EMPTY_LIST_CODE]))]),
    }); "present empty BAL")]
    #[reth_concurrency::test]
    async fn test_snap_response_triggers_followup(resp: SnapResponse) {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        let peer_id = B512::random();
        fetcher.new_active_peer(NewPeerInfo {
            peer_id,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: true,
        });

        // Queue a followup snap request for the same peer.
        let (followup_tx, _followup_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetSnap {
            request: SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                request_id: 0,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::ZERO,
                response_bytes: 0,
            }),
            response: followup_tx,
            priority: Priority::Normal,
        });

        let (tx, mut rx) = oneshot::channel();
        let request = SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
            request_id: 1,
            root_hash: B256::ZERO,
            starting_hash: B256::ZERO,
            limit_hash: B256::ZERO,
            response_bytes: 0,
        });
        fetcher.snap_requests.inflight.insert(
            peer_id,
            VecDeque::from([InflightSnapRequest { request, response: tx, sent: Instant::now() }]),
        );
        fetcher.peers.get_mut(&peer_id).unwrap().state =
            PeerState::GetSnap { inflight: 1, state_ranges: 1 };

        let outcome = fetcher.on_snap_response(peer_id, Ok(resp));

        assert!(matches!(outcome, Some(BlockResponseOutcome::Request(pid, _)) if pid == peer_id));
        assert!(rx.try_recv().is_ok());
    }

    #[reth_concurrency::test]
    async fn test_queued_snap_request_rejected_after_last_peer_disconnects() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());

        // The only connected peer supports snap but is busy, so the request gets queued.
        let peer = B512::random();
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::random(),
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: true,
        });
        fetcher.peers.get_mut(&peer).expect("peer exists").state = PeerState::GetBlockHeaders;

        let (tx, rx) = oneshot::channel();
        fetcher
            .download_requests_tx
            .send(DownloadRequest::GetSnap {
                request: SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                    request_id: 0,
                    root_hash: B256::ZERO,
                    starting_hash: B256::ZERO,
                    limit_hash: B256::ZERO,
                    response_bytes: 0,
                }),
                response: tx,
                priority: Priority::Normal,
            })
            .unwrap();

        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);

        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));
        assert_eq!(fetcher.queued_requests.len(), 1);

        // The only peer disconnects, leaving `self.peers` empty. The still-queued request must
        // resolve immediately instead of waiting for a peer that can never come back.
        fetcher.on_session_closed(&peer);

        assert!(matches!(fetcher.poll(&mut cx), Poll::Pending));
        assert!(fetcher.queued_requests.is_empty());
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::UnsupportedCapability);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn unavailable_snap_responses_yield_to_another_peer() {
        let responses = [
            SnapResponse::BlockAccessLists(BlockAccessListsMessage {
                request_id: 1,
                block_access_lists: BlockAccessLists(vec![None, None]),
            }),
            SnapResponse::AccountRange(AccountRangeMessage {
                request_id: 1,
                accounts: vec![],
                proof: vec![],
            }),
            SnapResponse::StorageRanges(StorageRangesMessage {
                request_id: 1,
                slots: vec![],
                proof: vec![],
            }),
            SnapResponse::ByteCodes(ByteCodesMessage { request_id: 1, codes: vec![] }),
            SnapResponse::BlockAccessLists(BlockAccessListsMessage {
                request_id: 1,
                block_access_lists: BlockAccessLists(vec![]),
            }),
            SnapResponse::BlockAccessLists(BlockAccessListsMessage {
                request_id: 1,
                block_access_lists: BlockAccessLists(vec![
                    None,
                    Some(Bytes::from_static(&[alloy_rlp::EMPTY_LIST_CODE])),
                ]),
            }),
        ];
        for response in responses {
            let manager = PeersManager::new(PeersConfig::default());
            let mut fetcher =
                StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
            let fast = B512::random();
            let other = B512::random();
            for (peer_id, timeout) in [(fast, 10), (other, 50)] {
                fetcher.new_active_peer(NewPeerInfo {
                    peer_id,
                    best_hash: B256::random(),
                    best_number: 100,
                    capabilities: Arc::new(Capabilities::new(vec![])),
                    timeout: Arc::new(AtomicU64::new(timeout)),
                    range_info: None,
                    supports_snap: true,
                });
            }
            assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SupportsSnap), Some(fast));
            let (tx, rx) = oneshot::channel();
            let request = SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                request_id: 1,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::repeat_byte(0xff),
                response_bytes: 1024,
            });
            // A bytecode request pipelined behind it is answered after the unavailable reply.
            let (code_tx, code_rx) = oneshot::channel();
            let code_request = SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
                request_id: 3,
                hashes: vec![B256::ZERO],
                response_bytes: 1024,
            });
            let sent = Instant::now();
            fetcher.snap_requests.inflight.insert(
                fast,
                VecDeque::from([
                    InflightSnapRequest { request, response: tx, sent },
                    InflightSnapRequest { request: code_request, response: code_tx, sent },
                ]),
            );
            fetcher.peers.get_mut(&fast).unwrap().state =
                PeerState::GetSnap { inflight: 2, state_ranges: 1 };
            advance(Duration::from_millis(1)).await;
            let (followup_tx, _followup_rx) = oneshot::channel();
            fetcher.queued_requests.push_back(DownloadRequest::GetSnap {
                request: SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                    request_id: 2,
                    root_hash: B256::random(),
                    starting_hash: B256::ZERO,
                    limit_hash: B256::repeat_byte(0xff),
                    response_bytes: 1024,
                }),
                response: followup_tx,
                priority: Priority::Normal,
            });

            assert_eq!(fetcher.on_snap_response(fast, Ok(response.clone())), None);
            assert_eq!(rx.await.unwrap().unwrap().1, response);
            let code = SnapResponse::ByteCodes(ByteCodesMessage {
                request_id: 3,
                codes: vec![Bytes::from_static(&[0xc0])],
            });
            assert_eq!(fetcher.on_snap_response(fast, Ok(code.clone())), None);
            assert_eq!(code_rx.await.unwrap().unwrap().1, code);
            assert!(fetcher.snap_requests.failures.contains_key(&fast));
            assert_eq!(
                fetcher.next_best_peer(BestPeerRequirements::SupportsSnap),
                Some(other),
                "an unavailable response must not monopolize requests: {response:?}"
            );
            assert!(matches!(
                fetcher.poll_action(),
                PollAction::Ready(FetchAction::BlockRequest { peer_id, .. }) if peer_id == other
            ));

            // A good reply to a request sent after the unavailable one clears it.
            let (response, _rx) = oneshot::channel();
            let request = SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
                request_id: 3,
                hashes: vec![B256::ZERO],
                response_bytes: 1024,
            });
            let retry = DownloadRequest::GetSnap { request, response, priority: Priority::Normal };
            fetcher.prepare_block_request(fast, retry);
            assert_eq!(fetcher.on_snap_response(fast, Ok(code)), None);
            assert_eq!(fetcher.peers[&fast].last_bad_response, None);
            assert!(!fetcher.snap_requests.failures.contains_key(&fast));
        }
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn snap_requests_wait_for_a_busy_peer_without_blocking_others() {
        let (mut fetcher, busy, failed) = fetcher_with_busy_and_failed_snap_peers();
        // An old failure of the busy peer doesn't count, so it is still worth waiting for.
        fetcher.snap_requests.record_response(busy, true, Instant::now());
        advance(INITIAL_REQUEST_TIMEOUT).await;
        fetcher.snap_requests.record_response(failed, true, Instant::now());
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let client = fetcher.client();
        let _snap = client.get_byte_codes(GetByteCodesMessage {
            request_id: 1,
            hashes: vec![],
            response_bytes: 0,
        });

        // The failed peer still serves other requests, sent with the held one or after it.
        for _ in 0..2 {
            let _bodies = client.get_block_bodies(vec![B256::ZERO]);
            assert!(matches!(
                fetcher.poll(&mut cx),
                Poll::Ready(FetchAction::BlockRequest {
                    peer_id,
                    request: BlockRequest::GetBlockBodies(_),
                }) if peer_id == failed
            ));
            // Serving them doesn't make it take the held request.
            let bodies = Ok(vec![Default::default()]);
            assert_eq!(fetcher.on_block_bodies_response(failed, bodies), None);
        }
        assert!(fetcher.poll(&mut cx).is_pending());

        // The held request goes to the busy peer once it has answered.
        let served = SnapResponse::ByteCodes(ByteCodesMessage {
            request_id: 0,
            codes: vec![Bytes::from_static(&[1])],
        });
        assert!(matches!(
            fetcher.on_snap_response(busy, Ok(served)),
            Some(BlockResponseOutcome::Request(peer_id, BlockRequest::GetSnap(_)))
                if peer_id == busy
        ));
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn only_snap_requests_the_better_peer_has_no_room_for_are_held() {
        let (mut fetcher, busy, _) = fetcher_with_busy_and_failed_snap_peers();
        fetcher.peers.get_mut(&busy).unwrap().state =
            PeerState::GetSnap { inflight: 2, state_ranges: MAX_INFLIGHT_SNAP_STATE_RANGES };
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let client = fetcher.client();
        let _range = client.get_account_range(GetAccountRangeMessage {
            request_id: 1,
            root_hash: B256::ZERO,
            starting_hash: B256::ZERO,
            limit_hash: B256::repeat_byte(0xff),
            response_bytes: 0,
        });
        let _code = client.get_byte_codes(GetByteCodesMessage {
            request_id: 2,
            hashes: vec![],
            response_bytes: 0,
        });

        // The busy peer's range places are taken, but it still has room for the code request.
        assert!(matches!(
            fetcher.poll(&mut cx),
            Poll::Ready(FetchAction::BlockRequest { peer_id, request: BlockRequest::GetSnap(request) })
                if peer_id == busy && request.request_id() == 2
        ));
        assert!(fetcher.poll(&mut cx).is_pending());
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn held_snap_requests_go_to_the_failed_peer_once_no_better_one_is_left() {
        for case in ["failed", "failed before", "closing", "closed", "cooled down"] {
            let (mut fetcher, busy, failed) = fetcher_with_busy_and_failed_snap_peers();
            let mut cx = Context::from_waker(futures::task::noop_waker_ref());
            let _snap = fetcher.client().get_byte_codes(GetByteCodesMessage {
                request_id: 1,
                hashes: vec![],
                response_bytes: 0,
            });
            advance(INITIAL_REQUEST_TIMEOUT - Duration::from_millis(1)).await;
            assert!(fetcher.poll(&mut cx).is_pending(), "{case}");

            match case {
                "failed" => {
                    let outcome = fetcher.on_snap_response(busy, Err(RequestError::Timeout));
                    assert_eq!(outcome, None);
                }
                "failed before" => {
                    fetcher.snap_requests.record_response(busy, true, Instant::now());
                }
                "closing" => fetcher.on_pending_disconnect(&busy),
                "closed" => {
                    fetcher.snap_requests.record_response(busy, true, Instant::now());
                    fetcher.on_session_closed(&busy);
                    assert!(!fetcher.snap_requests.failures.contains_key(&busy));
                }
                _ => advance(Duration::from_millis(1)).await,
            }

            assert!(
                matches!(
                    fetcher.poll(&mut cx),
                    Poll::Ready(FetchAction::BlockRequest { peer_id, .. }) if peer_id == failed
                ),
                "{case}"
            );
        }
    }

    // Hash with `n` in its low bytes, so test ranges order by `n`.
    fn key(n: u64) -> B256 {
        B256::left_padding_from(&n.to_be_bytes())
    }

    // `starting_hash` and `limit_hash` of a one-account storage request, and the slots served.
    fn storage(
        from: u64,
        limit: u64,
        slots: impl IntoIterator<Item = u64>,
        proof: bool,
    ) -> (SnapProtocolMessage, SnapResponse) {
        let request = SnapProtocolMessage::GetStorageRanges(GetStorageRangesMessage {
            request_id: 1,
            root_hash: B256::ZERO,
            account_hashes: vec![B256::repeat_byte(0x22)],
            starting_hash: key(from).into(),
            limit_hash: key(limit).into(),
            response_bytes: 512 * 1024,
        });
        let response = SnapResponse::StorageRanges(StorageRangesMessage {
            request_id: 1,
            slots: vec![slots
                .into_iter()
                .map(|n| StorageData::from_value(key(n), U256::from(1)))
                .collect()],
            proof: if proof { vec![Bytes::from_static(&[0xc0])] } else { Vec::new() },
        });
        (request, response)
    }

    // `requested` bytecode hashes, and `served` codes of `len` bytes each.
    fn byte_codes(
        requested: usize,
        served: usize,
        len: usize,
    ) -> (SnapProtocolMessage, SnapResponse) {
        let request = SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
            request_id: 1,
            hashes: vec![B256::random(); requested],
            response_bytes: 512 * 1024,
        });
        let response = SnapResponse::ByteCodes(ByteCodesMessage {
            request_id: 1,
            codes: vec![Bytes::from(vec![0x60; len]); served],
        });
        (request, response)
    }

    // `starting_hash` and `limit_hash` of an account range request, and the accounts served.
    fn account_range(
        from: u64,
        limit: u64,
        accounts: impl IntoIterator<Item = u64>,
        proof: bool,
    ) -> (SnapProtocolMessage, SnapResponse) {
        let request = SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
            request_id: 1,
            root_hash: B256::ZERO,
            starting_hash: key(from),
            limit_hash: key(limit),
            response_bytes: 512 * 1024,
        });
        let response = SnapResponse::AccountRange(AccountRangeMessage {
            request_id: 1,
            accounts: accounts
                .into_iter()
                .map(|n| AccountData::from_trie_account(key(n), &Default::default()))
                .collect(),
            proof: if proof { vec![Bytes::from_static(&[0xc0])] } else { Vec::new() },
        });
        (request, response)
    }

    #[test_case(storage(5, u64::MAX, [5], true), true; "one-slot storage continuation")]
    #[test_case(
        (
            SnapProtocolMessage::GetStorageRanges(GetStorageRangesMessage {
                request_id: 1,
                root_hash: B256::ZERO,
                account_hashes: vec![B256::repeat_byte(0x22), B256::repeat_byte(0x33)],
                starting_hash: B256::ZERO.into(),
                limit_hash: B256::repeat_byte(0xff).into(),
                response_bytes: 512 * 1024,
            }),
            storage(0, u64::MAX, [5], false).1,
        ),
        true;
        "one of two storage tries"
    )]
    #[test_case(byte_codes(128, 1, 100), true; "one of many bytecodes")]
    #[test_case(account_range(5, u64::MAX, [5], true), true; "one-account range continuation")]
    #[test_case(storage(5, u64::MAX, 5..5 + 8193, true), false; "page cut at the byte budget")]
    #[test_case(storage(0, u64::MAX, [5, 6], false), false; "storage trie served whole")]
    #[test_case(storage(5, 5, [5], true), false; "range reaching its limit")]
    #[test_case(account_range(0, u64::MAX, [5, 6], false), false; "account trie served whole")]
    #[test_case(account_range(5, 5, [5], true), false; "account range reaching its limit")]
    #[test_case(
        (
            storage(5, 5, [5], true).0,
            SnapResponse::StorageRanges(StorageRangesMessage {
                request_id: 1,
                slots: vec![],
                proof: vec![Bytes::from_static(&[0xc0])],
            }),
        ),
        false;
        "proof of an empty suffix without ranges"
    )]
    #[test_case(byte_codes(2, 2, 100), false; "every bytecode")]
    fn short_snap_responses_yield_to_another_peer(
        (request, response): (SnapProtocolMessage, SnapResponse),
        yields: bool,
    ) {
        reth_concurrency::sync::Runtime::new().run_async(move || async move {
            let manager = PeersManager::new(PeersConfig::default());
            let mut fetcher =
                StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
            let fast = B512::random();
            let other = B512::random();
            for (peer_id, timeout) in [(fast, 10), (other, 50)] {
                fetcher.new_active_peer(NewPeerInfo {
                    peer_id,
                    best_hash: B256::random(),
                    best_number: 100,
                    capabilities: Arc::new(Capabilities::new(vec![])),
                    timeout: Arc::new(AtomicU64::new(timeout)),
                    range_info: None,
                    supports_snap: true,
                });
            }
            let (tx, rx) = oneshot::channel();
            fetcher.snap_requests.inflight.insert(
                fast,
                VecDeque::from([InflightSnapRequest {
                    request,
                    response: tx,
                    sent: Instant::now(),
                }]),
            );
            fetcher.peers.get_mut(&fast).unwrap().state =
                PeerState::GetSnap { inflight: 1, state_ranges: 1 };

            fetcher.on_snap_response(fast, Ok(response.clone()));

            assert_eq!(rx.await.unwrap().unwrap().1, response);
            let expected = if yields { other } else { fast };
            assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SupportsSnap), Some(expected));

            // It has the state, so requests don't wait for the other peer once that one is busy.
            fetcher.peers.get_mut(&other).unwrap().state =
                PeerState::GetSnap { inflight: MAX_INFLIGHT_SNAP_REQUESTS, state_ranges: 0 };
            assert!(!fetcher.awaits_busy_snap_peer(&BestPeerRequirements::SupportsSnap));
        });
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn rotates_header_retries_until_a_peer_can_serve_the_target() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let fast = B512::random();
        let slow = B512::random();
        for (peer_id, timeout) in [(fast, 10), (slow, 50)] {
            fetcher.new_active_peer(NewPeerInfo {
                peer_id,
                best_hash: Default::default(),
                best_number: 1,
                capabilities: Arc::new(Capabilities::new(vec![])),
                timeout: Arc::new(AtomicU64::new(timeout)),
                range_info: None,
                supports_snap: false,
            });
        }

        // Both peers initially lack the target. The slower peer catches up on its second request.
        let target = Header { number: 2, ..Default::default() };
        for (expected, headers) in
            [(fast, vec![]), (slow, vec![]), (fast, vec![]), (slow, vec![target])]
        {
            let (response, rx) = oneshot::channel();
            fetcher.queued_requests.push_back(DownloadRequest::GetBlockHeaders {
                request: HeadersRequest::falling(2u64.into(), 1),
                response,
                priority: Priority::High,
            });
            let PollAction::Ready(FetchAction::BlockRequest { peer_id, .. }) =
                fetcher.poll_action()
            else {
                panic!("expected header request")
            };
            assert_eq!(peer_id, expected);
            advance(Duration::from_millis(1)).await;
            assert_eq!(fetcher.on_block_headers_response(peer_id, Ok(headers.clone())), None);
            assert_eq!(rx.await.unwrap().unwrap().1, headers);
        }
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), Some(slow));
    }

    #[reth_concurrency::test]
    async fn skips_canceled_queued_downloads() {
        let (mut fetcher, peer_id) = fetcher_with_peer();
        let client = fetcher.client();
        drop(client.get_block_body(key(1)));
        let _first = client.get_block_body(key(2));
        let canceled = client.get_block_body(key(3));
        let _next = client.get_block_body(key(4));

        let waker = noop_waker();
        let Poll::Ready(FetchAction::BlockRequest { request, .. }) =
            fetcher.poll(&mut Context::from_waker(&waker))
        else {
            panic!("expected a body request")
        };
        assert_eq!(request, BlockRequest::GetBlockBodies(GetBlockBodies(vec![key(2)])));

        // Cancel while queued, before the response triggers an immediate followup.
        drop(canceled);
        let outcome = fetcher.on_block_bodies_response(peer_id, Ok(vec![Default::default()]));
        let expected = BlockRequest::GetBlockBodies(GetBlockBodies(vec![key(4)]));
        assert_eq!(outcome, Some(BlockResponseOutcome::Request(peer_id, expected)));
    }

    #[reth_concurrency::test]
    async fn snap_pipeline_is_bounded_and_keeps_other_downloads_exclusive() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peer = B512::random();
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::ZERO,
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: true,
        });
        let mut responses = Vec::new();
        for id in 1..=MAX_INFLIGHT_SNAP_REQUESTS as u64 + 1 {
            let (response, rx) = oneshot::channel();
            responses.push(rx);
            fetcher.queued_requests.push_back(DownloadRequest::GetSnap {
                request: SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
                    request_id: id,
                    hashes: vec![B256::ZERO],
                    response_bytes: 512 * 1024,
                }),
                response,
                priority: Priority::Normal,
            });
        }
        for _ in 0..MAX_INFLIGHT_SNAP_REQUESTS {
            assert!(matches!(
                fetcher.poll_action(),
                PollAction::Ready(FetchAction::BlockRequest { peer_id, .. }) if peer_id == peer
            ));
        }
        assert!(matches!(fetcher.poll_action(), PollAction::NoRequests));
        assert_eq!(fetcher.queued_requests.len(), 1);
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), None);
        for id in 1..=MAX_INFLIGHT_SNAP_REQUESTS as u64 + 1 {
            let response = SnapResponse::ByteCodes(ByteCodesMessage {
                request_id: id,
                codes: vec![Bytes::from_static(&[0xc0])],
            });
            let outcome = fetcher.on_snap_response(peer, Ok(response.clone()));
            if id == 1 {
                assert!(
                    matches!(outcome, Some(BlockResponseOutcome::Request(pid, _)) if pid == peer)
                );
                assert_eq!(fetcher.snap_requests.inflight[&peer].len(), MAX_INFLIGHT_SNAP_REQUESTS);
            }
            assert_eq!(responses.remove(0).await.unwrap().unwrap().1, response);
            if id <= MAX_INFLIGHT_SNAP_REQUESTS as u64 {
                assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), None);
            }
        }
        assert!(fetcher.snap_requests.inflight.is_empty());
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::None), Some(peer));
    }

    #[reth_concurrency::test]
    async fn disconnect_cancels_every_request_in_the_snap_pipeline() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peer = B512::random();
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::ZERO,
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: true,
        });
        let mut responses = Vec::new();
        for id in 1..=MAX_INFLIGHT_SNAP_REQUESTS as u64 {
            let (response, rx) = oneshot::channel();
            responses.push(rx);
            fetcher.prepare_block_request(
                peer,
                DownloadRequest::GetSnap {
                    request: SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
                        request_id: id,
                        hashes: vec![B256::ZERO],
                        response_bytes: 512 * 1024,
                    }),
                    response,
                    priority: Priority::Normal,
                },
            );
        }
        fetcher.on_pending_disconnect(&peer);
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SupportsSnap), None);
        fetcher.on_session_closed(&peer);
        for response in responses {
            assert_eq!(response.await.unwrap().unwrap_err(), RequestError::ConnectionDropped);
        }
        assert!(fetcher.snap_requests.inflight.is_empty());
    }

    #[reth_concurrency::test]
    async fn two_state_ranges_per_peer_leave_room_for_other_snap_requests() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peer = B512::random();
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::ZERO,
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: true,
        });
        let requests = [
            SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                request_id: 1,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::repeat_byte(0xff),
                response_bytes: 512 * 1024,
            }),
            SnapProtocolMessage::GetStorageRanges(GetStorageRangesMessage {
                request_id: 2,
                root_hash: B256::ZERO,
                account_hashes: vec![B256::ZERO],
                starting_hash: B256::ZERO.into(),
                limit_hash: B256::repeat_byte(0xff).into(),
                response_bytes: 512 * 1024,
            }),
            SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                request_id: 3,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::repeat_byte(0xff),
                response_bytes: 512 * 1024,
            }),
            SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
                request_id: 4,
                hashes: vec![B256::ZERO],
                response_bytes: 512 * 1024,
            }),
        ];
        let mut responses = Vec::new();
        for request in requests {
            let (response, rx) = oneshot::channel();
            responses.push(rx);
            fetcher.queued_requests.push_back(DownloadRequest::GetSnap {
                request,
                response,
                priority: Priority::Normal,
            });
        }

        // The account and storage ranges take the peer's two range places, so the second account
        // range waits while the code request behind it is sent.
        let sent = |action| match action {
            PollAction::Ready(FetchAction::BlockRequest {
                request: BlockRequest::GetSnap(request),
                ..
            }) => Some(request.request_id()),
            _ => None,
        };
        assert_eq!(sent(fetcher.poll_action()), Some(1));
        assert_eq!(sent(fetcher.poll_action()), Some(2));
        assert_eq!(sent(fetcher.poll_action()), Some(4));
        assert_eq!(sent(fetcher.poll_action()), None);
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SnapStateRange), None);
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SupportsSnap), Some(peer));

        // The finished account range frees a place for the waiting one.
        let range = SnapResponse::AccountRange(AccountRangeMessage {
            request_id: 1,
            accounts: vec![],
            proof: vec![Bytes::from_static(&[0xc0])],
        });
        let outcome = fetcher.on_snap_response(peer, Ok(range.clone()));
        assert!(matches!(
            outcome,
            Some(BlockResponseOutcome::Request(_, BlockRequest::GetSnap(request)))
                if request.request_id() == 3
        ));
        assert_eq!(responses.remove(0).await.unwrap().unwrap().1, range);
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SnapStateRange), None);
    }

    #[reth_concurrency::test]
    async fn busy_snap_peer_drains_for_a_queued_download() {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peer = B512::random();
        fetcher.new_active_peer(NewPeerInfo {
            peer_id: peer,
            best_hash: B256::ZERO,
            best_number: 100,
            capabilities: Arc::new(Capabilities::new(vec![])),
            timeout: Arc::new(AtomicU64::new(10)),
            range_info: None,
            supports_snap: true,
        });
        let code_request = |request_id| DownloadRequest::GetSnap {
            request: SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
                request_id,
                hashes: vec![B256::ZERO],
                response_bytes: 512 * 1024,
            }),
            response: oneshot::channel().0,
            priority: Priority::Normal,
        };
        let codes = |request_id| {
            Ok(SnapResponse::ByteCodes(ByteCodesMessage {
                request_id,
                codes: vec![Bytes::from_static(&[0xc0])],
            }))
        };
        fetcher.prepare_block_request(peer, code_request(1));
        fetcher.prepare_block_request(peer, code_request(2));
        let (headers_tx, _headers_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetBlockHeaders {
            request: HeadersRequest::falling(1u64.into(), 1),
            response: headers_tx,
            priority: Priority::Normal,
        });
        // A live receiver, so the queued code request is not skipped as canceled.
        let (code_tx, _code_rx) = oneshot::channel();
        fetcher.queued_requests.push_back(DownloadRequest::GetSnap {
            request: SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
                request_id: 3,
                hashes: vec![B256::ZERO],
                response_bytes: 512 * 1024,
            }),
            response: code_tx,
            priority: Priority::Normal,
        });

        // The queued headers need the peer idle, so it takes no more code requests.
        assert_eq!(fetcher.next_best_peer(BestPeerRequirements::SupportsSnap), None);
        assert!(fetcher.on_snap_response(peer, codes(1)).is_none());

        // Once its last code request is answered, the headers go next.
        assert!(matches!(
            fetcher.on_snap_response(peer, codes(2)),
            Some(BlockResponseOutcome::Request(_, BlockRequest::GetBlockHeaders(_)))
        ));
    }
}
