//! Represents an established session.

use core::sync::atomic::Ordering;
use std::{
    collections::VecDeque,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize},
        Arc,
    },
    task::{ready, Context, Poll},
    time::Duration,
};

use crate::{
    message::{NewBlockMessage, PeerMessage, PeerResponse, PeerResponseResult},
    session::{
        conn::EthRlpxConnection,
        handle::{ActiveSessionMessage, SessionCommand},
        BlockRangeInfo, EthVersion, SessionId,
    },
};
use alloy_eips::merge::{EPOCH_DURATION, EPOCH_SLOTS};
use alloy_primitives::Sealable;
use futures::{stream::Fuse, SinkExt, StreamExt};
use metrics::{Counter, Gauge};
use reth_concurrency::_async::time::{self, Instant, Interval};
use reth_eth_wire::{
    errors::{EthHandshakeError, EthStreamError, P2PStreamError},
    message::{EthBroadcastMessage, MessageError},
    Capabilities, DisconnectP2P, DisconnectReason, EthMessage, EthSnapMessage, NetworkPrimitives,
    NewBlockPayload,
};
use reth_eth_wire_types::{
    message::RequestPair, snap::SnapProtocolMessage, NewPooledTransactionHashes,
    RawCapabilityMessage,
};
use reth_metrics::common::mpsc::MeteredPollSender;
use reth_network_api::{PeerRequest, RequestMessage};
use reth_network_p2p::{error::RequestError, snap::client::SnapResponse};
use reth_network_peers::PeerId;
use reth_network_types::session::config::INITIAL_REQUEST_TIMEOUT;
use reth_primitives_traits::{Block, SignedTransaction};
use rustc_hash::FxHashMap;
use tokio::sync::{
    mpsc::{self, error::TrySendError},
    oneshot,
};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::PollSender;
use tracing::{debug, error, trace};

/// The recommended interval at which to check if a new range update should be sent to the remote
/// peer.
///
/// Updates are only sent when the block height has advanced by at least one epoch (32 blocks)
/// since the last update. The interval is set to one epoch duration in seconds.
pub(super) const RANGE_UPDATE_INTERVAL: Duration = EPOCH_DURATION;

// Constants for timeout updating.

/// Minimum timeout value
const MINIMUM_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum timeout value
const MAXIMUM_TIMEOUT: Duration = INITIAL_REQUEST_TIMEOUT;
/// How much the new measurements affect the current timeout (X percent)
const SAMPLE_IMPACT: f64 = 0.1;
/// Amount of RTTs before timeout
const TIMEOUT_SCALING: u32 = 3;

/// Restricts the number of queued outgoing messages for larger responses:
///  - Block Bodies
///  - Receipts
///  - Headers
///  - `PooledTransactions`
///
/// With proper softlimits in place (2MB) this targets 10MB (4+1 * 2MB) of outgoing response data.
///
/// This parameter serves as backpressure for reading additional requests from the remote.
/// Once we've queued up more responses than this, the session should prioritize message flushing
/// before reading any more messages from the remote peer, throttling the peer.
const MAX_QUEUED_OUTGOING_RESPONSES: usize = 4;

/// Capacity above which the drained outgoing message queue is shrunk back to its steady-state
/// size, see [`QueuedOutgoingMessages::shrink_to_fit`].
const SHRINK_CAPACITY_THRESHOLD: usize = 64;

/// Maximum number of messages read from the connection per session poll before the task yields
/// back to the scheduler, see the receive loop in the session's `Future` impl.
///
/// Message decoding is CPU intensive, so the budget bounds how long a single busy session can
/// occupy the executor thread. Small tx gossip messages dominate under load and are cheap to
/// decode individually, so the budget is sized such that their per-poll fixed costs (draining
/// command channels, advancing the sink, flushing the transport) amortize over a larger batch.
const RECEIVE_MESSAGE_BUDGET: usize = 16;

/// Limit for the in-memory size of the transactions that a session hashes per broadcast.
///
/// Hashing can take several times as long as decoding and is wasted if the broadcast is dropped
/// because the channel to the transactions manager is full. With this limit, a flood of broadcasts
/// can't cost a session more time per received byte than decoding thousands of tiny transactions
/// per message.
const MAX_HASHED_BROADCAST_SIZE: usize = 8 * 1024;

/// Soft limit for the total number of buffered outgoing broadcast items (e.g. transaction hashes).
///
/// Many small broadcast messages carrying a single tx hash each are equivalent in cost to one
/// message carrying many hashes. This limit counts individual items (hashes, transactions, blocks)
/// rather than messages, so that many small messages don't trigger aggressive drops unnecessarily.
const MAX_QUEUED_BROADCAST_ITEMS: usize = 4096;

/// How long a session waits for its disconnect message to be flushed before it gives up and
/// closes anyway.
///
/// The flush can stay pending forever when the remote stops reading but keeps the connection open,
/// which would otherwise keep the session (and the peer's slot) alive indefinitely.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Shared counter for in-flight broadcast items (tx hashes, transactions, blocks) across the
/// bounded command channel, unbounded overflow channel, and session outgoing queue.
///
/// Wrapped in a newtype so the backing storage can be changed later (e.g. to track memory) without
/// touching every call-site.
#[derive(Debug, Clone)]
pub(crate) struct BroadcastItemCounter(Arc<AtomicUsize>);

impl BroadcastItemCounter {
    /// Creates a new counter starting at zero.
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    /// Returns the current count.
    pub(crate) fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    /// Attempts to add `n` items. Returns `true` if under the limit, `false` if over (no change).
    pub(crate) fn try_add(&self, n: usize) -> bool {
        let prev = self.0.fetch_add(n, Ordering::Relaxed);
        if prev >= MAX_QUEUED_BROADCAST_ITEMS {
            self.0.fetch_sub(n, Ordering::Relaxed);
            false
        } else {
            true
        }
    }

    /// Subtracts `n` items from the counter.
    pub(crate) fn sub(&self, n: usize) {
        self.0.fetch_sub(n, Ordering::Relaxed);
    }
}

/// The type that advances an established session by listening for incoming messages (from local
/// node or read from connection) and emitting events back to the
/// [`SessionManager`](super::SessionManager).
///
/// It listens for
///    - incoming commands from the [`SessionManager`](super::SessionManager)
///    - incoming _internal_ requests/broadcasts via the request/command channel
///    - incoming requests/broadcasts _from remote_ via the connection
///    - responses for handled ETH requests received from the remote peer.
#[expect(dead_code)]
pub(crate) struct ActiveSession<N: NetworkPrimitives> {
    /// Keeps track of request ids.
    pub(crate) next_id: u64,
    /// The underlying connection.
    pub(crate) conn: EthRlpxConnection<N>,
    /// Identifier of the node we're connected to.
    pub(crate) remote_peer_id: PeerId,
    /// The address we're connected to.
    pub(crate) remote_addr: SocketAddr,
    /// All capabilities the peer announced
    pub(crate) remote_capabilities: Arc<Capabilities>,
    /// Internal identifier of this session
    pub(crate) session_id: SessionId,
    /// Incoming commands from the manager
    pub(crate) commands_rx: ReceiverStream<SessionCommand<N>>,
    /// Unbounded channel for commands that couldn't fit in the bounded channel (broadcast
    /// overflow) and for disconnect commands that must never be dropped.
    pub(crate) unbounded_rx: mpsc::UnboundedReceiver<SessionCommand<N>>,
    /// Counter for broadcast messages received via the unbounded overflow channel.
    pub(crate) unbounded_broadcast_msgs: Counter,
    /// Sink to send messages to the [`SessionManager`](super::SessionManager).
    pub(crate) to_session_manager: MeteredPollSender<ActiveSessionMessage<N>>,
    /// A message that needs to be delivered to the session manager
    pub(crate) pending_message_to_session: Option<ActiveSessionMessage<N>>,
    /// Incoming internal requests which are delegated to the remote peer.
    pub(crate) internal_request_rx: Fuse<ReceiverStream<PeerRequest<N>>>,
    /// All requests sent to the remote peer we're waiting on a response for, including `snap/2`
    /// requests ([`PeerRequest::GetSnap`]).
    pub(crate) inflight_requests: FxHashMap<u64, InflightRequest<PeerRequest<N>>>,
    /// All requests that were sent by the remote peer and we're waiting on an internal response
    pub(crate) received_requests_from_remote: Vec<ReceivedRequest<N>>,
    /// Buffered messages that should be handled and sent to the peer.
    pub(crate) queued_outgoing: QueuedOutgoingMessages<N>,
    /// The maximum time we wait for a response from a peer.
    pub(crate) internal_request_timeout: Arc<AtomicU64>,
    /// Interval when to check for timed out requests.
    pub(crate) internal_request_timeout_interval: Interval,
    /// If an [`ActiveSession`] does not receive a response at all within this duration then it is
    /// considered a protocol violation and the session will initiate a drop.
    pub(crate) protocol_breach_request_timeout: Duration,
    /// Used to reserve a slot to guarantee that the termination message is delivered
    pub(crate) terminate_message:
        Option<(PollSender<ActiveSessionMessage<N>>, ActiveSessionMessage<N>)>,
    /// The eth69 range info for the remote peer.
    /// This is `None` for peers negotiating versions below `eth/69`.
    pub(crate) range_info: Option<BlockRangeInfo>,
    /// The eth69 range info for the local node (this node).
    /// This represents the range of blocks that this node can serve to other peers.
    pub(crate) local_range_info: BlockRangeInfo,
    /// Optional interval for sending periodic range updates to the remote peer (eth69+)
    /// The interval is set to one epoch duration (~6.4 minutes), but updates are only sent when
    /// the block height has advanced by at least one epoch (32 blocks) since the last update
    pub(crate) range_update_interval: Option<Interval>,
    /// The last latest block number we sent in a range update
    /// Used to avoid sending unnecessary updates when block height hasn't changed significantly
    pub(crate) last_sent_latest_block: Option<u64>,
    /// Deadline for flushing the disconnect message, armed when the disconnect starts.
    pub(crate) disconnect_deadline: Option<Pin<Box<time::Sleep>>>,
    /// The protocol breach this session is disconnecting for, reported once the disconnect ends.
    pub(crate) breach: Option<EthStreamError>,
    /// Whether to hash the transactions of incoming broadcasts, see
    /// [`SessionManager`](super::SessionManager).
    pub(crate) hash_broadcasts: bool,
}

impl<N: NetworkPrimitives> ActiveSession<N> {
    /// Returns `true` if the session is currently in the process of disconnecting
    fn is_disconnecting(&self) -> bool {
        self.conn.inner().is_disconnecting()
    }

    /// Returns the next request id
    const fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Shrinks the capacity of the outgoing message queue once it is drained.
    ///
    /// The buffered incoming requests need no shrinking: the receive loop stops reading from the
    /// wire while more than [`MAX_QUEUED_OUTGOING_RESPONSES`] of them are pending, which keeps
    /// that buffer's capacity small.
    pub fn shrink_to_fit(&mut self) {
        self.queued_outgoing.shrink_to_fit();
    }

    /// Drains messages queued for sending into the connection's sink as long as the connection
    /// can accept more, without flushing the underlying transport.
    ///
    /// This always advances the sink at least once, even with nothing queued, so connection
    /// keepalive (ping) timers embedded in the sink's readiness logic are polled every session
    /// poll.
    ///
    /// Returns `true` if at least one message was handed to the connection.
    ///
    /// A readiness error closes the session: a satellite connection reports messages it already
    /// accepted but the wire rejected through its readiness.
    fn poll_send_queued(&mut self, cx: &mut Context<'_>) -> Result<bool, EthStreamError> {
        let mut progress = false;
        while let Poll::Ready(ready) = self.conn.poll_ready_unpin(cx) {
            ready?;
            let Some(msg) = self.queued_outgoing.pop_front() else { break };
            progress = true;
            let res = match msg {
                OutgoingMessage::Snap(msg) => self.conn.start_send_snap(msg),
                OutgoingMessage::Eth(msg) => self.conn.start_send_unpin(msg),
                OutgoingMessage::Broadcast(msg) => self.conn.start_send_broadcast(msg),
                OutgoingMessage::Raw(msg) => self.conn.start_send_raw(msg),
            };
            res?;
        }
        Ok(progress)
    }

    /// Handle a message read from the connection.
    ///
    /// Returns an error if the message is considered to be in violation of the protocol.
    fn on_incoming_message(&mut self, msg: EthMessage<N>) -> OnIncomingMessageOutcome<N> {
        /// A macro that handles an incoming request
        /// This creates a new channel and tries to send the sender half to the session while
        /// storing the receiver half internally so the pending response can be polled.
        macro_rules! on_request {
            ($req:ident, $resp_item:ident, $req_item:ident) => {{
                let RequestPair { request_id, message: request } = $req;
                let (tx, response) = oneshot::channel();
                let received = ReceivedRequest {
                    request_id,
                    rx: PeerResponse::$resp_item { response },
                    received: Instant::now(),
                };
                self.received_requests_from_remote.push(received);
                self.try_emit_request(PeerMessage::EthRequest(PeerRequest::$req_item {
                    request,
                    response: tx,
                }))
                .into()
            }};
        }

        /// Processes a response received from the peer
        ///
        /// `$prepare` gets the message before it is sent on, if the request is still waiting.
        macro_rules! on_response {
            ($resp:ident, $item:ident $(, $prepare:expr)?) => {{
                let RequestPair { request_id, message } = $resp;
                if let Some(req) = self.inflight_requests.remove(&request_id) {
                    match req.request {
                        RequestState::Waiting(PeerRequest::$item { response, .. }) => {
                            trace!(peer_id=?self.remote_peer_id, ?request_id, "received response from peer");
                            $($prepare(&message);)?
                            let _ = response.send(Ok(message));
                            self.update_request_timeout(req.timestamp, Instant::now());
                        }
                        RequestState::Waiting(request) => {
                            // The peer replied to a request id we handed out, but with the wrong
                            // response type. This cancels the pending request, so it must cost the
                            // peer reputation. Without the penalty the peer can kill any request we
                            // send it, repeatedly and for free.
                            debug!(target: "net::session", ?request_id, remote_peer_id=?self.remote_peer_id, "received response of wrong type");
                            self.on_bad_message();
                            request.send_bad_response();
                        }
                        RequestState::TimedOut => {
                            // request was already timed out internally
                            self.update_request_timeout(req.timestamp, Instant::now());
                        }
                    }
                } else {
                    trace!(peer_id=?self.remote_peer_id, ?request_id, "received response to unknown request");
                    // we received a response to a request we never sent
                    self.on_bad_message();
                }

                OnIncomingMessageOutcome::Ok
            }};
        }

        match msg {
            message @ EthMessage::Status(_) => OnIncomingMessageOutcome::BadMessage {
                error: EthStreamError::EthHandshakeError(EthHandshakeError::StatusNotInHandshake),
                message,
            },
            EthMessage::NewBlockHashes(msg) => {
                self.try_emit_broadcast(PeerMessage::NewBlockHashes(msg)).into()
            }
            EthMessage::NewBlock(msg) => {
                let block = NewBlockMessage {
                    hash: msg.block().header().hash_slow(),
                    block: Arc::new(*msg),
                };
                self.try_emit_broadcast(PeerMessage::NewBlock(block)).into()
            }
            EthMessage::Transactions(msg) => {
                if self.hash_broadcasts {
                    hash_transactions(&msg, MAX_HASHED_BROADCAST_SIZE);
                }
                self.try_emit_broadcast(PeerMessage::ReceivedTransaction(msg)).into()
            }
            EthMessage::NewPooledTransactionHashes66(msg) => {
                self.try_emit_broadcast(PeerMessage::PooledTransactions(msg.into())).into()
            }
            EthMessage::NewPooledTransactionHashes68(msg) => {
                self.try_emit_broadcast(PeerMessage::PooledTransactions(msg.into())).into()
            }
            EthMessage::NewPooledTransactionHashes72(msg) => {
                self.try_emit_broadcast(PeerMessage::PooledTransactions(msg.into())).into()
            }
            EthMessage::GetBlockHeaders(req) => {
                on_request!(req, BlockHeaders, GetBlockHeaders)
            }
            EthMessage::BlockHeaders(resp) => {
                on_response!(resp, GetBlockHeaders)
            }
            EthMessage::GetBlockBodies(req) => {
                on_request!(req, BlockBodies, GetBlockBodies)
            }
            EthMessage::BlockBodies(resp) => {
                on_response!(resp, GetBlockBodies)
            }
            EthMessage::GetPooledTransactions(req) => {
                on_request!(req, PooledTransactions, GetPooledTransactions)
            }
            EthMessage::PooledTransactions(resp) => {
                // The transactions manager needs every hash to verify the response.
                on_response!(resp, GetPooledTransactions, |txs| hash_transactions(txs, usize::MAX))
            }
            EthMessage::GetNodeData(req) => {
                on_request!(req, NodeData, GetNodeData)
            }
            EthMessage::NodeData(resp) => {
                on_response!(resp, GetNodeData)
            }
            EthMessage::GetReceipts(req) => {
                if self.conn.version() >= EthVersion::Eth69 {
                    on_request!(req, Receipts69, GetReceipts69)
                } else {
                    on_request!(req, Receipts, GetReceipts)
                }
            }
            EthMessage::GetReceipts70(req) => {
                on_request!(req, Receipts70, GetReceipts70)
            }
            EthMessage::Receipts(resp) => {
                on_response!(resp, GetReceipts)
            }
            EthMessage::Receipts69(resp) => {
                on_response!(resp, GetReceipts69)
            }
            EthMessage::Receipts70(resp) => {
                on_response!(resp, GetReceipts70)
            }
            EthMessage::GetBlockAccessLists(req) => {
                on_request!(req, BlockAccessLists, GetBlockAccessLists)
            }
            EthMessage::BlockAccessLists(resp) => {
                on_response!(resp, GetBlockAccessLists)
            }
            EthMessage::Cells(resp) => {
                if let Some(req) = self.inflight_requests.get(&resp.request_id) &&
                    let RequestState::Waiting(PeerRequest::GetCells { request, .. }) =
                        &req.request &&
                    let Err(err) = resp.message.validate_response(request)
                {
                    debug!(target: "net::session", request_id=?resp.request_id, %err, remote_peer_id=?self.remote_peer_id, "received invalid cells response");
                    if let Some(req) = self.inflight_requests.remove(&resp.request_id) &&
                        let RequestState::Waiting(request) = req.request
                    {
                        request.send_bad_response();
                    }
                    self.on_bad_message();
                    return OnIncomingMessageOutcome::Ok
                }
                on_response!(resp, GetCells)
            }
            EthMessage::BlockRangeUpdate(msg) => {
                // Validate that earliest <= latest according to the spec
                if msg.earliest > msg.latest {
                    return OnIncomingMessageOutcome::BadMessage {
                        error: EthStreamError::InvalidMessage(MessageError::Other(format!(
                            "invalid block range: earliest ({}) > latest ({})",
                            msg.earliest, msg.latest
                        ))),
                        message: EthMessage::BlockRangeUpdate(msg),
                    };
                }

                // Validate that the latest hash is not zero
                if msg.latest_hash.is_zero() {
                    return OnIncomingMessageOutcome::BadMessage {
                        error: EthStreamError::InvalidMessage(MessageError::Other(
                            "invalid block range: latest_hash cannot be zero".to_string(),
                        )),
                        message: EthMessage::BlockRangeUpdate(msg),
                    };
                }

                if let Some(range_info) = self.range_info.as_ref() {
                    range_info.update(msg.earliest, msg.latest, msg.latest_hash);
                }

                OnIncomingMessageOutcome::Ok
            }
            EthMessage::GetCells(resp) => {
                on_request!(resp, Cells, GetCells)
            }
            EthMessage::Other(bytes) => self.try_emit_broadcast(PeerMessage::Other(bytes)).into(),
        }
    }

    /// Handles an inbound `snap/2` message.
    ///
    /// Responses are correlated to the in-flight [`PeerRequest::GetSnap`] by `request_id` (shared
    /// with eth requests in [`Self::inflight_requests`]) and type-checked against the originally
    /// sent request kind; unsolicited or mismatched ones count as bad messages. Inbound requests
    /// are routed upward as [`PeerRequest::GetSnap`], same as any other eth request.
    fn on_incoming_snap_message(
        &mut self,
        mut msg: SnapProtocolMessage,
    ) -> OnIncomingMessageOutcome<N> {
        let request_id = msg.request_id();
        if !msg.is_response() {
            let (tx, response) = oneshot::channel();
            self.received_requests_from_remote.push(ReceivedRequest {
                request_id,
                rx: PeerResponse::Snap { response },
                received: Instant::now(),
            });
            return self
                .try_emit_request(PeerMessage::EthRequest(PeerRequest::GetSnap {
                    request: msg,
                    response: tx,
                }))
                .into()
        }

        let Some(req) = self.inflight_requests.remove(&request_id) else {
            trace!(target: "net::session", ?request_id, remote_peer_id=?self.remote_peer_id, "received snap response to unknown request");
            self.on_bad_message();
            return OnIncomingMessageOutcome::Ok
        };

        match req.request {
            RequestState::Waiting(PeerRequest::GetSnap { request, response }) => {
                if Some(msg.message_id()) != request.message_id().response() {
                    debug!(target: "net::session", ?request_id, msg_id=?msg.message_id(), remote_peer_id=?self.remote_peer_id, "received snap response of wrong type");
                    self.on_bad_message();
                    let _ = response.send(Err(RequestError::BadResponse));
                    return OnIncomingMessageOutcome::Ok
                }
                // Restore the caller's original request id, not the wire-assigned one.
                msg.set_request_id(request.request_id());
                match SnapResponse::try_from(msg) {
                    Ok(snap_response) => {
                        trace!(target: "net::session", ?request_id, remote_peer_id=?self.remote_peer_id, "received snap response from peer");
                        let _ = response.send(Ok(snap_response));
                        self.update_request_timeout(req.timestamp, Instant::now());
                    }
                    Err(_) => {
                        let _ = response.send(Err(RequestError::BadResponse));
                    }
                }
            }
            RequestState::Waiting(request) => {
                // A different PeerRequest kind was pending for this id: the peer answered an `eth`
                // request with a `snap` message. Same as the wrong-type case above, this cancels
                // the pending request and must be penalized.
                debug!(target: "net::session", ?request_id, msg_id=?msg.message_id(), remote_peer_id=?self.remote_peer_id, "received snap response for non-snap request");
                self.on_bad_message();
                request.send_bad_response();
            }
            RequestState::TimedOut => {
                self.update_request_timeout(req.timestamp, Instant::now());
            }
        }
        OnIncomingMessageOutcome::Ok
    }

    /// Handle an internal peer request that will be sent to the remote.
    fn on_internal_peer_request(&mut self, request: PeerRequest<N>, deadline: Instant) {
        let version = self.conn.version();
        if !Self::is_request_supported_for_version(&request, version) {
            debug!(
                target: "net",
                ?request,
                peer_id=?self.remote_peer_id,
                ?version,
                "Request not supported for negotiated eth version",
            );
            request.send_err_response(RequestError::UnsupportedCapability);
            return;
        }

        // `GetSnap` isn't covered by the eth-version check above, and a connection that never
        // negotiated `snap/2` can't send one without erroring the whole session.
        if matches!(request, PeerRequest::GetSnap { .. }) && !self.conn.supports_snap() {
            request.send_err_response(RequestError::UnsupportedCapability);
            return;
        }

        if let PeerRequest::GetCells { request: cells, .. } = &request &&
            let Err(err) = cells.cell_mask.validate(&cells.hashes, false)
        {
            error!(target: "net", peer_id=?self.remote_peer_id, %err, "Rejected invalid local cell request");
            request.send_err_response(RequestError::InvalidRequest);
            return
        }

        let request_id = self.next_id();
        trace!(?request, peer_id=?self.remote_peer_id, ?request_id, "sending request to peer");
        let msg = match request.create_request_message(request_id) {
            RequestMessage::Eth(msg) => msg.into(),
            RequestMessage::Snap(msg) => OutgoingMessage::Snap(msg),
        };

        self.queued_outgoing.push_back(msg);
        let req = InflightRequest {
            request: RequestState::Waiting(request),
            timestamp: Instant::now(),
            deadline,
        };
        self.inflight_requests.insert(request_id, req);
    }

    #[inline]
    fn is_request_supported_for_version(request: &PeerRequest<N>, version: EthVersion) -> bool {
        request.is_supported_by_eth_version(version)
    }

    /// Handle a message received from the internal network
    fn on_internal_peer_message(&mut self, msg: PeerMessage<N>) {
        match msg {
            PeerMessage::NewBlockHashes(msg) => {
                self.queued_outgoing.push_back(EthMessage::NewBlockHashes(msg).into());
            }
            PeerMessage::NewBlock(msg) => {
                self.queued_outgoing.push_back(EthBroadcastMessage::NewBlock(msg.block).into());
            }
            PeerMessage::PooledTransactions(msg) => {
                if msg.is_valid_for_version(self.conn.version()) {
                    self.queued_outgoing.push_pooled_hashes(msg);
                } else {
                    self.queued_outgoing.broadcast_items.sub(msg.len());
                    debug!(target: "net", ?msg,  version=?self.conn.version(), "Message is invalid for connection version, skipping");
                }
            }
            PeerMessage::EthRequest(req) => {
                let deadline = self.request_deadline();
                self.on_internal_peer_request(req, deadline);
            }
            PeerMessage::SendTransactions(msg) => {
                self.queued_outgoing.push_back(EthBroadcastMessage::Transactions(msg).into());
            }
            PeerMessage::SendBroadcastPoolTransactions(msg) => {
                self.queued_outgoing
                    .push_back(EthBroadcastMessage::BroadcastPoolTransactions(msg).into());
            }
            PeerMessage::BlockRangeUpdated(_) => {}
            PeerMessage::ReceivedTransaction(_) => {
                unreachable!("Not emitted by network")
            }
            PeerMessage::Other(other) => {
                self.queued_outgoing.push_back(OutgoingMessage::Raw(other));
            }
        }
    }

    /// Returns the deadline timestamp at which the request times out
    fn request_deadline(&self) -> Instant {
        Instant::now() +
            Duration::from_millis(self.internal_request_timeout.load(Ordering::Relaxed))
    }

    /// Handle a Response to the peer
    ///
    /// This will queue the response to be sent to the peer
    fn handle_outgoing_response(&mut self, id: u64, resp: PeerResponseResult<N>) {
        match resp.try_into_message(id) {
            Ok(RequestMessage::Eth(msg)) => {
                self.queued_outgoing.push_back(msg.into());
            }
            Ok(RequestMessage::Snap(msg)) => {
                self.queued_outgoing.push_back(OutgoingMessage::Snap(msg));
            }
            Err(err) => {
                debug!(target: "net", %err, "Failed to respond to received request");
            }
        }
    }

    /// Send a message back to the [`SessionManager`](super::SessionManager).
    ///
    /// Returns the message if the bounded channel is currently unable to handle this message.
    #[expect(clippy::result_large_err)]
    fn try_emit_broadcast(&self, message: PeerMessage<N>) -> Result<(), ActiveSessionMessage<N>> {
        let Some(sender) = self.to_session_manager.inner().get_ref() else { return Ok(()) };

        match sender
            .try_send(ActiveSessionMessage::ValidMessage { peer_id: self.remote_peer_id, message })
        {
            Ok(_) => Ok(()),
            Err(err) => {
                trace!(
                    target: "net",
                    %err,
                    "no capacity for incoming broadcast",
                );
                match err {
                    TrySendError::Full(msg) => Err(msg),
                    TrySendError::Closed(_) => Ok(()),
                }
            }
        }
    }

    /// Send a message back to the [`SessionManager`](super::SessionManager)
    /// covering both broadcasts and incoming requests.
    ///
    /// Returns the message if the bounded channel is currently unable to handle this message.
    #[expect(clippy::result_large_err)]
    fn try_emit_request(&self, message: PeerMessage<N>) -> Result<(), ActiveSessionMessage<N>> {
        let Some(sender) = self.to_session_manager.inner().get_ref() else { return Ok(()) };

        match sender
            .try_send(ActiveSessionMessage::ValidMessage { peer_id: self.remote_peer_id, message })
        {
            Ok(_) => Ok(()),
            Err(err) => {
                trace!(
                    target: "net",
                    %err,
                    "no capacity for incoming request",
                );
                match err {
                    TrySendError::Full(msg) => Err(msg),
                    TrySendError::Closed(_) => {
                        // Note: this would mean the `SessionManager` was dropped, which is already
                        // handled by checking if the command receiver channel has been closed.
                        Ok(())
                    }
                }
            }
        }
    }

    /// Notify the manager that the peer sent a bad message
    fn on_bad_message(&self) {
        let Some(sender) = self.to_session_manager.inner().get_ref() else { return };
        let _ = sender.try_send(ActiveSessionMessage::BadMessage { peer_id: self.remote_peer_id });
    }

    /// Reports protocol breaches and keepalive timeouts as errors after disconnecting.
    fn emit_disconnect(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some(error) = self.breach.take() {
            return self.close_on_error(error, cx)
        }
        if self.conn.inner().ping_timed_out() {
            return self.close_on_error(P2PStreamError::PingTimeout.into(), cx)
        }

        trace!(target: "net::session", remote_peer_id=?self.remote_peer_id, "emitting disconnect");
        let msg = ActiveSessionMessage::Disconnected {
            peer_id: self.remote_peer_id,
            remote_addr: self.remote_addr,
        };

        self.terminate_message = Some((self.to_session_manager.inner().clone(), msg));
        self.poll_terminate_message(cx).expect("message is set")
    }

    /// Report back that this session has been closed due to an error
    fn close_on_error(&mut self, error: EthStreamError, cx: &mut Context<'_>) -> Poll<()> {
        let msg = ActiveSessionMessage::ClosedOnConnectionError {
            peer_id: self.remote_peer_id,
            remote_addr: self.remote_addr,
            error,
        };
        self.terminate_message = Some((self.to_session_manager.inner().clone(), msg));
        self.poll_terminate_message(cx).expect("message is set")
    }

    /// Starts the disconnect process
    fn start_disconnect(&mut self, reason: DisconnectReason) -> Result<(), EthStreamError> {
        Ok(self.conn.inner_mut().start_disconnect(reason)?)
    }

    /// Flushes the disconnect message and emits the corresponding message
    fn poll_disconnect(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        debug_assert!(self.is_disconnecting(), "not disconnecting");

        let deadline = self
            .disconnect_deadline
            .get_or_insert_with(|| Box::pin(time::sleep(DISCONNECT_TIMEOUT)));

        // try to close the flush out the remaining Disconnect message, but don't wait forever: a
        // peer that stops reading would otherwise pin this session.
        if self.conn.poll_close_unpin(cx).is_pending() {
            ready!(deadline.as_mut().poll(cx));
            debug!(target: "net::session", remote_peer_id=?self.remote_peer_id, "timed out flushing disconnect");
        }
        self.emit_disconnect(cx)
    }

    /// Disconnects with [`DisconnectReason::ProtocolBreach`] and reports `error` once done.
    fn disconnect_on_breach(&mut self, error: EthStreamError, cx: &mut Context<'_>) -> Poll<()> {
        self.on_bad_message();
        self.breach = Some(error);
        self.try_disconnect(DisconnectReason::ProtocolBreach, cx)
    }

    /// Attempts to disconnect by sending the given disconnect reason
    fn try_disconnect(&mut self, reason: DisconnectReason, cx: &mut Context<'_>) -> Poll<()> {
        match self.start_disconnect(reason) {
            Ok(()) => {
                // we're done
                self.poll_disconnect(cx)
            }
            Err(err) => {
                debug!(target: "net::session", %err, remote_peer_id=?self.remote_peer_id, "could not send disconnect");
                self.close_on_error(err, cx)
            }
        }
    }

    /// Checks for _internally_ timed out requests.
    ///
    /// If a requests misses its deadline, then it is timed out internally.
    /// If a request misses the `protocol_breach_request_timeout` then this session is considered in
    /// protocol violation and will close.
    ///
    /// Returns `true` if a peer missed the `protocol_breach_request_timeout`, in which case the
    /// session should be terminated.
    #[must_use]
    fn check_timed_out_requests(&mut self, now: Instant) -> bool {
        // Keep scanning after a breach: the session may stay open, and callers such as the
        // transaction fetcher rely on the session to resolve every expired request.
        let mut breach = false;
        // A shorter RTT estimate can give new requests earlier deadlines than any already
        // in flight. Keep the regular tick if it comes first.
        let next_tick = now + self.internal_request_timeout_interval.period();
        let mut next_deadline = next_tick;
        for (id, req) in &mut self.inflight_requests {
            if req.is_timed_out(now) {
                if req.is_waiting() {
                    debug!(target: "net::session", ?id, remote_peer_id=?self.remote_peer_id, "timed out outgoing request");
                    req.timeout();
                } else if now - req.timestamp > self.protocol_breach_request_timeout {
                    breach = true;
                }
            } else {
                next_deadline = next_deadline.min(req.deadline);
            }
        }

        if next_deadline < next_tick {
            self.internal_request_timeout_interval.reset_at(next_deadline);
        }

        breach
    }

    /// Updates the request timeout with a request's timestamps
    fn update_request_timeout(&mut self, sent: Instant, received: Instant) {
        let elapsed = received.saturating_duration_since(sent);

        let current = Duration::from_millis(self.internal_request_timeout.load(Ordering::Relaxed));
        let request_timeout = calculate_new_timeout(current, elapsed);

        // A new interval ticks immediately, so recheck outstanding requests even when the
        // period is unchanged. Drop the armed timer after the last reply to avoid an idle wakeup.
        if !self.inflight_requests.is_empty() &&
            request_timeout == self.internal_request_timeout_interval.period()
        {
            self.internal_request_timeout_interval.reset_at(received);
            return
        }

        self.internal_request_timeout.store(request_timeout.as_millis() as u64, Ordering::Relaxed);
        self.internal_request_timeout_interval = request_timeout_interval(request_timeout);
    }

    /// If a termination message is queued this will try to send it
    fn poll_terminate_message(&mut self, cx: &mut Context<'_>) -> Option<Poll<()>> {
        let (mut tx, msg) = self.terminate_message.take()?;
        match tx.poll_reserve(cx) {
            Poll::Pending => {
                self.terminate_message = Some((tx, msg));
                return Some(Poll::Pending)
            }
            Poll::Ready(Ok(())) => {
                let _ = tx.send_item(msg);
            }
            Poll::Ready(Err(_)) => {
                // channel closed
            }
        }
        // terminate the task
        Some(Poll::Ready(()))
    }
}

impl<N: NetworkPrimitives> Future for ActiveSession<N> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        // if the session is terminate we have to send the termination message before we can close
        if let Some(terminate) = this.poll_terminate_message(cx) {
            return terminate
        }

        if this.is_disconnecting() {
            return this.poll_disconnect(cx)
        }

        // The receive loop can be CPU intensive since it involves message decoding which could take
        // up a lot of resources and increase latencies for other sessions if not yielded manually.
        // If the budget is exhausted we manually yield back control to the (coop) scheduler. This
        // manual yield point should prevent situations where polling appears to be frozen. See also <https://tokio.rs/blog/2020-04-preemption>
        // And tokio's docs on cooperative scheduling <https://docs.rs/tokio/latest/tokio/task/#cooperative-scheduling>
        let mut budget = RECEIVE_MESSAGE_BUDGET;

        // The main poll loop that drives the session
        'main: loop {
            let mut progress = false;
            let mut receive_pending = false;

            // we prioritize incoming commands sent from the session manager
            loop {
                match this.commands_rx.poll_next_unpin(cx) {
                    Poll::Pending => break,
                    Poll::Ready(None) => {
                        // this is only possible when the manager was dropped, in which case we also
                        // terminate this session
                        return Poll::Ready(())
                    }
                    Poll::Ready(Some(cmd)) => {
                        progress = true;
                        match cmd {
                            SessionCommand::Disconnect { reason } => {
                                debug!(
                                    target: "net::session",
                                    ?reason,
                                    remote_peer_id=?this.remote_peer_id,
                                    "Received disconnect command for session"
                                );
                                let reason =
                                    reason.unwrap_or(DisconnectReason::DisconnectRequested);

                                return this.try_disconnect(reason, cx)
                            }
                            SessionCommand::Message(msg) => {
                                this.on_internal_peer_message(msg);
                            }
                        }
                    }
                }
            }

            // Drain the unbounded channel (broadcast overflow + disconnect commands)
            while let Poll::Ready(Some(cmd)) = this.unbounded_rx.poll_recv(cx) {
                progress = true;
                match cmd {
                    SessionCommand::Message(msg) => {
                        this.unbounded_broadcast_msgs.increment(1);
                        this.on_internal_peer_message(msg);
                    }
                    SessionCommand::Disconnect { reason } => {
                        let reason = reason.unwrap_or(DisconnectReason::DisconnectRequested);
                        return this.try_disconnect(reason, cx);
                    }
                }
            }

            let mut deadline = None;
            while let Poll::Ready(Some(req)) = this.internal_request_rx.poll_next_unpin(cx) {
                progress = true;
                let deadline = *deadline.get_or_insert_with(|| this.request_deadline());
                this.on_internal_peer_request(req, deadline);
            }

            // Advance all active requests.
            // We remove each request one by one and add them back.
            for idx in (0..this.received_requests_from_remote.len()).rev() {
                let mut req = this.received_requests_from_remote.swap_remove(idx);
                match req.rx.poll(cx) {
                    Poll::Pending => {
                        // not ready yet
                        this.received_requests_from_remote.push(req);
                    }
                    Poll::Ready(resp) => {
                        this.handle_outgoing_response(req.request_id, resp);
                    }
                }
            }

            // Send messages by advancing the sink and queuing in buffered messages. The sink only
            // buffers sent messages; the explicit flush happens once per poll after the main
            // loop, so messages queued across the loop's passes batch up (the sink still writes
            // out on its own for control messages and when its write buffer runs full).
            match this.poll_send_queued(cx) {
                Ok(sent) => progress |= sent,
                Err(err) => {
                    debug!(target: "net::session", %err, remote_peer_id=?this.remote_peer_id, "failed to send message");
                    // notify the manager
                    return this.close_on_error(err, cx)
                }
            }

            // read incoming messages from the wire
            'receive: loop {
                // ensure we still have enough budget for another iteration
                budget -= 1;
                if budget == 0 {
                    // make sure we're woken up again
                    cx.waker().wake_by_ref();
                    break 'main
                }

                // try to resend the pending message that we could not send because the channel was
                // full. [`PollSender`] will ensure that we're woken up again when the channel is
                // ready to receive the message, and will only error if the channel is closed.
                if let Some(msg) = this.pending_message_to_session.take() {
                    match this.to_session_manager.poll_reserve(cx) {
                        Poll::Ready(Ok(_)) => {
                            let _ = this.to_session_manager.send_item(msg);
                        }
                        Poll::Ready(Err(_)) => return Poll::Ready(()),
                        Poll::Pending => {
                            this.pending_message_to_session = Some(msg);
                            break 'receive
                        }
                    };
                }

                // check whether we should throttle incoming messages
                if this.received_requests_from_remote.len() > MAX_QUEUED_OUTGOING_RESPONSES {
                    // we're currently waiting for the responses to the peer's requests which aren't
                    // queued as outgoing yet
                    //
                    // Note: we don't need to register the waker here because we polled the requests
                    // above
                    break 'receive
                }

                // we also need to check if we have multiple responses queued up
                if this.queued_outgoing.response_count() > MAX_QUEUED_OUTGOING_RESPONSES {
                    // if we've queued up more responses than allowed, we don't poll for new
                    // messages and break the receive loop early
                    //
                    // Note: we don't need to register the waker here because we still have
                    // queued messages and the sink impl registered the waker because we've
                    // already advanced it to `Pending` earlier
                    break 'receive
                }

                match this.conn.poll_next_unpin(cx) {
                    Poll::Pending => {
                        receive_pending = true;
                        break
                    }
                    Poll::Ready(None) => {
                        if this.is_disconnecting() {
                            break
                        }
                        debug!(target: "net::session", remote_peer_id=?this.remote_peer_id, "eth stream completed");
                        return this.emit_disconnect(cx)
                    }
                    Poll::Ready(Some(res)) => {
                        match res {
                            Ok(msg) => {
                                let outcome = match msg {
                                    EthSnapMessage::Eth(msg) => {
                                        trace!(target: "net::session", msg_id=?msg.message_id(), remote_peer_id=?this.remote_peer_id, "received eth message");
                                        // decode and handle message
                                        this.on_incoming_message(msg)
                                    }
                                    EthSnapMessage::Snap(msg) => this.on_incoming_snap_message(msg),
                                };
                                match outcome {
                                    OnIncomingMessageOutcome::Ok => {
                                        // handled successfully
                                        progress = true;
                                    }
                                    OnIncomingMessageOutcome::BadMessage { error, message } => {
                                        debug!(target: "net::session", %error, msg=?message, remote_peer_id=?this.remote_peer_id, "received invalid protocol message");
                                        return this.disconnect_on_breach(error, cx)
                                    }
                                    OnIncomingMessageOutcome::NoCapacity(msg) => {
                                        // failed to send due to lack of capacity
                                        this.pending_message_to_session = Some(msg);
                                    }
                                }
                            }
                            Err(err) => {
                                debug!(target: "net::session", %err, remote_peer_id=?this.remote_peer_id, "failed to receive message");
                                if err.is_protocol_breach() {
                                    return this.disconnect_on_breach(err, cx)
                                }
                                return this.close_on_error(err, cx)
                            }
                        }
                    }
                }
            }

            // Avoid one extra empty outer-loop pass after the wire is pending, unless the receive
            // pass produced work that should be driven immediately.
            if receive_pending &&
                this.queued_outgoing.is_empty() &&
                this.pending_message_to_session.is_none() &&
                this.received_requests_from_remote.is_empty()
            {
                break 'main
            }

            if !progress {
                break 'main
            }
        }

        if let Some(interval) = &mut this.range_update_interval {
            // Check if we should send a range update based on block height changes
            while interval.poll_tick(cx).is_ready() {
                let current_latest = this.local_range_info.latest();
                // The first update is always sent; after that, only send if block height has
                // advanced by at least one epoch (32 blocks).
                let should_send = this.last_sent_latest_block.is_none_or(|last_sent| {
                    current_latest.saturating_sub(last_sent) >= EPOCH_SLOTS
                });

                if should_send {
                    this.queued_outgoing.push_back(
                        EthMessage::BlockRangeUpdate(this.local_range_info.to_message()).into(),
                    );
                    this.last_sent_latest_block = Some(current_latest);
                }
            }
        }

        if !this.inflight_requests.is_empty() {
            while this.internal_request_timeout_interval.poll_tick(cx).is_ready() {
                // Check for timed out requests. A message still waiting for the manager goes first:
                // the breached request stays in flight, so a later tick can still report it.
                if this.check_timed_out_requests(Instant::now()) &&
                    this.pending_message_to_session.is_none() &&
                    let Poll::Ready(Ok(_)) = this.to_session_manager.poll_reserve(cx)
                {
                    let msg = ActiveSessionMessage::ProtocolBreach { peer_id: this.remote_peer_id };
                    this.pending_message_to_session = Some(msg);
                }
            }
        }

        // Send anything the interval handlers above queued, then flush the transport for
        // everything buffered during this poll. This also resumes a flush that returned pending
        // on an earlier poll; a no-op if nothing is buffered.
        if let Err(err) = this.poll_send_queued(cx) {
            debug!(target: "net::session", %err, remote_peer_id=?this.remote_peer_id, "failed to send message");
            return this.close_on_error(err, cx)
        }
        match this.conn.poll_flush_unpin(cx) {
            Poll::Pending | Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => {
                debug!(target: "net::session", %err, remote_peer_id=?this.remote_peer_id, "failed to flush connection");
                return this.close_on_error(err, cx)
            }
        }

        // Polling sink readiness can start a keepalive disconnect. Arm its deadline before
        // yielding, since the expired keepalive timer cannot wake the session again.
        if this.is_disconnecting() {
            return this.poll_disconnect(cx)
        }

        this.shrink_to_fit();

        Poll::Pending
    }
}

/// Tracks a request received from the peer
pub(crate) struct ReceivedRequest<N: NetworkPrimitives> {
    /// Protocol Identifier
    request_id: u64,
    /// Receiver half of the channel that's supposed to receive the proper response.
    rx: PeerResponse<N>,
    /// Timestamp when we read this msg from the wire.
    #[expect(dead_code)]
    received: Instant,
}

/// A request that waits for a response from the peer
pub(crate) struct InflightRequest<R> {
    /// Request we sent to peer and the internal response channel
    request: RequestState<R>,
    /// Instant when the request was sent
    timestamp: Instant,
    /// Time limit for the response
    deadline: Instant,
}

impl<N: NetworkPrimitives> InflightRequest<PeerRequest<N>> {
    /// Returns true if the request is timedout
    #[inline]
    fn is_timed_out(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// Returns true if we're still waiting for a response
    #[inline]
    const fn is_waiting(&self) -> bool {
        matches!(self.request, RequestState::Waiting(_))
    }

    /// This will timeout the request by sending an error response to the internal channel
    fn timeout(&mut self) {
        let mut req = RequestState::TimedOut;
        std::mem::swap(&mut self.request, &mut req);

        if let RequestState::Waiting(req) = req {
            req.send_err_response(RequestError::Timeout);
        }
    }
}

/// All outcome variants when handling an incoming message
enum OnIncomingMessageOutcome<N: NetworkPrimitives> {
    /// Message successfully handled.
    Ok,
    /// Message is considered to be in violation of the protocol
    BadMessage { error: EthStreamError, message: EthMessage<N> },
    /// Currently no capacity to handle the message
    NoCapacity(ActiveSessionMessage<N>),
}

impl<N: NetworkPrimitives> From<Result<(), ActiveSessionMessage<N>>>
    for OnIncomingMessageOutcome<N>
{
    fn from(res: Result<(), ActiveSessionMessage<N>>) -> Self {
        match res {
            Ok(_) => Self::Ok,
            Err(msg) => Self::NoCapacity(msg),
        }
    }
}

enum RequestState<R> {
    /// Waiting for the response
    Waiting(R),
    /// Request already timed out
    TimedOut,
}

/// Outgoing messages that can be sent over the wire.
#[derive(Debug)]
pub(crate) enum OutgoingMessage<N: NetworkPrimitives> {
    /// A message that is owned.
    Eth(EthMessage<N>),
    /// A message that may be shared by multiple sessions.
    Broadcast(EthBroadcastMessage<N>),
    /// A raw capability message
    Raw(RawCapabilityMessage),
    /// A `snap/2` message to send over the dedicated `eth`+`snap` stream.
    Snap(SnapProtocolMessage),
}

impl<N: NetworkPrimitives> OutgoingMessage<N> {
    /// Returns true if this is a response.
    const fn is_response(&self) -> bool {
        match self {
            Self::Eth(msg) => msg.is_response(),
            // Served snap responses count toward response backpressure; outbound snap requests do
            // not. `SnapProtocolMessage::is_response` distinguishes the two.
            Self::Snap(msg) => msg.is_response(),
            Self::Broadcast(_) | Self::Raw(_) => false,
        }
    }

    /// Returns the number of broadcast items in this message.
    ///
    /// For transaction hash announcements this is the number of hashes, for full transaction
    /// broadcasts it is the number of transactions, and for blocks it is 1.
    /// Request/response messages return 0.
    fn broadcast_item_count(&self) -> usize {
        match self {
            Self::Eth(msg) => match msg {
                EthMessage::NewBlockHashes(h) => h.len(),
                EthMessage::NewPooledTransactionHashes66(h) => h.len(),
                EthMessage::NewPooledTransactionHashes68(h) => h.hashes.len(),
                EthMessage::NewPooledTransactionHashes72(h) => h.hashes.len(),
                _ => 0,
            },
            Self::Broadcast(msg) => match msg {
                EthBroadcastMessage::NewBlock(_) => 1,
                EthBroadcastMessage::Transactions(txs) => txs.len(),
                EthBroadcastMessage::BroadcastPoolTransactions(txs) => txs.len(),
            },
            Self::Raw(_) | Self::Snap(_) => 0,
        }
    }

    /// Tries to merge pooled transaction hash announcements into this message, consuming the
    /// incoming hashes. Returns `Some(incoming)` back if the variants don't match.
    fn try_merge_hashes(
        &mut self,
        incoming: NewPooledTransactionHashes,
    ) -> Option<NewPooledTransactionHashes> {
        let Self::Eth(eth) = self else { return Some(incoming) };
        match (eth, incoming) {
            (
                EthMessage::NewPooledTransactionHashes66(existing),
                NewPooledTransactionHashes::Eth66(inc),
            ) => {
                existing.extend(inc);
                None
            }
            (
                EthMessage::NewPooledTransactionHashes68(existing),
                NewPooledTransactionHashes::Eth68(inc),
            ) => {
                existing.hashes.extend(inc.hashes);
                existing.sizes.extend(inc.sizes);
                existing.types.extend(inc.types);
                None
            }
            (
                EthMessage::NewPooledTransactionHashes72(existing),
                NewPooledTransactionHashes::Eth72(inc),
            ) => {
                // One mask describes every blob transaction in the message.
                if existing.cell_mask != inc.cell_mask {
                    return Some(inc.into())
                }
                existing.hashes.extend(inc.hashes);
                existing.sizes.extend(inc.sizes);
                existing.types.extend(inc.types);
                None
            }
            (_, incoming) => Some(incoming),
        }
    }
}

impl<N: NetworkPrimitives> From<EthMessage<N>> for OutgoingMessage<N> {
    fn from(value: EthMessage<N>) -> Self {
        Self::Eth(value)
    }
}

impl<N: NetworkPrimitives> From<EthBroadcastMessage<N>> for OutgoingMessage<N> {
    fn from(value: EthBroadcastMessage<N>) -> Self {
        Self::Broadcast(value)
    }
}

/// Returns the interval used to check for timed out requests.
///
/// Uses delayed missed-tick behavior because the interval is only polled while requests are in
/// flight, so ticks that elapsed while the session was idle must not fire in a burst.
pub(super) fn request_timeout_interval(timeout: Duration) -> Interval {
    let mut interval = time::interval(timeout);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// Calculates a new timeout using an updated estimation of the RTT
#[inline]
fn calculate_new_timeout(current_timeout: Duration, estimated_rtt: Duration) -> Duration {
    let new_timeout = estimated_rtt.mul_f64(SAMPLE_IMPACT) * TIMEOUT_SCALING;

    // this dampens sudden changes by taking a weighted mean of the old and new values
    let smoothened_timeout = current_timeout.mul_f64(1.0 - SAMPLE_IMPACT) + new_timeout;

    smoothened_timeout.clamp(MINIMUM_TIMEOUT, MAXIMUM_TIMEOUT)
}

/// A helper struct that wraps the queue of outgoing messages with broadcast-aware tracking.
///
/// Tracks both the total number of queued messages (via a metric gauge) and the total number of
/// broadcast items (tx hashes, transactions, blocks) via a shared atomic counter. The atomic
/// counter is shared with [`ActiveSessionHandle`](super::handle::ActiveSessionHandle) so the
/// [`SessionManager`](super::SessionManager) can apply size-based backpressure.
pub(crate) struct QueuedOutgoingMessages<N: NetworkPrimitives> {
    messages: VecDeque<OutgoingMessage<N>>,
    /// Number of queued response messages, tracked separately so the session can apply
    /// backpressure on incoming requests without scanning the whole queue.
    queued_responses: usize,
    count: Gauge,
    /// Shared counter of buffered broadcast items for size-based backpressure.
    broadcast_items: BroadcastItemCounter,
}

impl<N: NetworkPrimitives> QueuedOutgoingMessages<N> {
    pub(crate) const fn new(metric: Gauge, broadcast_items: BroadcastItemCounter) -> Self {
        Self { messages: VecDeque::new(), queued_responses: 0, count: metric, broadcast_items }
    }

    /// Returns the number of queued response messages.
    pub(crate) const fn response_count(&self) -> usize {
        self.queued_responses
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    pub(crate) fn push_back(&mut self, message: OutgoingMessage<N>) {
        self.queued_responses += message.is_response() as usize;
        self.messages.push_back(message);
        self.count.increment(1);
    }

    pub(crate) fn pop_front(&mut self) -> Option<OutgoingMessage<N>> {
        self.messages.pop_front().inspect(|msg| {
            self.count.decrement(1);
            self.queued_responses -= msg.is_response() as usize;
            let items = msg.broadcast_item_count();
            if items > 0 {
                self.broadcast_items.sub(items);
            }
        })
    }

    /// Pushes a pooled transaction hash announcement, merging into the last queued message if
    /// it is the same variant (eth66, eth68, or eth72) and has a compatible cell mask.
    pub(crate) fn push_pooled_hashes(&mut self, msg: NewPooledTransactionHashes) {
        let msg = if let Some(last) = self.messages.back_mut() {
            match last.try_merge_hashes(msg) {
                None => return,
                Some(msg) => msg,
            }
        } else {
            msg
        };
        self.messages.push_back(EthMessage::from(msg).into());
        self.count.increment(1);
    }

    /// Shrinks the queue's capacity back to its steady-state size once it is drained, if it grew
    /// well beyond it. The threshold avoids a shrink/regrow reallocation cycle on every poll
    /// under regular bursty traffic.
    pub(crate) fn shrink_to_fit(&mut self) {
        if self.messages.is_empty() && self.messages.capacity() > SHRINK_CAPACITY_THRESHOLD {
            self.messages.shrink_to(MAX_QUEUED_OUTGOING_RESPONSES);
        }
    }
}

impl<N: NetworkPrimitives> Drop for QueuedOutgoingMessages<N> {
    fn drop(&mut self) {
        // Ensure gauge is decremented for any remaining items to avoid metric leak on teardown.
        let remaining = self.messages.len();
        if remaining > 0 {
            self.count.decrement(remaining as f64);
        }
    }
}

/// Computes the hashes of received transactions, which cache them on first use.
///
/// One transactions manager task handles the transactions of all sessions, so the hashes are
/// computed on the session tasks. The manager computes those of the transactions beyond the first
/// `max_size` bytes in memory.
fn hash_transactions<T: SignedTransaction>(transactions: &[T], max_size: usize) {
    let mut size = 0;
    for tx in transactions {
        size += tx.size();
        if size > max_size {
            break
        }
        let _ = tx.tx_hash();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        error::SessionError,
        session::{
            conn::EthPeerConnection, handle::PendingSessionEvent, start_pending_incoming_session,
            SessionMessageConfig,
        },
    };
    use alloy_consensus::{Signed, TxLegacy};
    use alloy_eips::{
        eip2124::ForkFilter,
        eip7594::{Cell, MAX_BLOBS_PER_TX_FUSAKA},
    };
    use alloy_primitives::{Signature, B128, B256};
    use futures::task::noop_waker;
    use reth_chainspec::MAINNET;
    use reth_ecies::stream::ECIESStream;
    use reth_eth_wire::{
        handshake::EthHandshake, protocol::Protocol, BlockBodies, BlockHeaders,
        EthNetworkPrimitives, EthStream, GetBlockAccessLists, GetBlockBodies,
        HelloMessageWithProtocols, P2PStream, StatusBuilder, UnauthedEthStream, UnauthedP2PStream,
        UnifiedStatus,
    };
    use reth_eth_wire_types::{
        snap::{
            AccountRangeMessage, BlockAccessListsMessage, GetAccountRangeMessage,
            GetBlockAccessListsMessage,
        },
        BlockAccessLists, BlockHashNumber, BlockRangeUpdate, CellMasks, Cells, EthMessageID,
        GetCells, NewBlockHashes, NewPooledTransactionHashes72,
    };
    use reth_ethereum_forks::EthereumHardfork;
    use reth_ethereum_primitives::TransactionSigned;
    use reth_network_p2p::error::RequestResult;
    use reth_network_peers::pk2id;
    use reth_network_types::{session::config::PROTOCOL_BREACH_REQUEST_TIMEOUT, BackoffKind};
    use secp256k1::SecretKey;
    use std::future::poll_fn;
    use tokio::{
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };

    /// Returns a testing `HelloMessage` and new secretkey
    fn eth_hello(server_key: &SecretKey) -> HelloMessageWithProtocols {
        HelloMessageWithProtocols::builder(pk2id(&server_key.public_key())).build()
    }

    struct SessionBuilder<N: NetworkPrimitives = EthNetworkPrimitives> {
        _remote_capabilities: Arc<Capabilities>,
        active_session_tx: mpsc::Sender<ActiveSessionMessage<N>>,
        active_session_rx: ReceiverStream<ActiveSessionMessage<N>>,
        to_sessions: Vec<mpsc::Sender<SessionCommand<N>>>,
        secret_key: SecretKey,
        local_peer_id: PeerId,
        hello: HelloMessageWithProtocols,
        status: UnifiedStatus,
        fork_filter: ForkFilter,
        next_id: usize,
    }

    impl<N: NetworkPrimitives> SessionBuilder<N> {
        fn next_id(&mut self) -> SessionId {
            let id = self.next_id;
            self.next_id += 1;
            SessionId(id)
        }

        /// Connects a new Eth stream and executes the given closure with that established stream
        fn with_client_stream<F, O>(
            &self,
            local_addr: SocketAddr,
            f: F,
        ) -> Pin<Box<dyn Future<Output = ()> + Send>>
        where
            F: FnOnce(EthStream<P2PStream<ECIESStream<TcpStream>>, N>) -> O + Send + 'static,
            O: Future<Output = ()> + Send + Sync,
        {
            let mut status = self.status;
            let fork_filter = self.fork_filter.clone();
            let local_peer_id = self.local_peer_id;
            let mut hello = self.hello.clone();
            let key = SecretKey::new(&mut rand::rng());
            hello.id = pk2id(&key.public_key());
            Box::pin(async move {
                let outgoing = TcpStream::connect(local_addr).await.unwrap();
                let sink = ECIESStream::connect(outgoing, key, local_peer_id).await.unwrap();

                let (p2p_stream, _) = UnauthedP2PStream::new(sink).handshake(hello).await.unwrap();

                let eth_version = p2p_stream.shared_capabilities().eth_version().unwrap();
                status.set_eth_version(eth_version);

                let (client_stream, _) = UnauthedEthStream::new(p2p_stream)
                    .handshake(status, fork_filter)
                    .await
                    .unwrap();
                f(client_stream).await
            })
        }

        async fn connect_incoming(&mut self, stream: TcpStream) -> ActiveSession<N> {
            let remote_addr = stream.local_addr().unwrap();
            let session_id = self.next_id();
            let (_disconnect_tx, disconnect_rx) = oneshot::channel();
            let (pending_sessions_tx, pending_sessions_rx) = mpsc::channel(1);

            reth_concurrency::_async::task::spawn(start_pending_incoming_session(
                Arc::new(EthHandshake::default()),
                SessionMessageConfig::default(),
                disconnect_rx,
                session_id,
                stream,
                pending_sessions_tx,
                remote_addr,
                self.secret_key,
                self.hello.clone(),
                self.status,
                self.fork_filter.clone(),
                Default::default(),
            ));

            let mut stream = ReceiverStream::new(pending_sessions_rx);

            match stream.next().await.unwrap() {
                PendingSessionEvent::Established {
                    session_id,
                    remote_addr,
                    peer_id,
                    capabilities,
                    conn,
                    ..
                } => {
                    let (_to_session_tx, messages_rx) = mpsc::channel(10);
                    let (commands_to_session, commands_rx) = mpsc::channel(10);
                    let (_unbounded_tx, unbounded_rx) = mpsc::unbounded_channel();
                    let poll_sender = PollSender::new(self.active_session_tx.clone());

                    self.to_sessions.push(commands_to_session);

                    ActiveSession {
                        next_id: 0,
                        remote_peer_id: peer_id,
                        remote_addr,
                        remote_capabilities: Arc::clone(&capabilities),
                        session_id,
                        commands_rx: ReceiverStream::new(commands_rx),
                        unbounded_rx,
                        unbounded_broadcast_msgs: Counter::noop(),
                        to_session_manager: MeteredPollSender::new(
                            poll_sender,
                            "network_active_session",
                        ),
                        pending_message_to_session: None,
                        internal_request_rx: ReceiverStream::new(messages_rx).fuse(),
                        inflight_requests: Default::default(),
                        conn,
                        queued_outgoing: QueuedOutgoingMessages::new(
                            Gauge::noop(),
                            BroadcastItemCounter::new(),
                        ),
                        received_requests_from_remote: Default::default(),
                        internal_request_timeout_interval: request_timeout_interval(
                            INITIAL_REQUEST_TIMEOUT,
                        ),
                        internal_request_timeout: Arc::new(AtomicU64::new(
                            INITIAL_REQUEST_TIMEOUT.as_millis() as u64,
                        )),
                        protocol_breach_request_timeout: PROTOCOL_BREACH_REQUEST_TIMEOUT,
                        terminate_message: None,
                        range_info: None,
                        local_range_info: BlockRangeInfo::new(
                            0,
                            1000,
                            alloy_primitives::B256::ZERO,
                        ),
                        range_update_interval: None,
                        last_sent_latest_block: None,
                        disconnect_deadline: None,
                        breach: None,
                        hash_broadcasts: true,
                    }
                }
                ev => {
                    panic!("unexpected message {ev:?}")
                }
            }
        }

        async fn connect_idle_peer(&mut self) -> (ActiveSession<N>, EthPeerConnection<N>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (client_tx, client_rx) = oneshot::channel();
            let addr = listener.local_addr().unwrap();
            reth_concurrency::_async::spawn(self.with_client_stream(addr, async move |peer| {
                let _ = client_tx.send(peer);
            }));
            let (incoming, _) = listener.accept().await.unwrap();
            (self.connect_incoming(incoming).await, client_rx.await.unwrap())
        }
    }

    impl Default for SessionBuilder {
        fn default() -> Self {
            let (active_session_tx, active_session_rx) = mpsc::channel(100);

            let (secret_key, pk) = secp256k1::generate_keypair(&mut rand::rng());
            let local_peer_id = pk2id(&pk);

            Self {
                next_id: 0,
                _remote_capabilities: Arc::new(Capabilities::from(vec![])),
                active_session_tx,
                active_session_rx: ReceiverStream::new(active_session_rx),
                to_sessions: vec![],
                hello: eth_hello(&secret_key),
                secret_key,
                local_peer_id,
                status: StatusBuilder::default().build(),
                fork_filter: MAINNET
                    .hardfork_fork_filter(EthereumHardfork::Frontier)
                    .expect("The Frontier fork filter should exist on mainnet"),
            }
        }
    }

    /// Returns a [`SessionBuilder`] whose hello also advertises `snap/2`, so the negotiated
    /// session ends up on an [`EthSnapStream`](reth_eth_wire::EthSnapStream) connection instead
    /// of a plain `eth`-only one.
    fn snap_session_builder() -> SessionBuilder {
        let mut builder = SessionBuilder::default();
        builder.hello.try_add_protocol(Protocol::snap_2()).unwrap();
        builder
    }

    /// Dispatches a `snap/2` request via [`ActiveSession::on_internal_peer_request`] and returns
    /// the session-assigned request id plus the caller's response receiver.
    fn dispatch_snap_request(
        session: &mut ActiveSession<EthNetworkPrimitives>,
        caller_request_id: u64,
    ) -> (u64, oneshot::Receiver<RequestResult<SnapResponse>>) {
        let (response, rx) = oneshot::channel();
        let request = SnapProtocolMessage::GetBlockAccessLists(GetBlockAccessListsMessage {
            request_id: caller_request_id,
            block_hashes: Vec::new(),
            response_bytes: 0,
        });
        let deadline = session.request_deadline();
        session.on_internal_peer_request(PeerRequest::GetSnap { request, response }, deadline);
        let id = *session.inflight_requests.keys().next().expect("snap request tracked");
        (id, rx)
    }

    /// Dispatches an `eth` `GetBlockBodies` request via
    /// [`ActiveSession::on_internal_peer_request`] and returns the session-assigned request id plus
    /// the caller's response receiver.
    fn dispatch_block_bodies_request(
        session: &mut ActiveSession<EthNetworkPrimitives>,
    ) -> (u64, oneshot::Receiver<RequestResult<BlockBodies>>) {
        let (response, rx) = oneshot::channel();
        let deadline = session.request_deadline();
        session.on_internal_peer_request(
            PeerRequest::GetBlockBodies { request: GetBlockBodies(Vec::new()), response },
            deadline,
        );
        let id = *session.inflight_requests.keys().next().expect("eth request tracked");
        (id, rx)
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_disconnect() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let expected_disconnect = DisconnectReason::UselessPeer;

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            let msg = client_stream.next().await.unwrap().unwrap_err();
            assert_eq!(msg.as_disconnected().unwrap(), expected_disconnect);
        });

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let mut session = builder.connect_incoming(incoming).await;

            session.start_disconnect(expected_disconnect).unwrap();
            session.await
        });

        fut.await;
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_invalid_message_disconnects_with_protocol_breach() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            client_stream
                .start_send_raw(RawCapabilityMessage::eth(
                    EthMessageID::PooledTransactions,
                    vec![0xc0].into(),
                ))
                .unwrap();
            client_stream.flush().await.unwrap();

            let msg = client_stream.next().await.unwrap().unwrap_err();
            assert_eq!(msg.as_disconnected(), Some(DisconnectReason::ProtocolBreach));
        });

        let (tx, rx) = oneshot::channel();

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let session = builder.connect_incoming(incoming).await;
            session.await;
            // The breach is reported as an error, so the manager applies its peer policy.
            assert!(matches!(
                builder.active_session_rx.next().await,
                Some(ActiveSessionMessage::BadMessage { .. })
            ));
            assert!(matches!(
                builder.active_session_rx.next().await,
                Some(ActiveSessionMessage::ClosedOnConnectionError {
                    error: EthStreamError::InvalidMessage(_),
                    ..
                })
            ));

            tx.send(()).unwrap();
        });

        fut.await;
        rx.await.unwrap();
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_unknown_subprotocol_message_closes_on_fatal_error() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            // No shared capability covers this id.
            client_stream
                .start_send_raw(RawCapabilityMessage { id: 0x7f, payload: vec![0xc0].into() })
                .unwrap();
            client_stream.flush().await.unwrap();

            let msg = client_stream.next().await.unwrap().unwrap_err();
            assert_eq!(msg.as_disconnected(), Some(DisconnectReason::ProtocolBreach));
        });

        let (tx, rx) = oneshot::channel();

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let session = builder.connect_incoming(incoming).await;
            session.await;
            assert!(matches!(
                builder.active_session_rx.next().await,
                Some(ActiveSessionMessage::BadMessage { .. })
            ));
            let Some(ActiveSessionMessage::ClosedOnConnectionError { error, .. }) =
                builder.active_session_rx.next().await
            else {
                panic!("expected an error close")
            };
            assert!(matches!(
                error,
                EthStreamError::P2PStreamError(P2PStreamError::UnknownSubprotocolMessageId(_))
            ));
            assert!(error.is_fatal_protocol_error());

            tx.send(()).unwrap();
        });

        fut.await;
        rx.await.unwrap();
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_unsolicited_response_disconnects_with_protocol_breach() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            assert_eq!(client_stream.version(), EthVersion::Eth71);
            client_stream
                .send(EthMessage::BlockAccessLists(RequestPair {
                    request_id: 7,
                    message: BlockAccessLists(vec![None; 1024]),
                }))
                .await
                .unwrap();

            let msg = client_stream.next().await.unwrap().unwrap_err();
            assert_eq!(msg.as_disconnected(), Some(DisconnectReason::ProtocolBreach));
        });

        let (tx, rx) = oneshot::channel();

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let session = builder.connect_incoming(incoming).await;
            session.await;
            // The breach is reported as an error, so the manager applies its peer policy.
            assert!(matches!(
                builder.active_session_rx.next().await,
                Some(ActiveSessionMessage::BadMessage { .. })
            ));
            assert!(matches!(
                builder.active_session_rx.next().await,
                Some(ActiveSessionMessage::ClosedOnConnectionError {
                    error: EthStreamError::UnsolicitedResponse { .. },
                    ..
                })
            ));

            tx.send(()).unwrap();
        });

        fut.await;
        rx.await.unwrap();
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_invalid_block_range_disconnects_with_protocol_breach() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            client_stream
                .send(EthMessage::BlockRangeUpdate(BlockRangeUpdate {
                    earliest: 10,
                    latest: 5,
                    latest_hash: B256::repeat_byte(1),
                }))
                .await
                .unwrap();

            let msg = client_stream.next().await.unwrap().unwrap_err();
            assert_eq!(msg.as_disconnected(), Some(DisconnectReason::ProtocolBreach));
        });

        let (tx, rx) = oneshot::channel();

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let session = builder.connect_incoming(incoming).await;
            session.await;
            assert!(matches!(
                builder.active_session_rx.next().await,
                Some(ActiveSessionMessage::BadMessage { .. })
            ));
            assert!(matches!(
                builder.active_session_rx.next().await,
                Some(ActiveSessionMessage::ClosedOnConnectionError {
                    error: EthStreamError::InvalidMessage(_),
                    ..
                })
            ));

            tx.send(()).unwrap();
        });

        fut.await;
        rx.await.unwrap();
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn handle_dropped_stream() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            drop(client_stream);
            time::sleep(Duration::from_secs(1)).await
        });

        let (tx, rx) = oneshot::channel();

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let session = builder.connect_incoming(incoming).await;
            session.await;

            tx.send(()).unwrap();
        });

        reth_concurrency::_async::task::spawn(fut);

        rx.await.unwrap();
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_send_many_messages() {
        reth_tracing::init_test_tracing();
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let num_messages = 100;

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            for _ in 0..num_messages {
                client_stream
                    .send(EthMessage::NewPooledTransactionHashes66(Vec::new().into()))
                    .await
                    .unwrap();
            }
        });

        let (tx, rx) = oneshot::channel();

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let session = builder.connect_incoming(incoming).await;
            session.await;

            tx.send(()).unwrap();
        });

        reth_concurrency::_async::task::spawn(fut);

        rx.await.unwrap();
    }

    #[reth_concurrency::test]
    async fn test_request_timeout() {
        reth_tracing::init_test_tracing();

        let mut builder = SessionBuilder::default();
        let (mut session, _peer) = builder.connect_idle_peer().await;
        time::pause();

        let drop_timeout = INITIAL_REQUEST_TIMEOUT * 2;
        session.protocol_breach_request_timeout = drop_timeout;

        // The second request expires halfway between the original interval ticks.
        let gap = INITIAL_REQUEST_TIMEOUT / 2;
        let deadline = session.request_deadline();
        let (_, first) = dispatch_block_bodies_request(&mut session);
        assert!(futures::poll!(&mut session).is_pending());
        time::advance(gap).await;
        let (tx, requests) = mpsc::channel(1);
        session.internal_request_rx = ReceiverStream::new(requests).fuse();
        let (response, second) = oneshot::channel();
        tx.try_send(PeerRequest::GetBlockBodies { request: GetBlockBodies(Vec::new()), response })
            .unwrap();

        for (mut rx, due) in [(first, deadline), (second, deadline + gap)] {
            let response = poll_fn(|cx| {
                assert!(Pin::new(&mut session).poll(cx).is_pending());
                Pin::new(&mut rx).poll(cx)
            });
            let result = time::timeout_at(due + Duration::from_secs(1), response).await.unwrap();
            assert_eq!(result.unwrap().unwrap_err(), RequestError::Timeout);
            assert!(Instant::now() >= due);
        }

        // Cross the breach threshold before the next regular tick. An RTT sample capped at
        // the same maximum must still trigger an immediate check of the timed-out requests.
        time::advance(gap + Duration::from_secs(1)).await;
        let now = Instant::now();
        session.update_request_timeout(now - INITIAL_REQUEST_TIMEOUT, now);
        time::advance(Duration::from_millis(10)).await;
        assert!(futures::poll!(&mut session).is_pending());
        reth_concurrency::_async::spawn(session);
        let msg =
            time::timeout(Duration::from_secs(1), builder.active_session_rx.next()).await.unwrap();
        assert!(matches!(msg, Some(ActiveSessionMessage::ProtocolBreach { .. })));
    }

    #[reth_concurrency::test]
    async fn request_timeout_interval_keeps_period_after_reset() {
        time::pause();
        let mut interval = request_timeout_interval(INITIAL_REQUEST_TIMEOUT);
        let start = interval.tick().await;
        let deadline = start + INITIAL_REQUEST_TIMEOUT / 2;
        interval.reset_at(deadline);
        assert_eq!(interval.tick().await, deadline);
        assert_eq!(interval.period(), INITIAL_REQUEST_TIMEOUT);
        assert_eq!(interval.tick().await, deadline + INITIAL_REQUEST_TIMEOUT);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn protocol_breach_still_times_out_all_expired_requests() {
        let mut builder = SessionBuilder::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            reth_concurrency::_async::time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        let request_timeout = Duration::from_millis(50);
        let drop_timeout = Duration::from_millis(200);
        session.protocol_breach_request_timeout = drop_timeout;
        let mut receivers = Vec::new();
        for _ in 0..16 {
            let (tx, rx) = oneshot::channel();
            let req = PeerRequest::GetBlockBodies { request: GetBlockBodies(vec![]), response: tx };
            session.on_internal_peer_request(req, Instant::now() + request_timeout);
            receivers.push(rx);
        }

        // Turn the request scanned first into one that timed out long ago and missed the
        // protocol breach timeout, so the breach is found before any other expired request.
        let first = *session.inflight_requests.keys().next().unwrap();
        let stale = session.inflight_requests.get_mut(&first).unwrap();
        stale.timeout();
        stale.timestamp = Instant::now() - drop_timeout * 2;
        stale.deadline = stale.timestamp + request_timeout;

        assert!(session.check_timed_out_requests(Instant::now() + request_timeout * 2));
        for mut rx in receivers {
            assert_eq!(rx.try_recv().unwrap().unwrap_err(), RequestError::Timeout);
        }
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn protocol_breach_keeps_pending_message_to_session() {
        let mut builder = SessionBuilder::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let (sent_tx, sent_rx) = oneshot::channel();
        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            for _ in 1..RECEIVE_MESSAGE_BUDGET {
                client_stream
                    .send(EthMessage::NewPooledTransactionHashes68(Default::default()))
                    .await
                    .unwrap();
            }
            sent_tx.send(()).unwrap();
            reth_concurrency::_async::time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        // Reserve a manager slot, as if the manager freed one mid-poll, and leave room for all but
        // the last broadcast: the receive budget runs out with that one pending.
        poll_fn(|cx| session.to_session_manager.poll_reserve(cx)).await.unwrap();
        while builder
            .active_session_tx
            .try_send(ActiveSessionMessage::ProtocolBreach { peer_id: PeerId::random() })
            .is_ok()
        {}
        for _ in 2..RECEIVE_MESSAGE_BUDGET {
            builder.active_session_rx.next().await.unwrap();
        }

        let drop_timeout = Duration::from_millis(200);
        session.protocol_breach_request_timeout = drop_timeout;
        let (tx, _rx) = oneshot::channel();
        let req = PeerRequest::GetBlockBodies { request: GetBlockBodies(vec![]), response: tx };
        session.on_internal_peer_request(req, Instant::now());
        let stale = session.inflight_requests.values_mut().next().unwrap();
        stale.timeout();
        stale.timestamp = Instant::now() - drop_timeout * 2;

        sent_rx.await.unwrap();
        reth_concurrency::_async::time::sleep(Duration::from_millis(100)).await;
        assert!(poll_fn(|cx| Poll::Ready(Pin::new(&mut session).poll(cx))).await.is_pending());

        assert!(matches!(
            session.pending_message_to_session,
            Some(ActiveSessionMessage::ValidMessage {
                message: PeerMessage::PooledTransactions(_),
                ..
            })
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_request_is_assigned_unique_id_and_response_correlated() {
        let mut builder = snap_session_builder();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        // The session assigns its own request id (not the caller's sentinel) and tracks it.
        let (id, rx) = dispatch_snap_request(&mut session, u64::MAX);
        assert_ne!(id, u64::MAX, "session must assign its own request id");

        // A response carrying that id is correlated back to the caller's future.
        let outcome = session.on_incoming_snap_message(SnapProtocolMessage::BlockAccessLists(
            BlockAccessListsMessage {
                request_id: id,
                block_access_lists: BlockAccessLists(Vec::new()),
            },
        ));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert!(!session.inflight_requests.contains_key(&id));

        // The delivered response carries the caller's original id again, not the session's.
        let response = rx.await.unwrap().unwrap();
        assert!(matches!(
            response,
            SnapResponse::BlockAccessLists(m) if m.request_id == u64::MAX
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn wrong_type_snap_response_is_rejected() {
        let mut builder = snap_session_builder();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        let (id, rx) = dispatch_snap_request(&mut session, 0);

        // Answering a GetBlockAccessLists with an AccountRange under the same id is a bad message.
        let outcome = session.on_incoming_snap_message(SnapProtocolMessage::AccountRange(
            AccountRangeMessage { request_id: id, accounts: Vec::new(), proof: Vec::new() },
        ));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert!(!session.inflight_requests.contains_key(&id));
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::BadResponse);
        assert!(matches!(
            builder.active_session_rx.next().await,
            Some(ActiveSessionMessage::BadMessage { .. })
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn late_snap_response_is_consumed_without_penalty() {
        let mut builder = snap_session_builder();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        session.internal_request_timeout.store(1, Ordering::Relaxed);
        let (id, rx) = dispatch_snap_request(&mut session, 0);
        time::sleep(Duration::from_millis(20)).await;
        assert!(!session.check_timed_out_requests(Instant::now()));
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::Timeout);

        // A response arriving after the timeout clears the entry without a bad-message report.
        let outcome = session.on_incoming_snap_message(SnapProtocolMessage::BlockAccessLists(
            BlockAccessListsMessage {
                request_id: id,
                block_access_lists: BlockAccessLists(Vec::new()),
            },
        ));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert!(!session.inflight_requests.contains_key(&id));
        assert!(futures::FutureExt::now_or_never(builder.active_session_rx.next())
            .flatten()
            .is_none());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn unknown_snap_response_is_penalized() {
        let mut builder = snap_session_builder();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        // A response for a request we never sent is dropped and reported as a bad message.
        let outcome = session.on_incoming_snap_message(SnapProtocolMessage::BlockAccessLists(
            BlockAccessListsMessage {
                request_id: 999,
                block_access_lists: BlockAccessLists(Vec::new()),
            },
        ));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert!(session.inflight_requests.is_empty());
        assert!(session.queued_outgoing.pop_front().is_none());
        assert!(matches!(
            builder.active_session_rx.next().await,
            Some(ActiveSessionMessage::BadMessage { .. })
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn wrong_type_eth_response_is_penalized() {
        let mut builder = SessionBuilder::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        let (id, rx) = dispatch_block_bodies_request(&mut session);

        // The peer knows this id because we sent it. Answering the GetBlockBodies with BlockHeaders
        // cancels our request, so it must cost the peer reputation, otherwise the peer can kill
        // every request we make for free.
        let outcome = session.on_incoming_message(EthMessage::BlockHeaders(RequestPair {
            request_id: id,
            message: BlockHeaders(Vec::new()),
        }));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert!(!session.inflight_requests.contains_key(&id));
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::BadResponse);
        assert!(matches!(
            futures::FutureExt::now_or_never(builder.active_session_rx.next()).flatten(),
            Some(ActiveSessionMessage::BadMessage { .. })
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn matching_eth_response_is_not_penalized() {
        let mut builder = SessionBuilder::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        let (id, rx) = dispatch_block_bodies_request(&mut session);

        let outcome = session.on_incoming_message(EthMessage::BlockBodies(RequestPair {
            request_id: id,
            message: BlockBodies(Vec::new()),
        }));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert!(!session.inflight_requests.contains_key(&id));
        assert!(rx.await.unwrap().is_ok());
        assert!(futures::FutureExt::now_or_never(builder.active_session_rx.next())
            .flatten()
            .is_none());
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_response_to_eth_request_is_penalized() {
        let mut builder = snap_session_builder();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        // `eth` and `snap/2` requests share one id space, so a snap response can land on a pending
        // eth request. It cancels that request just the same and is penalized the same way.
        let (id, rx) = dispatch_block_bodies_request(&mut session);

        let outcome = session.on_incoming_snap_message(SnapProtocolMessage::AccountRange(
            AccountRangeMessage { request_id: id, accounts: Vec::new(), proof: Vec::new() },
        ));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert!(!session.inflight_requests.contains_key(&id));
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::BadResponse);
        assert!(matches!(
            futures::FutureExt::now_or_never(builder.active_session_rx.next()).flatten(),
            Some(ActiveSessionMessage::BadMessage { .. })
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn invalid_local_cells_requests_do_not_affect_session() {
        time::timeout(Duration::from_secs(15), async {
            let mut builder = SessionBuilder::default();
            builder.hello = HelloMessageWithProtocols::builder(builder.local_peer_id)
                .protocols(vec![EthVersion::Eth73.into()])
                .build();
            builder.status.set_eth_version(EthVersion::Eth73);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let valid = GetCells::from_masks(
                vec![B256::ZERO, B256::repeat_byte(1)],
                vec![B128::repeat_byte(1), B128::repeat_byte(2)],
            )
            .unwrap();
            let expected = valid.clone();
            let reply = Cells {
                cell_mask: CellMasks::Indexed { masks: vec![], mask_ids: Default::default() },
                ..Default::default()
            };
            let client_reply = reply.clone();
            let client = reth_concurrency::_async::spawn(builder.with_client_stream(
                listener.local_addr().unwrap(),
                async move |mut stream| {
                    let EthMessage::GetCells(request) = stream.next().await.unwrap().unwrap()
                    else {
                        panic!("expected the valid cell request")
                    };
                    assert_eq!(request.message, expected);
                    stream
                        .send(EthMessage::Cells(RequestPair {
                            request_id: request.request_id,
                            message: client_reply,
                        }))
                        .await
                        .unwrap();
                },
            ));
            let (incoming, _) = listener.accept().await.unwrap();
            let mut session = builder.connect_incoming(incoming).await;
            assert_eq!(session.conn.version(), EthVersion::Eth73);
            let mut invalid = Vec::new();
            for ids in [vec![0], vec![0, 2], vec![1, 0], vec![0, 0]] {
                invalid.push(GetCells {
                    hashes: valid.hashes.clone(),
                    cell_mask: CellMasks::Indexed {
                        masks: vec![B128::repeat_byte(1), B128::repeat_byte(2)],
                        mask_ids: ids.into(),
                    },
                });
            }
            invalid
                .push(GetCells { hashes: vec![B256::ZERO; 2], cell_mask: valid.cell_mask.clone() });
            invalid.push(GetCells {
                hashes: valid.hashes.clone(),
                cell_mask: CellMasks::Indexed {
                    masks: vec![B128::ZERO; 2],
                    mask_ids: vec![0, 1].into(),
                },
            });
            invalid.push(GetCells {
                hashes: vec![],
                cell_mask: CellMasks::Indexed { masks: vec![], mask_ids: Default::default() },
            });
            invalid.push(GetCells {
                hashes: valid.hashes.clone(),
                cell_mask: CellMasks::Indexed {
                    masks: vec![B128::ZERO],
                    mask_ids: vec![0, 0].into(),
                },
            });
            for request in invalid {
                let (response, rx) = oneshot::channel();
                let deadline = session.request_deadline();
                session.on_internal_peer_request(
                    PeerRequest::GetCells { request, response },
                    deadline,
                );
                assert_eq!(rx.await.unwrap(), Err(RequestError::InvalidRequest));
                assert!(session.inflight_requests.is_empty());
                assert!(session.queued_outgoing.is_empty());
                assert_eq!(session.next_id, 0);
                assert!(!session.is_disconnecting());
            }
            assert!(futures::FutureExt::now_or_never(builder.active_session_rx.next()).is_none());
            let (response, rx) = oneshot::channel();
            let deadline = session.request_deadline();
            session.on_internal_peer_request(
                PeerRequest::GetCells { request: valid, response },
                deadline,
            );
            assert_eq!(session.next_id, 1);
            let session_task = reth_concurrency::_async::spawn(session);
            assert_eq!(rx.await.unwrap(), Ok(reply));
            client.await.unwrap();
            session_task.await.unwrap();
        })
        .await
        .expect("cell request rejection and subsequent round trip timed out");
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn eth72_shared_cells_response_enforces_blob_limit() {
        time::timeout(Duration::from_secs(15), async {
            let mut builder = SessionBuilder::default();
            builder.hello = HelloMessageWithProtocols::builder(builder.local_peer_id)
                .protocols(vec![EthVersion::Eth72.into()])
                .build();
            let (mut session, _peer) = builder.connect_idle_peer().await;
            assert_eq!(session.conn.version(), EthVersion::Eth72);

            let request = GetCells {
                hashes: vec![B256::repeat_byte(1)],
                cell_mask: CellMasks::Shared(B128::from(1u128.to_le_bytes())),
            };
            let limit = MAX_BLOBS_PER_TX_FUSAKA as usize;
            for (count, expected) in
                [(limit, Ok(limit)), (limit + 1, Err(RequestError::BadResponse))]
            {
                let (response, rx) = oneshot::channel();
                let deadline = session.request_deadline();
                session.on_internal_peer_request(
                    PeerRequest::GetCells { request: request.clone(), response },
                    deadline,
                );
                let request_id = *session.inflight_requests.keys().next().unwrap();
                let outcome = session.on_incoming_message(EthMessage::Cells(RequestPair {
                    request_id,
                    message: Cells {
                        hashes: request.hashes.clone(),
                        cells: vec![vec![Cell::ZERO; count]],
                        cell_mask: request.cell_mask.clone(),
                    },
                }));
                assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
                assert!(session.inflight_requests.is_empty());
                assert_eq!(rx.await.unwrap().map(|reply| reply.cells[0].len()), expected);

                let event = futures::FutureExt::now_or_never(builder.active_session_rx.next());
                if expected.is_ok() {
                    assert!(event.is_none());
                } else {
                    assert!(matches!(
                        event,
                        Some(Some(ActiveSessionMessage::BadMessage { peer_id }))
                            if peer_id == session.remote_peer_id
                    ));
                }
            }
        })
        .await
        .expect("eth/72 shared Cells response test timed out");
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn get_snap_request_rejected_without_negotiated_snap() {
        // A plain `eth`-only session: no `snap/2` was negotiated.
        let mut builder = SessionBuilder::default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;
        assert!(!session.conn.supports_snap());

        let (response, rx) = oneshot::channel();
        let request = SnapProtocolMessage::GetBlockAccessLists(GetBlockAccessListsMessage {
            request_id: 0,
            block_hashes: Vec::new(),
            response_bytes: 0,
        });
        let deadline = session.request_deadline();
        session.on_internal_peer_request(PeerRequest::GetSnap { request, response }, deadline);

        // Rejected immediately instead of being queued for a connection that can't send it.
        assert!(session.inflight_requests.is_empty());
        assert!(session.queued_outgoing.pop_front().is_none());
        assert_eq!(rx.await.unwrap().unwrap_err(), RequestError::UnsupportedCapability);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn inbound_snap_request_round_trips_to_a_response() {
        let mut builder = snap_session_builder();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let fut = builder.with_client_stream(local_addr, async move |client_stream| {
            let _client_stream = client_stream;
            time::sleep(Duration::from_secs(60)).await;
        });
        reth_concurrency::_async::task::spawn(fut);
        let (incoming, _) = listener.accept().await.unwrap();
        let mut session = builder.connect_incoming(incoming).await;

        // The peer sends an inbound GetAccountRange request.
        let outcome = session.on_incoming_snap_message(SnapProtocolMessage::GetAccountRange(
            GetAccountRangeMessage {
                request_id: 7,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::ZERO,
                response_bytes: 1024,
            },
        ));
        assert!(matches!(outcome, OnIncomingMessageOutcome::Ok));
        assert_eq!(session.received_requests_from_remote.len(), 1);

        // It's routed upward instead of being served inline.
        let Some(ActiveSessionMessage::ValidMessage {
            message: PeerMessage::EthRequest(PeerRequest::GetSnap { request, response }),
            ..
        }) = builder.active_session_rx.next().await
        else {
            panic!("expected an outbound GetSnap request")
        };
        assert!(matches!(request, SnapProtocolMessage::GetAccountRange(_)));

        // The handler answers with an empty-but-valid range.
        let _ = response.send(Ok(SnapResponse::AccountRange(AccountRangeMessage {
            request_id: 7,
            accounts: Vec::new(),
            proof: Vec::new(),
        })));

        // Drive the same conversion the session's main poll loop would.
        let mut req = session.received_requests_from_remote.pop().unwrap();
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        let Poll::Ready(resp) = req.rx.poll(&mut cx) else { panic!("response should be ready") };
        session.handle_outgoing_response(req.request_id, resp);

        // The reply goes out as a snap/2 message carrying the original request id, not an eth
        // message.
        let msg = session.queued_outgoing.pop_front().expect("response queued for send");
        assert!(matches!(
            msg,
            OutgoingMessage::Snap(SnapProtocolMessage::AccountRange(AccountRangeMessage {
                request_id: 7,
                ..
            }))
        ));
    }

    #[test]
    fn eth72_coalescing_preserves_cell_masks() {
        let masks =
            [None, Some(B128::repeat_byte(0xff)), Some(B128::from(1u128)), Some(B128::from(2u128))];
        for existing_mask in masks {
            for incoming_mask in masks {
                let announcement = |mask: Option<B128>, byte| NewPooledTransactionHashes72 {
                    types: vec![if mask.is_some() { 3 } else { 2 }],
                    sizes: vec![100],
                    hashes: vec![B256::repeat_byte(byte)],
                    cell_mask: mask,
                };
                let existing = announcement(existing_mask, 1);
                let incoming = announcement(incoming_mask, 2);
                let mut message: OutgoingMessage<EthNetworkPrimitives> =
                    EthMessage::NewPooledTransactionHashes72(existing.clone()).into();

                let remainder = message.try_merge_hashes(incoming.clone().into());

                let OutgoingMessage::Eth(EthMessage::NewPooledTransactionHashes72(merged)) =
                    message
                else {
                    panic!("expected eth72 announcement");
                };
                if existing_mask == incoming_mask {
                    assert!(remainder.is_none());
                    assert_eq!(merged.cell_mask, existing_mask);
                    assert_eq!(merged.hashes, vec![B256::repeat_byte(1), B256::repeat_byte(2)]);
                    assert_eq!(merged.types, [existing.types, incoming.types].concat());
                    assert_eq!(merged.sizes, vec![100, 100]);
                } else {
                    assert_eq!(remainder, Some(incoming.into()));
                    assert_eq!(merged, existing);
                }
            }
        }
    }

    #[test]
    fn eth72_pooled_hashes_count_broadcast_items() {
        let hashes =
            vec![alloy_primitives::B256::repeat_byte(1), alloy_primitives::B256::repeat_byte(2)];
        let msg: OutgoingMessage<EthNetworkPrimitives> =
            EthMessage::NewPooledTransactionHashes72(NewPooledTransactionHashes72 {
                types: vec![0; hashes.len()],
                sizes: vec![1; hashes.len()],
                hashes,
                cell_mask: None,
            })
            .into();

        assert_eq!(2, msg.broadcast_item_count());
    }

    #[reth_concurrency::test]
    fn test_reject_bal_request_for_eth70() {
        let (tx, _rx) = oneshot::channel();
        let request: PeerRequest<EthNetworkPrimitives> =
            PeerRequest::GetBlockAccessLists { request: GetBlockAccessLists(vec![]), response: tx };

        assert!(!ActiveSession::<EthNetworkPrimitives>::is_request_supported_for_version(
            &request,
            EthVersion::Eth70
        ));
        assert!(ActiveSession::<EthNetworkPrimitives>::is_request_supported_for_version(
            &request,
            EthVersion::Eth71
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_keep_alive() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            let _ = time::timeout(Duration::from_secs(1), client_stream.next()).await;
            client_stream.into_inner().disconnect(DisconnectReason::UselessPeer).await.unwrap();
        });

        let (tx, rx) = oneshot::channel();

        reth_concurrency::_async::task::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let session = builder.connect_incoming(incoming).await;
            session.await;

            tx.send(()).unwrap();
        });

        reth_concurrency::_async::task::spawn(fut);

        rx.await.unwrap();
    }

    // This tests that incoming messages are delivered when there's capacity.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_send_at_capacity() {
        let mut builder = SessionBuilder::default();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let fut = builder.with_client_stream(local_addr, async move |mut client_stream| {
            client_stream
                .send(EthMessage::NewPooledTransactionHashes68(Default::default()))
                .await
                .unwrap();
            let _ = time::timeout(Duration::from_secs(100), client_stream.next()).await;
        });
        reth_concurrency::_async::task::spawn(fut);

        let (incoming, _) = listener.accept().await.unwrap();
        let session = builder.connect_incoming(incoming).await;

        // fill the entire message buffer with an unrelated message
        let mut num_fill_messages = 0;
        loop {
            if builder
                .active_session_tx
                .try_send(ActiveSessionMessage::ProtocolBreach { peer_id: PeerId::random() })
                .is_err()
            {
                break
            }
            num_fill_messages += 1;
        }

        reth_concurrency::_async::task::spawn(async move {
            session.await;
        });

        time::sleep(Duration::from_millis(100)).await;

        for _ in 0..num_fill_messages {
            let message = builder.active_session_rx.next().await.unwrap();
            match message {
                ActiveSessionMessage::ProtocolBreach { .. } => {}
                ev => unreachable!("{ev:?}"),
            }
        }

        let message = builder.active_session_rx.next().await.unwrap();
        match message {
            ActiveSessionMessage::ValidMessage {
                message: PeerMessage::PooledTransactions(_),
                ..
            } => {}
            _ => unreachable!(),
        }
    }

    #[reth_concurrency::test]
    async fn keepalive_timeout_drives_disconnect_in_same_poll() {
        let mut builder = SessionBuilder::default();
        let (mut session, mut client_stream) = builder.connect_idle_peer().await;
        time::pause();

        let drive_session = poll_fn(|cx| {
            let result = Pin::new(&mut session).poll(cx);
            if result.is_pending() && session.is_disconnecting() {
                assert!(session.disconnect_deadline.is_some(), "missing disconnect deadline");
            }
            result
        });
        time::timeout(Duration::from_secs(120), drive_session)
            .await
            .expect("keepalive disconnect did not complete");
        assert!(session.is_disconnecting());

        let err = time::timeout(DISCONNECT_TIMEOUT, client_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(err.as_disconnected(), Some(DisconnectReason::PingTimeout));

        let ActiveSessionMessage::ClosedOnConnectionError { error, .. } =
            builder.active_session_rx.as_mut().try_recv().unwrap()
        else {
            panic!("expected an error close")
        };
        assert!(matches!(error, EthStreamError::P2PStreamError(P2PStreamError::PingTimeout)));
        assert_eq!(error.should_backoff(), Some(BackoffKind::Low));
    }

    // This tests that a disconnect completes even if the remote keeps the connection open but
    // stops reading, so the disconnect message can never be flushed.
    #[reth_concurrency::test]
    async fn test_disconnect_completes_when_remote_stops_reading() {
        let mut builder = SessionBuilder::default();
        let (mut session, _client_stream) = builder.connect_idle_peer().await;
        let commands = builder.to_sessions.pop().unwrap();

        // Queue large, incompressible broadcasts until the socket stops draining and messages
        // stay queued in the session.
        let mut stalled_rounds = 0;
        while stalled_rounds < 50 {
            let hashes = (0..4096)
                .map(|number| BlockHashNumber {
                    hash: B256::from(rand::random::<[u8; 32]>()),
                    number,
                })
                .collect();
            commands
                .try_send(SessionCommand::Message(PeerMessage::NewBlockHashes(NewBlockHashes(
                    hashes,
                ))))
                .unwrap();
            let _ = time::timeout(
                Duration::from_millis(1),
                poll_fn(|cx| Pin::new(&mut session).poll(cx)),
            )
            .await;
            if session.queued_outgoing.is_empty() {
                stalled_rounds = 0;
            } else {
                stalled_rounds += 1;
            }
        }

        // Pause the clock so the disconnect deadline elapses without waiting in real time.
        time::pause();
        commands.try_send(SessionCommand::Disconnect { reason: None }).unwrap();
        time::timeout(DISCONNECT_TIMEOUT * 2, poll_fn(|cx| Pin::new(&mut session).poll(cx)))
            .await
            .expect("session did not terminate after a disconnect command");

        let msg = futures::FutureExt::now_or_never(builder.active_session_rx.next()).flatten();
        assert!(
            matches!(msg, Some(ActiveSessionMessage::Disconnected { .. })),
            "expected a disconnected message, got {msg:?}"
        );
        assert!(futures::FutureExt::now_or_never(builder.active_session_rx.next()).is_none());
    }

    #[test]
    fn timeout_calculation_sanity_tests() {
        let rtt = Duration::from_secs(5);
        // timeout for an RTT of `rtt`
        let timeout = rtt * TIMEOUT_SCALING;

        // if rtt hasn't changed, timeout shouldn't change
        assert_eq!(calculate_new_timeout(timeout, rtt), timeout);

        // if rtt changed, the new timeout should change less than it
        assert!(calculate_new_timeout(timeout, rtt / 2) < timeout);
        assert!(calculate_new_timeout(timeout, rtt / 2) > timeout / 2);
        assert!(calculate_new_timeout(timeout, rtt * 2) > timeout);
        assert!(calculate_new_timeout(timeout, rtt * 2) < timeout * 2);
    }

    #[reth_concurrency::test]
    async fn broadcasts_are_hashed_up_to_the_size_limit() {
        let mut builder = SessionBuilder::default();
        let (mut session, _client_stream) = builder.connect_idle_peer().await;
        // `TransactionSigned::new_unhashed` computes the hash.
        let tx = TransactionSigned::Legacy(Signed::new_unhashed(
            TxLegacy { input: vec![0; MAX_HASHED_BROADCAST_SIZE / 2].into(), ..Default::default() },
            Signature::test_signature(),
        ));
        session.on_incoming_message(EthMessage::Transactions(vec![tx.clone(), tx].into()));

        let Some(ActiveSessionMessage::ValidMessage {
            message: PeerMessage::ReceivedTransaction(msg),
            ..
        }) = builder.active_session_rx.next().await
        else {
            panic!("expected a broadcast")
        };
        // Only the debug output shows a missing hash, all other accessors compute it.
        let hashed =
            msg.iter().map(|tx| !format!("{tx:?}").contains("<uninit>")).collect::<Vec<_>>();
        assert_eq!(hashed, [true, false]);
    }
}
