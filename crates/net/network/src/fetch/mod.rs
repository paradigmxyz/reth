//! Fetch data from the network.

mod client;

pub use client::FetchClient;

use crate::{eth_requests::SOFT_RESPONSE_LIMIT, message::BlockRequest, session::BlockRangeInfo};
use alloy_primitives::B256;
use alloy_rlp::Encodable;
use futures::StreamExt;
use reth_concurrency::_async::time::{sleep_until, Instant, Sleep};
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
    future::Future,
    ops::RangeInclusive,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{
    mpsc::{self, UnboundedReceiver, UnboundedSender},
    oneshot,
};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::trace;

type InflightHeadersRequest<H> = Request<HeadersRequest, PeerRequestResult<Vec<H>>>;
type InflightBodiesRequest<B> = Request<(), PeerRequestResult<Vec<B>>>;
type InflightReceiptsRequest<R> = Request<(), PeerRequestResult<ReceiptsResponse<R>>>;
type InflightBlockAccessListsRequest = Request<(), PeerRequestResult<BlockAccessLists>>;

/// A `snap/2` response leaving part of its request unserved is likely bad below this fraction of
/// the byte budget. The margin covers servers estimating sizes loosely, and bounds how much a peer
/// serving small pages can slow a download.
const MIN_PARTIAL_SNAP_RESPONSE_DIVISOR: u64 = 8;

/// A `snap/2` reply is overdue once it takes this many times longer than replies usually do.
const OVERDUE_SNAP_REPLY_FACTOR: u32 = 2;

/// Shortest time after which a `snap/2` reply is overdue. Reply times vary with what is requested,
/// so a lower value would mostly ask a second peer for replies that are about to arrive.
const MIN_OVERDUE_SNAP_REPLY: Duration = Duration::from_millis(500);

/// Time after which a `snap/2` reply is overdue while no peer has answered yet.
const INITIAL_OVERDUE_SNAP_REPLY: Duration = Duration::from_secs(2);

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
    /// Currently active `snap/2` requests, the peers that recently failed one and how long replies
    /// take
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
    /// Receiver for peers that sent an invalid response
    bad_messages_rx: UnboundedReceiver<PeerId>,
    /// Sender for peers that sent an invalid response, used to detach a [`FetchClient`]
    bad_messages_tx: UnboundedSender<PeerId>,
}

// === impl StateSyncer ===

impl<N: NetworkPrimitives> StateFetcher<N> {
    pub(crate) fn new(peers_handle: PeersHandle, num_active_peers: Arc<AtomicUsize>) -> Self {
        let (download_requests_tx, download_requests_rx) = mpsc::unbounded_channel();
        let (bad_messages_tx, bad_messages_rx) = mpsc::unbounded_channel();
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
            bad_messages_rx,
            bad_messages_tx,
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
                last_bad_message: None,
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
    /// This cancels also inflight request and sends an error to the receiver. A `snap/2` request
    /// goes to another peer instead if one is left to ask. Queued `snap/2` and optional BAL
    /// requests fail too once no connected peer can serve them.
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
        self.on_snap_response(*peer, Err(RequestError::ConnectionDropped));
        self.snap_requests.failures.remove(peer);
        self.fail_unsupported_requests();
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
        self.fail_unsupported_requests();
    }

    /// Returns the best idle peer for the request.
    ///
    /// Prefers a usable last response and no invalid one, then better history coverage for the
    /// request, then a lower timeout. If all eligible peers are flagged, the one flagged longest
    /// ago wins.
    fn next_best_peer(&self, requirement: BestPeerRequirements) -> Option<PeerId> {
        // filter out peers that aren't idle or don't meet the requirement
        let mut idle = self
            .peers
            .iter()
            .filter(|(id, peer)| peer.state.is_idle() && peer.satisfies(id, &requirement));

        let mut best_peer = idle.next()?;

        for maybe_better in idle {
            // Prefer a usable response. If every eligible peer is flagged, retry the one
            // flagged longest ago so peers that catch up get another chance.
            if maybe_better.1.last_flagged() < best_peer.1.last_flagged() {
                best_peer = maybe_better;
                continue
            }
            if maybe_better.1.last_flagged() > best_peer.1.last_flagged() {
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

    /// Returns the connected peers that negotiated `snap/2`.
    fn connected_snap_peers(&self) -> impl Iterator<Item = (&PeerId, &Peer)> {
        self.peers
            .iter()
            .filter(|(_, peer)| !matches!(peer.state, PeerState::Closing) && peer.supports_snap)
    }

    /// Returns the connected peers that negotiated `snap/2` and may have the requested data.
    fn snap_peers(&self, request: &SnapRequest) -> impl Iterator<Item = (&PeerId, &Peer)> {
        self.connected_snap_peers().filter(|(peer_id, _)| !request.unavailable.contains(peer_id))
    }

    /// Returns whether the queued request is a `snap/2` request that has to wait because the best
    /// peer that may have its data is busy. Peers that recently failed a request or sent an invalid
    /// response come last.
    ///
    /// The busy peer answers or times out within [`INITIAL_REQUEST_TIMEOUT`]. Older failures don't
    /// count, so peers that caught up are asked again.
    ///
    /// Over a hundred requests can wait at once, so one scan of the queue ranks the peers only once
    /// and keeps them in `ranked_peers`.
    fn is_held(
        &self,
        request: &DownloadRequest<N>,
        ranked_peers: &mut Option<Vec<((bool, bool), PeerId)>>,
    ) -> bool {
        let DownloadRequest::GetSnap(request) = request else { return false };
        ranked_peers
            .get_or_insert_with(|| self.ranked_snap_peers())
            .iter()
            .find(|(_, peer_id)| !request.unavailable.contains(peer_id))
            .is_some_and(|((_, is_busy), _)| *is_busy)
    }

    /// Returns the connected `snap/2` peers, best first, with whether each one recently failed a
    /// request or sent an invalid response, and whether it is busy.
    fn ranked_snap_peers(&self) -> Vec<((bool, bool), PeerId)> {
        let mut peers = Vec::new();
        // `collect` would step through the map with `next`, which takes twice as long.
        self.connected_snap_peers().for_each(|(peer_id, peer)| {
            let has_failed = self.snap_requests.failed_recently(peer_id) ||
                peer.last_bad_message
                    .is_some_and(|reported| reported.elapsed() < INITIAL_REQUEST_TIMEOUT);
            peers.push(((has_failed, !peer.state.is_idle()), *peer_id));
        });
        peers.sort_unstable_by_key(|(rank, _)| *rank);
        peers
    }

    /// Returns the next action to return
    fn poll_action(&mut self) -> PollAction {
        if self.queued_requests.is_empty() {
            return PollAction::NoRequests
        }

        // Spares the search below while every peer is busy.
        if !self.peers.values().any(|peer| peer.state.is_idle()) {
            return PollAction::NoPeersAvailable
        }

        let mut ranked_snap_peers = None;
        let mut try_bals = true;
        let mut position = 0;
        while let Some(req) = self.queued_requests.get(position) {
            if req.is_canceled() {
                self.queued_requests.remove(position);
                continue
            }
            let search = match req {
                // All need the same peers, so if one has to wait, so do later ones.
                DownloadRequest::GetBlockAccessLists { .. } => std::mem::take(&mut try_bals),
                _ => !self.is_held(req, &mut ranked_snap_peers),
            };
            if search && let Some(peer_id) = self.next_best_peer(req.best_peer_requirements()) {
                let req = self.queued_requests.remove(position).expect("valid request index");
                let request = self.prepare_block_request(peer_id, req);
                return PollAction::Ready(FetchAction::BlockRequest { peer_id, request })
            }
            position += 1;
        }

        PollAction::NoPeersAvailable
    }

    /// Advance the state the syncer
    pub(crate) fn poll(&mut self, cx: &mut Context<'_>) -> Poll<FetchAction> {
        // drain buffered actions first
        loop {
            // A caller reports an invalid response before it retries the request, so this is known
            // before a peer is picked for the retry.
            while let Ok(peer_id) = self.bad_messages_rx.try_recv() {
                if let Some(peer) = self.peers.get_mut(&peer_id) {
                    peer.last_bad_message = Some(Instant::now());
                }
            }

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
                            Priority::High => self.queue_ahead_of_normal(request),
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
                return self.poll_overdue_snap_request(cx)
            }
            // New requests only arrive here, so canceled ones can't pile up.
            self.queued_requests.retain(|req| !req.is_canceled());
        }
    }

    /// Asks a second peer for an overdue `snap/2` reply, since a single late one can hold up a
    /// whole download. The first usable reply completes the request.
    ///
    /// Registers `cx` to be woken when the next reply becomes overdue.
    fn poll_overdue_snap_request(&mut self, cx: &mut Context<'_>) -> Poll<FetchAction> {
        let awaited = || {
            let inflight = self.snap_requests.inflight.iter().enumerate();
            inflight.filter(|(_, inflight)| !inflight.request.response.is_closed())
        };
        // One request at a time, oldest first. On a slow connection every reply is late, and more
        // copies would only slow them down.
        if awaited().any(|(_, inflight)| inflight.peers.len() > 1) {
            return Poll::Pending
        }

        let now = Instant::now();
        let overdue_after = self.snap_requests.overdue_after();
        let overdue_at = |inflight: &InflightSnapRequest| inflight.peers[0].1 + overdue_after;
        let mut overdue = awaited().filter(|(_, inflight)| overdue_at(inflight) <= now);
        let next = overdue.find_map(|(index, inflight)| {
            // A peer known for short pages could answer first, and the full page on its way would
            // be dropped.
            let (peer_id, _) = self
                .snap_peers(&inflight.request)
                .filter(|(peer_id, peer)| {
                    peer.state.is_idle() &&
                        peer.last_flagged().is_none() &&
                        !self.snap_requests.failed_recently(peer_id)
                })
                .min_by_key(|(_, peer)| peer.timeout())?;
            Some((index, *peer_id))
        });
        if let Some((index, peer_id)) = next {
            let inflight = &mut self.snap_requests.inflight[index];
            let (late, _) = inflight.peers[0];
            inflight.peers.push((peer_id, now));
            let request = BlockRequest::GetSnap(Box::new(inflight.request.message.clone()));
            // Other requests shouldn't wait for the late peer until it answers.
            self.snap_requests.record_response(late, true);
            if let Some(peer) = self.peers.get_mut(&peer_id) {
                peer.state = PeerState::GetSnap;
            }
            return Poll::Ready(FetchAction::BlockRequest { peer_id, request })
        }

        // Those already overdue wait for an idle peer instead.
        let upcoming = awaited().map(|(_, inflight)| overdue_at(inflight));
        if let Some(next) = upcoming.filter(|overdue| *overdue > now).min() {
            let timer =
                self.snap_requests.overdue_timer.get_or_insert_with(|| Box::pin(sleep_until(next)));
            timer.as_mut().reset(next);
            if timer.as_mut().poll(cx).is_ready() {
                cx.waker().wake_by_ref();
            }
        }
        Poll::Pending
    }

    /// Returns `true` if `request` cannot be served by any currently connected peer and should
    /// fail immediately instead of waiting for future peer churn.
    fn should_fail_fast(&self, request: &DownloadRequest<N>) -> bool {
        match request {
            DownloadRequest::GetSnap(request) => self.snap_peers(request).next().is_none(),
            _ => request.is_optional_bal() && !self.has_eth71_peer(),
        }
    }

    /// Fails optional BAL/snap requests that lost their capable peer while queued, instead of
    /// letting them wait for future peer churn.
    ///
    /// Has to run whenever a peer is removed or starts closing, because polling doesn't check this.
    fn fail_unsupported_requests(&mut self) {
        let mut position = 0;
        while let Some(req) = self.queued_requests.get(position) {
            if self.should_fail_fast(req) {
                let req = self.queued_requests.remove(position).expect("valid request index");
                req.send_err_response(RequestError::UnsupportedCapability);
            } else {
                position += 1;
            }
        }
    }

    /// Queues the request behind the high-priority ones and ahead of the normal ones.
    fn queue_ahead_of_normal(&mut self, request: DownloadRequest<N>) {
        let next = self.queued_requests.iter().position(|req| req.is_normal_priority());
        self.queued_requests.insert(next.unwrap_or(self.queued_requests.len()), request);
    }

    /// Handles a new request to a peer.
    ///
    /// Caution: this assumes the peer exists and is idle
    fn prepare_block_request(&mut self, peer_id: PeerId, req: DownloadRequest<N>) -> BlockRequest {
        // update the peer's state
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            peer.state = req.peer_state();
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
            DownloadRequest::GetSnap(request) => {
                let message = Box::new(request.message.clone());
                let peers = vec![(peer_id, Instant::now())];
                self.snap_requests.inflight.push(InflightSnapRequest { request, peers });
                BlockRequest::GetSnap(message)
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
        let mut ranked_snap_peers = None;
        let req_idx = self.queued_requests.iter().position(|req| {
            !req.is_canceled() &&
                !self.is_held(req, &mut ranked_snap_peers) &&
                peer.satisfies(&peer_id, &req.best_peer_requirements())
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
    ///
    /// Peers differ in the state they hold, so a request goes back to the queue after an error or a
    /// response without usable data. The caller only learns of it once no connected peer is left to
    /// ask.
    pub(crate) fn on_snap_response(
        &mut self,
        peer_id: PeerId,
        res: RequestResult<SnapResponse>,
    ) -> Option<BlockResponseOutcome> {
        // Unavailable data and short partial pages are valid answers, but another peer should serve
        // next. Missing BAL entries can also block ordered catch-up despite later lists.
        let is_failure = res.as_ref().map_or(true, |response| response.is_missing_data());
        let mut is_likely_bad_response = is_failure;

        // The request is gone if a second peer was asked too and answered first.
        let finished = self.snap_requests.finish(&peer_id);
        if let Some((index, asked)) = finished {
            let inflight = &mut self.snap_requests.inflight[index];
            is_likely_bad_response |= res
                .as_ref()
                .is_ok_and(|response| inflight.request.is_short_partial_response(response));
            if res.as_ref().is_ok_and(|response| !response.is_unusable()) {
                let request = self.snap_requests.inflight.remove(index).request;
                let _ = request.response.send(res.map(|response| (peer_id, response).into()));
                if !is_likely_bad_response {
                    self.snap_requests.record_reply_time(asked.elapsed());
                }
            } else {
                let err = res.as_ref().err();
                trace!(target: "net::snap", ?peer_id, ?err, "Peer didn't serve the snap request");
                inflight.request.record_failure(peer_id, res);
                // Otherwise a second peer may still answer.
                if inflight.peers.is_empty() {
                    let request = self.snap_requests.inflight.remove(index).request;
                    self.pass_on_snap_request(request);
                }
            }
        }
        if let Some(peer) = self.peers.get_mut(&peer_id) {
            // A late response can't be checked for a short page, since its request is gone.
            if finished.is_some() || is_likely_bad_response {
                peer.last_bad_response = is_likely_bad_response.then(Instant::now);
            }
            self.snap_requests.record_response(peer_id, is_failure);

            if peer.state.on_request_finished() && !is_likely_bad_response {
                return self.followup_request(peer_id)
            }
        }
        None
    }

    /// Queues a `snap/2` request again that a peer failed to serve, or completes it with that
    /// failure if no connected peer is left to ask. Drops it if its caller gave up.
    fn pass_on_snap_request(&mut self, request: SnapRequest) {
        let request = DownloadRequest::GetSnap(request);
        if request.is_canceled() || self.should_fail_fast(&request) {
            request.send_err_response(RequestError::UnsupportedCapability);
        } else {
            // Ahead of new requests, but behind the retries of callers.
            self.queue_ahead_of_normal(request);
        }
    }

    /// Returns a new [`FetchClient`] that can send requests to this type.
    pub(crate) fn client(&self) -> FetchClient<N> {
        FetchClient {
            request_tx: self.download_requests_tx.clone(),
            peers_handle: self.peers_handle.clone(),
            num_active_peers: Arc::clone(&self.num_active_peers),
            bad_messages_tx: self.bad_messages_tx.clone(),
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
    /// When a caller last reported an invalid response, kept until the session closes.
    last_bad_message: Option<Instant>,
    /// Tracks the range info for the peer.
    range_info: Option<BlockRangeInfo>,
    /// Whether the connection negotiated `snap/2` and can serve [`DownloadRequest::GetSnap`].
    supports_snap: bool,
}

impl Peer {
    fn timeout(&self) -> u64 {
        self.timeout.load(Ordering::Relaxed)
    }

    /// When the peer last sent an unusable or invalid response.
    fn last_flagged(&self) -> Option<Instant> {
        self.last_bad_response.max(self.last_bad_message)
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

    /// Returns whether this peer, known as `peer_id`, can serve requests with the given hard
    /// requirements.
    fn satisfies(&self, peer_id: &PeerId, requirement: &BestPeerRequirements) -> bool {
        match requirement {
            BestPeerRequirements::EthVersion(ver) => self.capabilities.supports_eth_at_least(ver),
            BestPeerRequirements::SupportsSnap { except } => {
                self.supports_snap && !except.contains(peer_id)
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
            BestPeerRequirements::SupportsSnap { .. } => false,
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
    /// Peer is handling a `snap/2` request.
    GetSnap,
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

// Tracks `snap/2` requests and how peers answer them, apart from the state shared by all request
// types.
#[derive(Debug, Default)]
struct SnapRequests {
    // Currently active requests, in the order they were sent.
    inflight: Vec<InflightSnapRequest>,
    // When a peer's last request failed, returned no data or was late, so that another peer was
    // asked too. Unlike `Peer::last_bad_response`, short pages don't set it and replies to other
    // requests don't clear it.
    failures: HashMap<PeerId, Instant>,
    // How long replies take on average, once there was one that wasn't likely bad.
    reply_time: Option<Duration>,
    // Wakes the fetcher when the next reply becomes overdue.
    overdue_timer: Option<Pin<Box<Sleep>>>,
}

impl SnapRequests {
    // Takes the peer off its request, which stays in flight. Returns the request's index and when
    // the peer was asked, or `None` if another peer already completed the request.
    fn finish(&mut self, peer_id: &PeerId) -> Option<(usize, Instant)> {
        self.inflight.iter_mut().enumerate().find_map(|(index, inflight)| {
            let peer = inflight.peers.iter().position(|(id, _)| id == peer_id)?;
            Some((index, inflight.peers.remove(peer).1))
        })
    }

    // Averages in how long a peer took for a reply, weighted like TCP's round-trip estimate.
    fn record_reply_time(&mut self, elapsed: Duration) {
        self.reply_time = Some(self.reply_time.map_or(elapsed, |usual| (usual * 7 + elapsed) / 8));
    }

    // Returns how long after its request a reply is overdue.
    fn overdue_after(&self) -> Duration {
        self.reply_time.map_or(INITIAL_OVERDUE_SNAP_REPLY, |usual| {
            (usual * OVERDUE_SNAP_REPLY_FACTOR).max(MIN_OVERDUE_SNAP_REPLY)
        })
    }

    // Records whether the peer's last request failed, replacing the previous outcome.
    fn record_response(&mut self, peer_id: PeerId, is_failure: bool) {
        if is_failure {
            self.failures.insert(peer_id, Instant::now());
        } else {
            self.failures.remove(&peer_id);
        }
    }

    // Returns whether the peer's last request failed within `INITIAL_REQUEST_TIMEOUT`.
    fn failed_recently(&self, peer_id: &PeerId) -> bool {
        self.failures.get(peer_id).is_some_and(|failed| failed.elapsed() < INITIAL_REQUEST_TIMEOUT)
    }
}

/// A `snap/2` request that peers are working on.
#[derive(Debug)]
struct InflightSnapRequest {
    request: SnapRequest,
    /// The peers that haven't answered yet, at most two, and when they were asked.
    peers: Vec<(PeerId, Instant)>,
}

/// A `snap/2` request, and the peers that couldn't serve it so far.
#[derive(Debug)]
pub(crate) struct SnapRequest {
    /// The issued request message.
    message: SnapProtocolMessage,
    response: oneshot::Sender<PeerRequestResult<SnapResponse>>,
    priority: Priority,
    /// Peers that failed or answered without usable data, which aren't asked again.
    unavailable: Vec<PeerId>,
    /// What completes the request once no peer is left to ask, see [`Self::record_failure`].
    last_failure: Option<Box<PeerRequestResult<SnapResponse>>>,
}

impl SnapRequest {
    /// Creates a request that no peer has seen yet.
    pub(crate) const fn new(
        message: SnapProtocolMessage,
        response: oneshot::Sender<PeerRequestResult<SnapResponse>>,
        priority: Priority,
    ) -> Self {
        Self { message, response, priority, unavailable: Vec::new(), last_failure: None }
    }

    /// Records that a peer failed or answered without usable data.
    ///
    /// Such an answer takes precedence over errors, because the caller would retry those and only
    /// ask peers again that lack the data.
    fn record_failure(&mut self, peer_id: PeerId, res: RequestResult<SnapResponse>) {
        self.unavailable.push(peer_id);
        if res.is_ok() || !self.last_failure.as_ref().is_some_and(|last| last.is_ok()) {
            self.last_failure = Some(Box::new(res.map(|response| (peer_id, response).into())));
        }
    }

    fn best_peer_requirements(&self) -> BestPeerRequirements {
        BestPeerRequirements::SupportsSnap { except: self.unavailable.clone() }
    }

    /// Returns whether `response` leaves part of this request unserved while its payload is far
    /// below the byte budget. Honest servers stop early only once the budget is spent.
    fn is_short_partial_response(&self, response: &SnapResponse) -> bool {
        let (unserved, response_bytes, payload_bytes) = match (&self.message, response) {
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
    GetSnap(SnapRequest),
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
            Self::GetSnap(_) => PeerState::GetSnap,
        }
    }

    /// Returns the requested priority of this request
    const fn get_priority(&self) -> &Priority {
        match self {
            Self::GetBlockHeaders { priority, .. } |
            Self::GetBlockBodies { priority, .. } |
            Self::GetBlockAccessLists { priority, .. } |
            Self::GetReceipts { priority, .. } |
            Self::GetSnap(SnapRequest { priority, .. }) => priority,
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

    /// Returns whether the caller dropped the response future.
    fn is_canceled(&self) -> bool {
        match self {
            Self::GetBlockHeaders { response, .. } => response.is_closed(),
            Self::GetBlockBodies { response, .. } => response.is_closed(),
            Self::GetBlockAccessLists { response, .. } => response.is_closed(),
            Self::GetReceipts { response, .. } => response.is_closed(),
            Self::GetSnap(request) => request.response.is_closed(),
        }
    }

    /// Sends an error response to the waiting caller. A `snap/2` request completes with its last
    /// failure instead, if it had any.
    fn send_err_response(self, err: RequestError) {
        let _ = match self {
            Self::GetBlockHeaders { response, .. } => response.send(Err(err)).ok(),
            Self::GetBlockBodies { response, .. } => response.send(Err(err)).ok(),
            Self::GetBlockAccessLists { response, .. } => response.send(Err(err)).ok(),
            Self::GetReceipts { response, .. } => response.send(Err(err)).ok(),
            Self::GetSnap(request) => {
                request.response.send(request.last_failure.map_or(Err(err), |last| *last)).ok()
            }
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
            Self::GetSnap(request) => request.best_peer_requirements(),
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
    SupportsSnap {
        /// Peers that lack the requested data.
        except: Vec<PeerId>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{peers::PeersManager, PeersConfig};
    use alloy_consensus::Header;
    use alloy_primitives::{Bytes, B512, U256};
    use futures::task::{noop_waker, noop_waker_ref};
    use reth_concurrency::_async::time::advance;
    use reth_eth_wire::Capability;
    use reth_eth_wire_types::snap::{
        AccountData, AccountRangeMessage, BlockAccessListsMessage, ByteCodesMessage,
        GetAccountRangeMessage, GetByteCodesMessage, GetStorageRangesMessage, StorageData,
        StorageRangesMessage,
    };
    use reth_network_p2p::{
        block_access_lists::client::BlockAccessListsClient, bodies::client::BodiesClient,
        download::DownloadClient, snap::client::SnapClient,
    };
    use reth_network_peers::WithPeerId;
    use std::{
        future::poll_fn,
        task::{Context, Poll},
        time::Duration,
    };
    use test_case::test_case;
    use tokio::sync::oneshot::error::TryRecvError;

    // A fetcher with a busy snap peer and an idle one that just failed, in that order. The third
    // peer is busy too but without snap, so nothing waits for it.
    fn fetcher_with_busy_and_failed_snap_peers(
    ) -> (StateFetcher<EthNetworkPrimitives>, PeerId, PeerId) {
        let (mut fetcher, busy) = fetcher_with_peer();
        let (other, failed) = fetcher_with_peer();
        fetcher.peers.extend(other.peers);
        fetcher.peers.values_mut().for_each(|peer| peer.supports_snap = true);
        fetcher.peers.get_mut(&busy).unwrap().state = PeerState::GetSnap;
        let _ = fetcher.on_snap_response(failed, Err(RequestError::Timeout));
        let (eth_only, eth_peer) = fetcher_with_peer();
        fetcher.peers.extend(eth_only.peers);
        fetcher.peers.get_mut(&eth_peer).unwrap().state = PeerState::GetBlockBodies;
        (fetcher, busy, failed)
    }

    // A fetcher with idle snap peers, which it prefers in the returned order.
    fn fetcher_with_snap_peers<const N: usize>() -> (StateFetcher<EthNetworkPrimitives>, [PeerId; N])
    {
        let manager = PeersManager::new(PeersConfig::default());
        let mut fetcher =
            StateFetcher::<EthNetworkPrimitives>::new(manager.handle(), Default::default());
        let peers = std::array::from_fn(|n| {
            let peer_id = B512::random();
            fetcher.new_active_peer(NewPeerInfo {
                peer_id,
                best_hash: Default::default(),
                best_number: Default::default(),
                capabilities: Arc::new(Capabilities::new(vec![])),
                timeout: Arc::new(AtomicU64::new(n as u64)),
                range_info: None,
                supports_snap: true,
            });
            peer_id
        });
        (fetcher, peers)
    }

    // Requests a bytecode and returns the message sent to peers and the caller's receiver.
    fn request_byte_code(
        fetcher: &StateFetcher<EthNetworkPrimitives>,
    ) -> (SnapProtocolMessage, oneshot::Receiver<PeerRequestResult<SnapResponse>>) {
        let (message, _) = byte_codes(1, 1, 1);
        let (response, rx) = oneshot::channel();
        let request = SnapRequest::new(message.clone(), response, Priority::Normal);
        fetcher.download_requests_tx.send(DownloadRequest::GetSnap(request)).unwrap();
        (message, rx)
    }

    // Polls the fetcher and returns the peer it sends a snap request to and the message, if any.
    fn poll_snap_request(
        fetcher: &mut StateFetcher<EthNetworkPrimitives>,
    ) -> Option<(PeerId, SnapProtocolMessage)> {
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        match fetcher.poll(&mut cx) {
            Poll::Ready(FetchAction::BlockRequest { peer_id, request }) => {
                let BlockRequest::GetSnap(message) = request else {
                    panic!("not a snap request: {request:?}")
                };
                Some((peer_id, *message))
            }
            Poll::Pending => None,
        }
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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
            last_bad_message: None,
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

        assert_eq!(
            fetcher.next_best_peer(BestPeerRequirements::SupportsSnap { except: vec![] }),
            None
        );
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
            fetcher.next_best_peer(BestPeerRequirements::SupportsSnap { except: vec![] }),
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
            .send(DownloadRequest::GetSnap(SnapRequest::new(
                SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                    request_id: 0,
                    root_hash: B256::ZERO,
                    starting_hash: B256::ZERO,
                    limit_hash: B256::ZERO,
                    response_bytes: 0,
                }),
                tx,
                Priority::Normal,
            )))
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
        fetcher.queued_requests.push_back(DownloadRequest::GetSnap(SnapRequest::new(
            SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                request_id: 0,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::ZERO,
                response_bytes: 0,
            }),
            followup_tx,
            Priority::Normal,
        )));

        let (tx, mut rx) = oneshot::channel();
        let request = SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
            request_id: 1,
            root_hash: B256::ZERO,
            starting_hash: B256::ZERO,
            limit_hash: B256::ZERO,
            response_bytes: 0,
        });
        fetcher.snap_requests.inflight.push(InflightSnapRequest {
            request: SnapRequest::new(request, tx, Priority::Normal),
            peers: vec![(peer_id, Instant::now())],
        });
        fetcher.peers.get_mut(&peer_id).unwrap().state = PeerState::GetSnap;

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
            .send(DownloadRequest::GetSnap(SnapRequest::new(
                SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                    request_id: 0,
                    root_hash: B256::ZERO,
                    starting_hash: B256::ZERO,
                    limit_hash: B256::ZERO,
                    response_bytes: 0,
                }),
                tx,
                Priority::Normal,
            )))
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

    #[reth_concurrency::test]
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
            assert_eq!(
                fetcher.next_best_peer(BestPeerRequirements::SupportsSnap { except: vec![] }),
                Some(fast)
            );
            let (tx, mut rx) = oneshot::channel();
            let request = SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                request_id: 1,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::repeat_byte(0xff),
                response_bytes: 1024,
            });
            fetcher.snap_requests.inflight.push(InflightSnapRequest {
                request: SnapRequest::new(request.clone(), tx, Priority::Normal),
                peers: vec![(fast, Instant::now())],
            });
            fetcher.peers.get_mut(&fast).unwrap().state = PeerState::GetSnap;
            let (followup_tx, _followup_rx) = oneshot::channel();
            fetcher.queued_requests.push_back(DownloadRequest::GetSnap(SnapRequest::new(
                SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                    request_id: 2,
                    root_hash: B256::random(),
                    starting_hash: B256::ZERO,
                    limit_hash: B256::repeat_byte(0xff),
                    response_bytes: 1024,
                }),
                followup_tx,
                Priority::Normal,
            )));

            assert_eq!(fetcher.on_snap_response(fast, Ok(response.clone())), None);
            assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty, "{response:?}");
            assert_eq!(
                fetcher.next_best_peer(BestPeerRequirements::SupportsSnap { except: vec![] }),
                Some(other),
                "an unavailable response must not monopolize requests: {response:?}"
            );
            assert_eq!(poll_snap_request(&mut fetcher), Some((other, request)));
        }
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn snap_requests_wait_for_a_busy_peer_without_blocking_others() {
        let (mut fetcher, busy, failed) = fetcher_with_busy_and_failed_snap_peers();
        // An old failure of the busy peer doesn't count, so it is still worth waiting for.
        fetcher.snap_requests.record_response(busy, true);
        advance(INITIAL_REQUEST_TIMEOUT).await;
        fetcher.snap_requests.record_response(failed, true);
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
                    fetcher.snap_requests.record_response(busy, true);
                }
                "closing" => fetcher.on_pending_disconnect(&busy),
                "closed" => {
                    fetcher.snap_requests.record_response(busy, true);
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

    #[test_case(&[Ok(0), Ok(0), Ok(1)], Ok(2); "the last one has it")]
    #[test_case(&[Ok(0), Ok(0), Ok(0)], Ok(2); "none has it")]
    #[test_case(&[Ok(0), Ok(0), Err(RequestError::Timeout)], Ok(1); "the last one fails")]
    #[test_case(
        &[Ok(0), Err(RequestError::Timeout), Ok(1)], Ok(2);
        "one fails and the last one has it"
    )]
    #[test_case(
        &[Err(RequestError::Timeout), Err(RequestError::Timeout), Err(RequestError::BadResponse)],
        Err(RequestError::BadResponse);
        "all fail"
    )]
    #[reth_concurrency::test]
    async fn unavailable_snap_data_is_requested_from_each_peer_once(
        // How many codes each peer serves, and the peer whose response the caller receives.
        served: &'static [Result<usize, RequestError>],
        responder: Result<usize, RequestError>,
    ) {
        let (mut fetcher, peers) = fetcher_with_snap_peers::<3>();
        let (message, mut rx) = request_byte_code(&fetcher);
        let results = served
            .iter()
            .map(|served| served.clone().map(|served| byte_codes(1, served, 1).1))
            .collect::<Vec<_>>();
        for (peer, result) in peers.into_iter().zip(&results) {
            assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);
            assert_eq!(poll_snap_request(&mut fetcher), Some((peer, message.clone())));
            assert_eq!(fetcher.on_snap_response(peer, result.clone()), None);
            // Serving another request well makes it the preferred peer again.
            fetcher.peers.get_mut(&peer).unwrap().last_bad_response = None;
        }
        let expected = responder.and_then(|n| Ok((peers[n], results[n].clone()?)));
        assert_eq!(rx.try_recv().unwrap().map(WithPeerId::split), expected);
        assert_eq!(poll_snap_request(&mut fetcher), None);
    }

    #[test_case(true, false; "becomes idle")]
    #[test_case(true, true; "becomes idle after a failure")]
    #[test_case(false, false; "disconnects")]
    #[reth_concurrency::test(start_paused = true)]
    async fn unavailable_snap_data_waits_until_the_untried_peer(
        becomes_idle: bool,
        failed_before: bool,
    ) {
        let (mut fetcher, [idle, busy]) = fetcher_with_snap_peers();
        fetcher.peers.get_mut(&busy).unwrap().state = PeerState::GetBlockBodies;
        let (message, mut rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((idle, message.clone())));
        assert_eq!(fetcher.on_snap_response(idle, Ok(byte_codes(1, 0, 0).1)), None);

        // The idle peer isn't asked again even after its failure has aged, but serves others.
        advance(INITIAL_REQUEST_TIMEOUT).await;
        fetcher.snap_requests.record_response(busy, failed_before);
        let (other_message, _other_rx) = request_byte_code(&fetcher);
        let (_, _last_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((idle, other_message)));
        assert_eq!(poll_snap_request(&mut fetcher), None);
        assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);

        if becomes_idle {
            let bodies = Ok(vec![Default::default()]);
            assert_eq!(
                fetcher.on_block_bodies_response(busy, bodies),
                Some(BlockResponseOutcome::Request(busy, BlockRequest::GetSnap(message.into())))
            );
        } else {
            fetcher.on_session_closed(&busy);
            assert_eq!(poll_snap_request(&mut fetcher), None);
            assert_eq!(rx.try_recv().unwrap().unwrap().split(), (idle, byte_codes(1, 0, 0).1));
        }
    }

    #[reth_concurrency::test]
    async fn snap_requests_go_to_another_peer_once_a_session_closes() {
        let (mut fetcher, [first, second]) = fetcher_with_snap_peers();
        let (message, mut rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
        fetcher.on_session_closed(&first);
        assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);
        assert_eq!(poll_snap_request(&mut fetcher), Some((second, message)));
        fetcher.on_session_closed(&second);
        assert_eq!(rx.try_recv().unwrap().unwrap_err(), RequestError::ConnectionDropped);
    }

    #[reth_concurrency::test]
    async fn failed_snap_requests_do_not_hold_up_those_behind() {
        let (mut fetcher, [idle, busy]) = fetcher_with_snap_peers();
        fetcher.peers.get_mut(&busy).unwrap().state = PeerState::GetBlockBodies;
        let (message, mut rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((idle, message)));
        assert_eq!(fetcher.on_snap_response(idle, Ok(byte_codes(1, 0, 0).1)), None);
        let (next, _next_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), None);

        // Both waited for the busy peer, but the idle one may have what the second one asks for.
        fetcher.on_session_closed(&busy);
        assert_eq!(poll_snap_request(&mut fetcher), Some((idle, next)));
        assert_eq!(rx.try_recv().unwrap().unwrap().split(), (idle, byte_codes(1, 0, 0).1));
    }

    #[reth_concurrency::test]
    async fn unavailable_snap_data_is_requested_after_retries_but_before_new_requests() {
        let (mut fetcher, [first, busy]) = fetcher_with_snap_peers();
        fetcher.peers.get_mut(&busy).unwrap().state = PeerState::GetBlockBodies;
        let (message, _rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
        let (new_message, _new_rx) = request_byte_code(&fetcher);
        let (retry, _) = byte_codes(1, 1, 1);
        let (response, _retry_rx) = oneshot::channel();
        let request = SnapRequest::new(retry.clone(), response, Priority::High);
        fetcher.download_requests_tx.send(DownloadRequest::GetSnap(request)).unwrap();
        assert_eq!(poll_snap_request(&mut fetcher), None);
        assert_eq!(fetcher.on_snap_response(first, Ok(byte_codes(1, 0, 0).1)), None);

        let mut next = fetcher.on_block_bodies_response(busy, Ok(vec![Default::default()]));
        for message in [retry, message, new_message] {
            let request = BlockRequest::GetSnap(message.into());
            assert_eq!(next, Some(BlockResponseOutcome::Request(busy, request)));
            next = fetcher.on_snap_response(busy, Ok(byte_codes(1, 1, 1).1));
        }
        assert_eq!(next, None);
    }

    #[reth_concurrency::test]
    async fn block_access_lists_before_a_gap_complete_the_request() {
        let (mut fetcher, [first, _second]) = fetcher_with_snap_peers();
        let (message, mut rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message)));
        let response = SnapResponse::BlockAccessLists(BlockAccessListsMessage {
            request_id: 1,
            block_access_lists: BlockAccessLists(vec![Some(Bytes::new()), None]),
        });
        assert_eq!(fetcher.on_snap_response(first, Ok(response.clone())), None);
        assert_eq!(rx.try_recv().unwrap().unwrap().split(), (first, response));
    }

    #[test_case(&[], INITIAL_OVERDUE_SNAP_REPLY; "before the first reply")]
    #[test_case(&[50], MIN_OVERDUE_SNAP_REPLY; "after a fast reply")]
    #[test_case(&[1000, 9000], Duration::from_secs(4); "after slow replies")]
    #[reth_concurrency::test(start_paused = true)]
    async fn overdue_snap_replies_are_requested_from_a_second_peer(
        reply_millis: &'static [u64],
        overdue_after: Duration,
    ) {
        let (mut fetcher, [first, second, _third]) = fetcher_with_snap_peers();
        for millis in reply_millis {
            let (message, _rx) = request_byte_code(&fetcher);
            assert_eq!(poll_snap_request(&mut fetcher), Some((first, message)));
            advance(Duration::from_millis(*millis)).await;
            assert_eq!(fetcher.on_snap_response(first, Ok(byte_codes(1, 1, 1).1)), None);
        }

        let (message, _rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
        advance(overdue_after - Duration::from_millis(1)).await;
        assert_eq!(poll_snap_request(&mut fetcher), None);
        advance(Duration::from_millis(1)).await;
        assert_eq!(poll_snap_request(&mut fetcher), Some((second, message)));

        // The third peer isn't asked as well.
        advance(overdue_after).await;
        assert_eq!(poll_snap_request(&mut fetcher), None);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn wakes_once_the_oldest_snap_reply_is_overdue() {
        let (mut fetcher, [first, second, third]) = fetcher_with_snap_peers();
        let (oldest, _oldest_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, oldest.clone())));
        let sent = Instant::now();
        assert_eq!(poll_snap_request(&mut fetcher), None);

        // A fast reply to another request brings that time forward.
        let (fast, _fast_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((second, fast)));
        assert_eq!(fetcher.on_snap_response(second, Ok(byte_codes(1, 1, 1).1)), None);
        advance(MIN_OVERDUE_SNAP_REPLY / 2).await;
        let (next, _next_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((second, next)));

        let FetchAction::BlockRequest { peer_id, request } = poll_fn(|cx| fetcher.poll(cx)).await;
        assert_eq!(sent.elapsed(), MIN_OVERDUE_SNAP_REPLY);
        assert_eq!((peer_id, request), (third, BlockRequest::GetSnap(oldest.into())));
    }

    #[test_case(true; "after its reply")]
    #[test_case(false; "after its caller gave up")]
    #[reth_concurrency::test(start_paused = true)]
    async fn overdue_snap_replies_are_requested_again_one_at_a_time(is_answered: bool) {
        let (mut fetcher, [first, second, third, fourth]) = fetcher_with_snap_peers();
        let (oldest, oldest_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, oldest.clone())));
        let (next, _next_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((second, next.clone())));
        advance(INITIAL_OVERDUE_SNAP_REPLY).await;
        assert_eq!(poll_snap_request(&mut fetcher), Some((third, oldest)));
        assert_eq!(poll_snap_request(&mut fetcher), None);

        let idle = if is_answered {
            assert_eq!(fetcher.on_snap_response(third, Ok(byte_codes(1, 1, 1).1)), None);
            third
        } else {
            drop(oldest_rx);
            fourth
        };
        assert_eq!(poll_snap_request(&mut fetcher), Some((idle, next)));
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn overdue_snap_requests_complete_with_the_first_usable_reply() {
        for first_wins in [true, false] {
            let (mut fetcher, [first, second]) = fetcher_with_snap_peers();
            let (message, mut rx) = request_byte_code(&fetcher);
            assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
            advance(INITIAL_OVERDUE_SNAP_REPLY).await;
            assert_eq!(poll_snap_request(&mut fetcher), Some((second, message)));

            let (winner, loser) = if first_wins { (first, second) } else { (second, first) };
            let (_, response) = byte_codes(1, 1, 1);
            assert_eq!(fetcher.on_snap_response(winner, Ok(response.clone())), None);
            assert_eq!(rx.try_recv().unwrap().unwrap().split(), (winner, response.clone()));

            // The other peer takes requests again after its late reply.
            let (_next, _next_rx) = request_byte_code(&fetcher);
            assert_eq!(poll_snap_request(&mut fetcher).unwrap().0, winner);
            let (message, _rx) = request_byte_code(&fetcher);
            assert_eq!(poll_snap_request(&mut fetcher), None);
            assert_eq!(
                fetcher.on_snap_response(loser, Ok(response)),
                Some(BlockResponseOutcome::Request(loser, BlockRequest::GetSnap(message.into())))
            );
        }
    }

    #[test_case(true, Ok(byte_codes(1, 1, 1).1), true; "served after a bad response")]
    #[test_case(false, Ok(byte_codes(1, 1, 1).1), false; "served")]
    #[test_case(false, Err(RequestError::Timeout), true; "failed")]
    #[reth_concurrency::test(start_paused = true)]
    async fn late_snap_replies_only_count_against_a_peer(
        was_bad: bool,
        late: RequestResult<SnapResponse>,
        is_bad: bool,
    ) {
        let (mut fetcher, [first, second]) = fetcher_with_snap_peers();
        let (message, _rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
        advance(INITIAL_OVERDUE_SNAP_REPLY).await;
        assert_eq!(poll_snap_request(&mut fetcher), Some((second, message)));
        assert_eq!(fetcher.on_snap_response(second, Ok(byte_codes(1, 1, 1).1)), None);

        fetcher.peers.get_mut(&first).unwrap().last_bad_response = was_bad.then(Instant::now);
        assert_eq!(fetcher.on_snap_response(first, late), None);
        assert_eq!(fetcher.peers[&first].last_bad_response.is_some(), is_bad);
    }

    #[test_case(Err(RequestError::Timeout), Err(RequestError::Timeout); "both fail")]
    #[test_case(Err(RequestError::Timeout), Ok(byte_codes(1, 0, 0).1); "one fails, then one lacks it")]
    #[test_case(Ok(byte_codes(1, 0, 0).1), Err(RequestError::Timeout); "one lacks it, then one fails")]
    #[test_case(Ok(byte_codes(1, 0, 0).1), Ok(byte_codes(1, 0, 0).1); "both lack it")]
    #[reth_concurrency::test(start_paused = true)]
    async fn overdue_snap_requests_wait_for_the_other_peer(
        result: RequestResult<SnapResponse>,
        last_result: RequestResult<SnapResponse>,
    ) {
        for first_answers in [true, false] {
            let (mut fetcher, [first, second]) = fetcher_with_snap_peers();
            let (message, mut rx) = request_byte_code(&fetcher);
            assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
            advance(INITIAL_OVERDUE_SNAP_REPLY).await;
            assert_eq!(poll_snap_request(&mut fetcher), Some((second, message)));

            let (failing, other) = if first_answers { (second, first) } else { (first, second) };
            assert_eq!(fetcher.on_snap_response(failing, result.clone()), None);
            assert_eq!(poll_snap_request(&mut fetcher), None);
            assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);

            // Nobody else is left to ask, so the caller gets the last response, or an error if
            // there was none.
            assert_eq!(fetcher.on_snap_response(other, last_result.clone()), None);
            let expected = result.clone().or_else(|_| last_result.clone());
            assert_eq!(rx.try_recv().unwrap().map(|response| response.into_data()), expected);
            assert_eq!(fetcher.snap_requests.reply_time, None);
        }
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn overdue_snap_replies_are_requested_from_a_peer_that_did_not_fail() {
        let (mut fetcher, [first, second, third, fourth]) = fetcher_with_snap_peers();
        let (message, _rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
        fetcher.snap_requests.record_response(second, true);
        advance(INITIAL_OVERDUE_SNAP_REPLY).await;
        assert_eq!(poll_snap_request(&mut fetcher), Some((third, message.clone())));

        // Once one of the two failed, the other gets as long as the first one before a third peer
        // is asked.
        advance(INITIAL_OVERDUE_SNAP_REPLY / 2).await;
        assert_eq!(fetcher.on_snap_response(first, Err(RequestError::Timeout)), None);
        assert_eq!(poll_snap_request(&mut fetcher), None);
        advance(INITIAL_OVERDUE_SNAP_REPLY / 2).await;
        assert_eq!(poll_snap_request(&mut fetcher), Some((fourth, message)));
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn snap_requests_do_not_wait_for_a_late_peer() {
        let (mut fetcher, [late, other]) = fetcher_with_snap_peers();
        let (message, _rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((late, message.clone())));
        advance(INITIAL_OVERDUE_SNAP_REPLY).await;
        assert_eq!(poll_snap_request(&mut fetcher), Some((other, message)));
        assert_eq!(fetcher.on_snap_response(other, Ok(byte_codes(1, 0, 0).1)), None);

        // The other peer may have what the next request asks for.
        let (next, _next_rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((other, next)));
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn overdue_snap_requests_fail_once_both_sessions_closed() {
        let (mut fetcher, [first, second]) = fetcher_with_snap_peers();
        let (message, mut rx) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())));
        advance(INITIAL_OVERDUE_SNAP_REPLY).await;
        assert_eq!(poll_snap_request(&mut fetcher), Some((second, message)));

        fetcher.on_session_closed(&first);
        assert_eq!(rx.try_recv().unwrap_err(), TryRecvError::Empty);
        fetcher.on_session_closed(&second);
        assert_eq!(rx.try_recv().unwrap().unwrap_err(), RequestError::ConnectionDropped);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn overdue_snap_replies_are_awaited_if_the_second_peer_is_no_better() {
        for case in [
            "canceled",
            "busy",
            "failed",
            "sends short pages",
            "sent invalid data",
            "lacks the data",
        ] {
            let (mut fetcher, [first, second]) = fetcher_with_snap_peers();
            let (message, rx) = request_byte_code(&fetcher);
            assert_eq!(poll_snap_request(&mut fetcher), Some((first, message.clone())), "{case}");
            match case {
                "canceled" => drop(rx),
                "busy" => fetcher.peers.get_mut(&second).unwrap().state = PeerState::GetBlockBodies,
                "failed" => fetcher.snap_requests.record_response(second, true),
                "sends short pages" => {
                    fetcher.peers.get_mut(&second).unwrap().last_bad_response = Some(Instant::now())
                }
                "sent invalid data" => fetcher.client().report_bad_message(second),
                _ => fetcher.snap_requests.inflight[0].request.unavailable.push(second),
            }
            advance(INITIAL_OVERDUE_SNAP_REPLY).await;
            assert_eq!(poll_snap_request(&mut fetcher), None, "{case}");
            // A timer in the past would keep waking the network task.
            assert!(fetcher.snap_requests.overdue_timer.is_none(), "{case}");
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
            fetcher.snap_requests.inflight.push(InflightSnapRequest {
                request: SnapRequest::new(request, tx, Priority::Normal),
                peers: vec![(fast, Instant::now())],
            });
            fetcher.peers.get_mut(&fast).unwrap().state = PeerState::GetSnap;

            fetcher.on_snap_response(fast, Ok(response.clone()));

            assert_eq!(rx.await.unwrap().unwrap().1, response);
            let expected = if yields { other } else { fast };
            assert_eq!(
                fetcher.next_best_peer(BestPeerRequirements::SupportsSnap { except: vec![] }),
                Some(expected)
            );

            // Short pages come faster than full ones, which would then look overdue.
            assert_eq!(fetcher.snap_requests.reply_time.is_none(), yields);

            // It has the state, so requests don't wait for the other peer once that one is busy.
            fetcher.peers.get_mut(&other).unwrap().state = PeerState::GetSnap;
            let (message, _rx) = request_byte_code(&fetcher);
            assert_eq!(poll_snap_request(&mut fetcher), Some((fast, message)));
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

        // An idle peer doesn't get it either, and the next poll drops it.
        let outcome = fetcher.on_block_bodies_response(peer_id, Ok(vec![Default::default()]));
        assert_eq!(outcome, None);
        assert!(fetcher.poll(&mut Context::from_waker(&waker)).is_pending());
        assert!(fetcher.queued_requests.is_empty());
    }

    #[reth_concurrency::test]
    async fn canceled_requests_do_not_pile_up_while_every_peer_is_busy() {
        let (mut fetcher, _) = fetcher_with_peer();
        let client = fetcher.client();
        let mut cx = Context::from_waker(noop_waker_ref());
        let _inflight = client.get_block_body(key(0));
        assert!(fetcher.poll(&mut cx).is_ready());

        for n in 1..=3 {
            let _canceled_next_round = client.get_block_body(key(n));
            assert!(fetcher.poll(&mut cx).is_pending());
            assert_eq!(fetcher.queued_requests.len(), 1);
        }
    }

    #[reth_concurrency::test]
    async fn queued_requests_keep_their_order_while_every_peer_is_busy() {
        let (mut fetcher, peer_id) = fetcher_with_peer();
        let client = fetcher.client();
        let mut cx = Context::from_waker(noop_waker_ref());
        let _inflight = client.get_block_body(key(0));
        assert!(fetcher.poll(&mut cx).is_ready());

        let _queued = [
            (1, Priority::High),
            (2, Priority::High),
            (4, Priority::Normal),
            (5, Priority::Normal),
            (3, Priority::High),
        ]
        .map(|(n, priority)| client.get_block_bodies_with_priority(vec![key(n)], priority));
        for _ in 0..3 {
            assert!(fetcher.poll(&mut cx).is_pending());
        }

        for n in 1..=5 {
            let outcome = fetcher.on_block_bodies_response(peer_id, Ok(vec![Default::default()]));
            let expected = BlockRequest::GetBlockBodies(GetBlockBodies(vec![key(n)]));
            assert_eq!(outcome, Some(BlockResponseOutcome::Request(peer_id, expected)));
        }
    }

    #[reth_concurrency::test]
    async fn requests_no_idle_peer_can_serve_keep_their_place_without_blocking_others() {
        let (mut fetcher, peer_id) = fetcher_with_peer();
        let client = fetcher.client();
        let mut cx = Context::from_waker(noop_waker_ref());
        // Both need an eth/71 peer.
        let _waiting = [(0, Priority::High), (1, Priority::Normal)].map(|(n, priority)| {
            client.get_block_access_lists_with_priority_and_requirement(
                vec![key(n)],
                priority,
                BalRequirement::Mandatory,
            )
        });
        let _body = client.get_block_bodies_with_priority(vec![key(2)], Priority::High);

        let Poll::Ready(FetchAction::BlockRequest { request, .. }) = fetcher.poll(&mut cx) else {
            panic!("expected a body request")
        };
        assert_eq!(request, BlockRequest::GetBlockBodies(GetBlockBodies(vec![key(2)])));
        let outcome = fetcher.on_block_bodies_response(peer_id, Ok(vec![Default::default()]));
        assert_eq!(outcome, None);
        assert!(fetcher.poll(&mut cx).is_pending());

        fetcher.peers.get_mut(&peer_id).unwrap().capabilities =
            Arc::new(vec![Capability::from(EthVersion::Eth71)].into());
        let Poll::Ready(FetchAction::BlockRequest { request, .. }) = fetcher.poll(&mut cx) else {
            panic!("expected a block access list request")
        };
        assert_eq!(request, BlockRequest::GetBlockAccessLists(GetBlockAccessLists(vec![key(0)])));
    }

    #[reth_concurrency::test]
    async fn waiting_requests_do_not_hold_back_those_that_need_another_capability() {
        for snap_waits in [false, true] {
            let (mut fetcher, idle) = fetcher_with_peer();
            let (others, busy) = fetcher_with_peer();
            fetcher.peers.extend(others.peers);
            fetcher.peers.get_mut(&busy).unwrap().state = PeerState::GetBlockBodies;
            let (snap_peer, bal_peer) = if snap_waits { (busy, idle) } else { (idle, busy) };
            fetcher.peers.get_mut(&snap_peer).unwrap().supports_snap = true;
            fetcher.peers.get_mut(&bal_peer).unwrap().capabilities =
                Arc::new(vec![Capability::from(EthVersion::Eth71)].into());

            let client = fetcher.client();
            let bal = || {
                client.get_block_access_lists_with_requirement(
                    vec![key(0)],
                    BalRequirement::Mandatory,
                )
            };
            let _first = (!snap_waits).then(bal);
            let _snap = client.get_byte_codes(GetByteCodesMessage {
                request_id: 1,
                hashes: vec![],
                response_bytes: 0,
            });
            let _last = snap_waits.then(bal);

            let mut cx = Context::from_waker(noop_waker_ref());
            let Poll::Ready(FetchAction::BlockRequest { peer_id, request }) = fetcher.poll(&mut cx)
            else {
                panic!("expected the second request")
            };
            assert_eq!(peer_id, idle);
            assert_eq!(matches!(request, BlockRequest::GetBlockAccessLists(_)), snap_waits);
            assert_eq!(fetcher.queued_requests.len(), 1);
        }
    }

    #[reth_concurrency::test]
    async fn waiting_snap_requests_do_not_hold_back_those_a_peer_failed() {
        let (mut fetcher, busy, idle) = fetcher_with_busy_and_failed_snap_peers();
        let _waiting = fetcher.client().get_byte_codes_with_priority(
            GetByteCodesMessage { request_id: 1, hashes: vec![], response_bytes: 0 },
            Priority::High,
        );
        assert_eq!(poll_snap_request(&mut fetcher), None);

        // The busy peer is worth waiting for, but not for a request it failed.
        let (message, _) = byte_codes(1, 1, 1);
        let (response, _rx) = oneshot::channel();
        let mut request = SnapRequest::new(message.clone(), response, Priority::Normal);
        request.record_failure(busy, Err(RequestError::Timeout));
        fetcher.pass_on_snap_request(request);
        assert_eq!(poll_snap_request(&mut fetcher), Some((idle, message)));
        assert_eq!(fetcher.queued_requests.len(), 1);
    }

    #[reth_concurrency::test]
    async fn queued_requests_fail_once_their_last_capable_peer_is_lost() {
        for lose_peer in [StateFetcher::on_session_closed, StateFetcher::on_pending_disconnect] {
            let (mut fetcher, peer_id) = fetcher_with_peer();
            let peer = fetcher.peers.get_mut(&peer_id).unwrap();
            peer.capabilities = Arc::new(vec![Capability::from(EthVersion::Eth71)].into());
            peer.supports_snap = true;
            let client = fetcher.client();
            let mut cx = Context::from_waker(noop_waker_ref());
            let _inflight = client.get_block_body(key(0));
            assert!(fetcher.poll(&mut cx).is_ready());

            let _body = client.get_block_body(key(1));
            let bal = client
                .get_block_access_lists_with_requirement(vec![key(1)], BalRequirement::Optional);
            let snap = client.get_byte_codes(GetByteCodesMessage {
                request_id: 1,
                hashes: vec![],
                response_bytes: 0,
            });
            assert!(fetcher.poll(&mut cx).is_pending());
            assert_eq!(fetcher.queued_requests.len(), 3);

            lose_peer(&mut fetcher, &peer_id);
            assert_eq!(fetcher.queued_requests.len(), 1);
            assert_eq!(bal.await.unwrap_err(), RequestError::UnsupportedCapability);
            assert_eq!(snap.await.unwrap_err(), RequestError::UnsupportedCapability);
        }
    }

    #[reth_concurrency::test]
    async fn canceled_snap_requests_are_not_passed_on() {
        let (mut fetcher, [first, busy]) = fetcher_with_snap_peers();
        fetcher.peers.get_mut(&busy).unwrap().state = PeerState::GetBlockBodies;
        let (message, canceled) = request_byte_code(&fetcher);
        assert_eq!(poll_snap_request(&mut fetcher), Some((first, message)));
        drop(canceled);
        fetcher.on_session_closed(&first);
        assert!(fetcher.queued_requests.is_empty());
    }

    // A fetcher with two idle snap peers, of which the first one is preferred for its low timeout.
    fn fetcher_with_fast_and_slow_snap_peers(
    ) -> (StateFetcher<EthNetworkPrimitives>, PeerId, PeerId) {
        let (mut fetcher, fast) = fetcher_with_peer();
        let (other, slow) = fetcher_with_peer();
        fetcher.peers.extend(other.peers);
        fetcher.peers.values_mut().for_each(|peer| peer.supports_snap = true);
        fetcher.peers.get_mut(&slow).unwrap().timeout = Arc::new(AtomicU64::new(50));
        (fetcher, fast, slow)
    }

    // Returns the peer picked for the next request, if any.
    fn poll_peer(fetcher: &mut StateFetcher<EthNetworkPrimitives>) -> Option<PeerId> {
        match fetcher.poll(&mut Context::from_waker(futures::task::noop_waker_ref())) {
            Poll::Ready(FetchAction::BlockRequest { peer_id, .. }) => Some(peer_id),
            Poll::Pending => None,
        }
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn requests_prefer_peers_without_an_invalid_response() {
        let (mut fetcher, fast, slow) = fetcher_with_fast_and_slow_snap_peers();
        let client = fetcher.client();
        let bodies = || Ok(vec![Default::default()]);
        let _first = client.get_block_body(key(1));
        assert_eq!(poll_peer(&mut fetcher), Some(fast));
        assert_eq!(fetcher.on_block_bodies_response(fast, bodies()), None);

        client.report_bad_message(fast);
        let _retry = client.get_block_body_with_priority(key(1), Priority::High);
        assert_eq!(poll_peer(&mut fetcher), Some(slow));

        // It still serves requests while the other peer is busy, but that doesn't restore it.
        let _second = client.get_block_body(key(2));
        assert_eq!(poll_peer(&mut fetcher), Some(fast));
        assert_eq!(fetcher.on_block_bodies_response(fast, bodies()), None);
        assert_eq!(fetcher.on_block_bodies_response(slow, bodies()), None);
        let _third = client.get_block_body(key(3));
        assert_eq!(poll_peer(&mut fetcher), Some(slow));
        assert_eq!(fetcher.on_block_bodies_response(slow, bodies()), None);

        // Once the other peer sent an invalid response too, the one longest without is preferred.
        advance(Duration::from_millis(1)).await;
        client.report_bad_message(slow);
        let _fourth = client.get_block_body(key(4));
        assert_eq!(poll_peer(&mut fetcher), Some(fast));
        assert_eq!(fetcher.on_block_bodies_response(fast, bodies()), None);
        advance(Duration::from_millis(1)).await;
        client.report_bad_message(fast);
        let _retry = client.get_block_body_with_priority(key(4), Priority::High);
        assert_eq!(poll_peer(&mut fetcher), Some(slow));
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn snap_requests_wait_for_a_busy_peer_after_an_invalid_response() {
        for is_answered in [true, false] {
            let (mut fetcher, fast, slow) = fetcher_with_fast_and_slow_snap_peers();
            fetcher.peers.get_mut(&slow).unwrap().state = PeerState::GetSnap;
            let client = fetcher.client();
            let request =
                |id| GetByteCodesMessage { request_id: id, hashes: vec![], response_bytes: 0 };
            let served = || Ok(byte_codes(1, 1, 1).1);
            let _first = client.get_byte_codes(request(1));
            assert_eq!(poll_peer(&mut fetcher), Some(fast));
            let _second = client.get_byte_codes(request(2));
            assert_eq!(poll_peer(&mut fetcher), None);
            let next =
                BlockRequest::GetSnap(Box::new(SnapProtocolMessage::GetByteCodes(request(2))));
            assert_eq!(
                fetcher.on_snap_response(fast, served()),
                Some(BlockResponseOutcome::Request(fast, next))
            );

            // The first response turns out invalid while the peer already works on the next
            // request. Its reply to that doesn't make it take the retry.
            client.report_bad_message(fast);
            let _retry = client.get_byte_codes_with_priority(request(1), Priority::High);
            assert_eq!(poll_peer(&mut fetcher), None);
            assert_eq!(fetcher.on_snap_response(fast, served()), None);
            advance(INITIAL_REQUEST_TIMEOUT - Duration::from_millis(1)).await;
            assert_eq!(poll_peer(&mut fetcher), None);

            if is_answered {
                let retry =
                    BlockRequest::GetSnap(Box::new(SnapProtocolMessage::GetByteCodes(request(1))));
                assert_eq!(
                    fetcher.on_snap_response(slow, served()),
                    Some(BlockResponseOutcome::Request(slow, retry))
                );
            } else {
                advance(Duration::from_millis(1)).await;
                assert_eq!(poll_peer(&mut fetcher), Some(fast));
            }
        }
    }
}
