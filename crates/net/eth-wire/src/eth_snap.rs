//! A dedicated `eth` + `snap/2` stream.
//!
//! [`EthSnapStream`] carries `eth` as the primary protocol and `snap/2` (EIP-8189) as a typed
//! side-channel over a single `RLPx` connection. It owns the raw [`P2PStream`] directly and reuses
//! the transport-free [`EthStreamInner`] codec for `eth` framing, routing every frame by the
//! message-id range of its capability.
//!
//! Other subprotocols can be installed next to them through
//! [`RlpxProtocolMultiplexer::into_eth_snap_stream`]. Only their frames go through bounded queues,
//! `eth` and `snap/2` are always decoded in place.
//!
//! It is the only stream that serves `snap/2`: the satellite stream used for connections without
//! `snap/2` deliberately doesn't (see [`multiplex`](crate::multiplex)).

use crate::{
    capability::{SharedCapabilities, SharedCapability},
    errors::{EthStreamError, P2PStreamError},
    ethstream::list_exceeds_items,
    handshake::EthRlpxHandshake,
    message::EthBroadcastMessage,
    multiplex::{
        MultiplexInner, ProducerPoll, RlpxProtocolMultiplexer, MAX_INBOUND_MESSAGES_PER_POLL,
    },
    protocol::ProtocolIngressLimits,
    Capability, EthMessage, EthNetworkPrimitives, EthStreamInner, EthVersion, NetworkPrimitives,
    P2PStream, UnifiedStatus, HANDSHAKE_TIMEOUT,
};
use alloy_primitives::{
    bytes::{Bytes, BytesMut},
    B256,
};
use alloy_rlp::{Decodable, Header};
use futures::{Sink, SinkExt, Stream, StreamExt};
use reth_eth_wire_types::{
    snap::{SnapMessageId, SnapProtocolError, SnapProtocolMessage, SnapVersion},
    RawCapabilityMessage,
};
use reth_ethereum_forks::ForkFilter;
use std::{
    collections::BTreeMap,
    io,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll},
};

/// A dedicated stream that carries `eth` as the primary protocol and `snap/2` (EIP-8189) as a typed
/// side-channel on the same `RLPx` connection.
///
/// Both protocols are exposed through the [`Stream`]/[`Sink`] impls, which yield and accept
/// [`EthSnapMessage`] (an `eth` message or a `snap/2` message). A single poll surfaces whichever
/// protocol the next inbound frame belongs to, so the owner drives one stream rather than two.
#[derive(Debug)]
pub struct EthSnapStream<St, N: NetworkPrimitives = EthNetworkPrimitives> {
    /// The raw `RLPx` stream carrying all frames, and the protocols installed next to `eth` and
    /// `snap/2`.
    inner: MultiplexInner<St>,
    /// Transport-free `eth` codec, reused from [`EthStream`](crate::EthStream).
    eth: EthStreamInner<N>,
    /// Relative message-id offset of the `eth` capability in the combined message space.
    eth_offset: u8,
    /// Relative message-id offset of the `snap/2` capability in the combined message space. Ids at
    /// or above it are snap, rebased to snap-relative and validated by
    /// [`SnapProtocolMessage::decode_versioned`].
    snap_offset: u8,
    /// Responses the remote owes for `snap/2` requests sent on this stream, keyed by request id.
    ///
    /// Like the `eth` codec's pending requests, a snap response is only decoded if it answers one
    /// of these, and the entry is removed when it does, so the map is bounded by the snap requests
    /// the owner keeps in flight.
    pending_snap_responses: BTreeMap<u64, PendingSnapResponse>,
    /// Number of installed protocols polled since one of them was last handed a frame.
    protocol_polls_since_inbound: usize,
}

impl<St, N> EthSnapStream<St, N>
where
    St: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin + Send + Sync,
    N: NetworkPrimitives,
{
    /// Performs the `eth` status handshake over a connection that negotiated both `eth` and
    /// `snap/2`, returning the established [`EthSnapStream`] and the remote's status.
    ///
    /// The handshake runs directly on the underlying [`P2PStream`]; a `snap/2` message arriving
    /// before the status exchange completes is a protocol violation and surfaces as a handshake
    /// error.
    pub async fn handshake(
        mut conn: P2PStream<St>,
        status: UnifiedStatus,
        fork_filter: ForkFilter,
        handshake: Arc<dyn EthRlpxHandshake>,
        eth_max_message_size: usize,
    ) -> Result<(Self, UnifiedStatus), EthStreamError> {
        let snap = eth_snap_layout(conn.shared_capabilities())?;

        let their_status =
            handshake.handshake(&mut conn, status, fork_filter, HANDSHAKE_TIMEOUT).await?;
        let inner = RlpxProtocolMultiplexer::new(conn).inner;
        Ok((Self::new(inner, &snap, eth_max_message_size)?, their_status))
    }
}

impl<St, N: NetworkPrimitives> EthSnapStream<St, N> {
    // Creates the stream once the `eth` status handshake succeeded.
    pub(crate) fn new(
        mut inner: MultiplexInner<St>,
        snap: &SharedCapability,
        eth_max_message_size: usize,
    ) -> Result<Self, P2PStreamError> {
        let eth_version = inner.shared_capabilities().eth_version()?;
        let eth_offset = inner.shared_capabilities().eth()?.relative_message_id_offset();

        // Snap frames share the `eth` limit, which the `P2PStream` then checks from the snappy
        // header, before allocating and decompressing them. A zero limit still rejects every
        // non-empty payload, as frames always hold the id byte.
        inner.conn.set_protocol_ingress_limits(
            snap,
            ProtocolIngressLimits::new(eth_max_message_size.max(1)),
        );
        let eth = EthStreamInner::with_max_message_size(eth_version, eth_max_message_size);
        Ok(Self {
            inner,
            eth,
            eth_offset,
            snap_offset: snap.relative_message_id_offset(),
            pending_snap_responses: BTreeMap::new(),
            protocol_polls_since_inbound: 0,
        })
    }

    /// Returns the negotiated `eth` version.
    #[inline]
    pub const fn version(&self) -> EthVersion {
        self.eth.version()
    }

    /// Sets whether to reject block announcement messages before RLP decoding.
    #[inline]
    pub const fn set_reject_block_announcements(&mut self, reject: bool) {
        self.eth.set_reject_block_announcements(reject);
    }

    /// Returns a reference to the underlying [`P2PStream`].
    #[inline]
    pub const fn inner(&self) -> &P2PStream<St> {
        &self.inner.conn
    }

    /// Returns mutable access to the underlying [`P2PStream`].
    #[inline]
    pub const fn inner_mut(&mut self) -> &mut P2PStream<St> {
        &mut self.inner.conn
    }

    /// Consumes this type and returns the underlying [`P2PStream`].
    #[inline]
    pub fn into_inner(self) -> P2PStream<St> {
        self.inner.conn
    }

    /// Consumes the pending request a framed `snap/2` response answers, without decoding the
    /// response's lists.
    ///
    /// Like the `eth` codec, this rejects a response before decoding allocates per list entry if
    /// nobody asked for it, if it holds more entries than requested, or if its range proof holds
    /// more than [`MAX_RANGE_PROOF_NODES`] nodes. Messages that are not responses pass through.
    fn take_pending_snap_response(&mut self, bytes: &[u8]) -> Result<(), SnapProtocolError> {
        let Some((&id, mut buf)) = bytes.split_first() else { return Ok(()) };
        let Some(message_id) = [
            SnapMessageId::AccountRange,
            SnapMessageId::StorageRanges,
            SnapMessageId::ByteCodes,
            SnapMessageId::BlockAccessLists,
        ]
        .into_iter()
        .find(|response| *response as u8 == id) else {
            return Ok(())
        };

        // Every response is a list that starts with the request id.
        let mut payload = Header::decode_bytes(&mut buf, true)?;
        let request_id = u64::decode(&mut payload)?;

        let Some(pending) = self
            .pending_snap_responses
            .remove(&request_id)
            .filter(|pending| pending.message_id == message_id)
        else {
            return Err(SnapProtocolError::UnsolicitedResponse { message_id, request_id })
        };

        // The request sizes the list right after the request id; range responses follow it with
        // their proof.
        let max_items = if list_exceeds_items(&mut payload, pending.max_items)? {
            pending.max_items
        } else if matches!(message_id, SnapMessageId::AccountRange | SnapMessageId::StorageRanges) &&
            list_exceeds_items(&mut payload, MAX_RANGE_PROOF_NODES)?
        {
            MAX_RANGE_PROOF_NODES
        } else {
            return Ok(())
        };
        Err(SnapProtocolError::ResponseExceedsRequest { message_id, request_id, max_items })
    }
}

impl<St, N> EthSnapStream<St, N>
where
    St: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin,
    N: NetworkPrimitives,
{
    /// Queues an [`EthBroadcastMessage`] to be sent on the wire.
    pub fn start_send_broadcast(
        &mut self,
        item: EthBroadcastMessage<N>,
    ) -> Result<(), EthStreamError> {
        self.send_frame(item.encoded(), self.eth_offset)
    }

    /// Sends a raw capability message over the connection.
    ///
    /// Raw messages are not recorded as requests, so the response to an `eth` or `snap/2` request
    /// sent this way is rejected as unsolicited. Send requests as [`EthSnapMessage`]s instead.
    pub fn start_send_raw(&mut self, msg: RawCapabilityMessage) -> Result<(), EthStreamError> {
        self.send_frame(msg.encoded(), self.eth_offset)
    }

    // Hands an `eth` or `snap/2` message to the connection, rebased to its capability's offset.
    fn send_frame(&mut self, bytes: Bytes, offset: u8) -> Result<(), EthStreamError> {
        self.inner.conn.start_send_unpin(mask_id(bytes, offset)?).map_err(Into::into)
    }

    // Returns the next `eth` or `snap/2` frame, and hands the others to the installed protocols.
    fn poll_frame(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<BytesMut, P2PStreamError>>> {
        for _ in 0..MAX_INBOUND_MESSAGES_PER_POLL {
            if !self.inner.protocols.is_empty() && !ready!(self.poll_protocols(cx))? {
                return Poll::Ready(None)
            }
            let Some(frame) = ready!(self.inner.conn.poll_next_unpin(cx)).transpose()? else {
                return Poll::Ready(None)
            };
            let Some(cap) = frame
                .first()
                .and_then(|id| self.inner.shared_capabilities().find_by_relative_offset(*id))
                .filter(|cap| {
                    ![self.eth_offset, self.snap_offset].contains(&cap.relative_message_id_offset())
                })
            else {
                return Poll::Ready(Some(Ok(frame)))
            };
            self.inner.delegate_message(cap, frame)?;
            self.protocol_polls_since_inbound = 0;
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }

    // Lets the installed protocols consume their queues and sends what they produced.
    //
    // Returns `Pending` if ingress must pause, and `Ready(false)` if a protocol closed.
    fn poll_protocols(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, P2PStreamError>> {
        let producers = self.poll_producers(cx)?;
        if producers == ProducerPoll::Closed {
            return Poll::Ready(Ok(false))
        }

        let sent = self.inner.poll_send_buffered(cx)?;
        if let Poll::Ready(Err(err)) = self.inner.conn.poll_flush_unpin(cx) {
            return Poll::Ready(Err(err))
        }

        if producers == ProducerPoll::Full {
            // The protocols are ready but were not polled to pending, so nothing else wakes us.
            if sent.is_ready() {
                cx.waker().wake_by_ref();
            }
            // Reading on could overflow the queue of a protocol that had no chance to drain it.
            if self.protocol_polls_since_inbound < self.inner.protocols.len() {
                return Poll::Pending
            }
        }
        Poll::Ready(Ok(true))
    }

    // Polls the installed protocols round-robin until all are pending or the out buffer is full.
    fn poll_producers(&mut self, cx: &mut Context<'_>) -> Result<ProducerPoll, io::Error> {
        let mut pending = 0;
        while pending < self.inner.protocols.len() {
            if self.inner.out_buffer.is_full() {
                return Ok(ProducerPoll::Full)
            }
            let msg = self.inner.protocols[0].poll_next_unpin(cx);
            self.inner.protocols.rotate_left(1);
            self.protocol_polls_since_inbound += 1;
            match msg {
                Poll::Ready(Some(msg)) => {
                    pending = 0;
                    self.inner.out_buffer.push_back(msg?);
                }
                Poll::Ready(None) => return Ok(ProducerPoll::Closed),
                Poll::Pending => pending += 1,
            }
        }
        Ok(ProducerPoll::Pending)
    }
}

/// A message carried by an [`EthSnapStream`]: either an `eth` message or a `snap/2` message.
#[derive(Debug)]
pub enum EthSnapMessage<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// An `eth` protocol message.
    Eth(EthMessage<N>),
    /// A `snap/2` (EIP-8189) protocol message.
    Snap(SnapProtocolMessage),
}

impl<St, N> Stream for EthSnapStream<St, N>
where
    St: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin,
    N: NetworkPrimitives,
{
    type Item = Result<EthSnapMessage<N>, EthStreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut bytes = match ready!(this.poll_frame(cx)) {
            Some(Ok(bytes)) => bytes,
            // An oversized snap frame breaches the protocol like an oversized `eth` frame, unlike
            // other subprotocols' limits, which are local policy.
            Some(Err(P2PStreamError::SubprotocolMessageTooBig {
                capability,
                message_size,
                ..
            })) if capability == Capability::snap_2() => {
                return Poll::Ready(Some(Err(EthStreamError::MessageTooBig(message_size))))
            }
            Some(Err(err)) => return Poll::Ready(Some(Err(err.into()))),
            None => return Poll::Ready(None),
        };

        let Some(&id) = bytes.first() else {
            return Poll::Ready(Some(Err(P2PStreamError::EmptyProtocolMessage.into())))
        };

        // `eth` occupies ids below the snap offset and is decoded by the shared codec. Ids at or
        // above it are snap: rebased to snap-relative (`0x00..`) and validated by
        // `decode_versioned`, which rejects ids that are out of range or invalid for `snap/2`.
        let Some(snap_id) = id.checked_sub(this.snap_offset) else {
            bytes[0] -= this.eth_offset;
            return Poll::Ready(Some(this.eth.decode_message(bytes).map(EthSnapMessage::Eth)))
        };
        // Snap frames share the `eth` message size limit, checked before anything is decoded.
        if bytes.len() > this.eth.max_message_size() {
            return Poll::Ready(Some(Err(EthStreamError::MessageTooBig(bytes.len()))))
        }
        bytes[0] = snap_id;
        if let Err(err) = this.take_pending_snap_response(&bytes) {
            return Poll::Ready(Some(Err(err.into())))
        }
        Poll::Ready(Some(
            SnapProtocolMessage::decode_versioned(SnapVersion::V2, &bytes)
                .map(EthSnapMessage::Snap)
                .map_err(Into::into),
        ))
    }
}

impl<St, N> Sink<EthSnapMessage<N>> for EthSnapStream<St, N>
where
    St: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin,
    N: NetworkPrimitives,
{
    type Error = EthStreamError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().inner.conn.poll_ready_unpin(cx).map_err(Into::into)
    }

    fn start_send(self: Pin<&mut Self>, item: EthSnapMessage<N>) -> Result<(), Self::Error> {
        let this = self.get_mut();
        let (bytes, offset) = match item {
            EthSnapMessage::Eth(msg) => (this.eth.encode_message(msg)?, this.eth_offset),
            EthSnapMessage::Snap(msg) => {
                if let Some((request_id, response)) = PendingSnapResponse::for_request(&msg) {
                    this.pending_snap_responses.insert(request_id, response);
                }
                (msg.encode().0, this.snap_offset)
            }
        };
        this.send_frame(bytes, offset)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().inner.conn.poll_flush_unpin(cx).map_err(Into::into)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().inner.conn.poll_close_unpin(cx).map_err(Into::into)
    }
}

/// The response the remote owes for a `snap/2` request sent on an [`EthSnapStream`].
#[derive(Clone, Copy, Debug)]
struct PendingSnapResponse {
    /// Message id the response must carry.
    message_id: SnapMessageId,
    /// Number of entries the request sized the response's leading list to.
    max_items: usize,
}

impl PendingSnapResponse {
    /// Returns the request id and the response owed for `msg`, or `None` if it is a response.
    const fn for_request(msg: &SnapProtocolMessage) -> Option<(u64, Self)> {
        let (message_id, max_items) = match msg {
            // Accounts are bounded by the requested response bytes, not by a count.
            SnapProtocolMessage::GetAccountRange(_) => (SnapMessageId::AccountRange, usize::MAX),
            // One slot list per requested account.
            SnapProtocolMessage::GetStorageRanges(req) => {
                (SnapMessageId::StorageRanges, req.account_hashes.len())
            }
            SnapProtocolMessage::GetByteCodes(req) => (SnapMessageId::ByteCodes, req.hashes.len()),
            SnapProtocolMessage::GetBlockAccessLists(req) => {
                (SnapMessageId::BlockAccessLists, req.block_hashes.len())
            }
            SnapProtocolMessage::AccountRange(_) |
            SnapProtocolMessage::StorageRanges(_) |
            SnapProtocolMessage::ByteCodes(_) |
            SnapProtocolMessage::BlockAccessLists(_) => return None,
        };
        Some((msg.request_id(), Self { message_id, max_items }))
    }
}

/// Maximum number of nodes in a `snap/2` range proof.
///
/// The proof covers two boundary paths, each holding at most one hashed node per nibble of a
/// 32-byte key plus its leaf, since inline nodes are never separate proof entries. The range proof
/// verifier in `reth-trie-common` rejects longer proofs as well.
const MAX_RANGE_PROOF_NODES: usize = 2 * (2 * B256::len_bytes() + 1);

/// Resolves the shared `snap/2` capability from the negotiated capabilities, accepting only a
/// connection that shares exactly `eth` at relative offset 0 immediately followed by `snap/2`.
///
/// The stream forwards every combined id below the snap offset to the eth codec and treats every
/// id at or above it as snap, so any other shared capability before `eth`, between `eth` and
/// `snap/2`, or after `snap/2` would be routed incorrectly. Such layouts belong on the
/// general-purpose satellite multiplexer and are rejected here.
fn eth_snap_layout(caps: &SharedCapabilities) -> Result<SharedCapability, EthStreamError> {
    if !caps.is_exact_eth_snap_v2() {
        return Err(P2PStreamError::CapabilityNotShared.into())
    }
    let snap = caps
        .ensure_matching_capability(&Capability::snap_2())
        .map_err(|_| EthStreamError::from(P2PStreamError::CapabilityNotShared))?;
    let snap_offset = snap.relative_message_id_offset();

    let eth = caps.eth()?;
    if eth.relative_message_id_offset() != 0 || eth.num_messages() != snap_offset {
        return Err(P2PStreamError::CapabilityNotShared.into())
    }
    Ok(snap.clone())
}

/// Rebases a capability-relative message id to the combined message space.
#[inline]
fn mask_id(bytes: Bytes, offset: u8) -> Result<Bytes, io::Error> {
    if offset == 0 {
        return Ok(bytes)
    }
    // Reclaims a freshly encoded buffer without copying the payload.
    let mut bytes = bytes.try_into_mut().unwrap_or_else(|b| BytesMut::from(b.as_ref()));
    let id = bytes.first().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    bytes[0] =
        id.checked_add(offset).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok(bytes.freeze())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handshake::{EthHandshake, UnauthEth},
        message::MAX_MESSAGE_SIZE,
        protocol::Protocol,
        test_utils::{connect_passthrough, eth_handshake, eth_hello},
        UnauthedP2PStream,
    };
    use futures::{future, stream, task::noop_waker_ref};
    use reth_concurrency::_async::time::timeout;
    use reth_eth_wire_types::{
        snap::{
            AccountRangeMessage, BlockAccessListsMessage, ByteCodesMessage, GetAccountRangeMessage,
            GetBlockAccessListsMessage, GetByteCodesMessage, GetStorageRangesMessage,
            StorageRangesMessage,
        },
        BlockAccessLists, EthVersion, NewPooledTransactionHashes66, SharedTransactions,
    };
    use std::{
        collections::VecDeque,
        io::Write,
        sync::{
            atomic::{AtomicBool, Ordering},
            Mutex, MutexGuard,
        },
        task::{Wake, Waker},
        time::Duration,
    };
    use tokio::{
        io::{duplex, DuplexStream},
        net::{TcpListener, TcpStream},
        sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    };
    use tokio_util::codec::{Decoder, Framed};

    type TestEthSnapStream =
        EthSnapStream<Framed<TcpStream, crate::PassthroughCodec>, EthNetworkPrimitives>;

    type TestP2PStream = P2PStream<Framed<DuplexStream, crate::PassthroughCodec>>;

    /// Connects two peers that negotiate `eth` + `snap/2` and returns their streams.
    async fn eth_snap_pair() -> (TestEthSnapStream, TestEthSnapStream) {
        let (client, server, _) = eth_snap_pair_with_max_message_size(MAX_MESSAGE_SIZE).await;
        (client, server)
    }

    // Like `eth_snap_pair`, with the given `eth_max_message_size` on both streams, and also returns
    // a handle to the client's socket for writing raw frames.
    async fn eth_snap_pair_with_max_message_size(
        max_message_size: usize,
    ) -> (TestEthSnapStream, TestEthSnapStream, std::net::TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let (status, fork_filter) = eth_handshake();
        let server_fork_filter = fork_filter.clone();

        let server = reth_concurrency::_async::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);
            let (conn, _) =
                UnauthedP2PStream::new(stream).handshake(eth_snap_hello()).await.unwrap();
            EthSnapStream::handshake(
                conn,
                status,
                server_fork_filter,
                Arc::new(EthHandshake::default()),
                max_message_size,
            )
            .await
            .unwrap()
            .0
        });

        let socket = std::net::TcpStream::connect(local_addr).unwrap();
        let raw_socket = socket.try_clone().unwrap();
        socket.set_nonblocking(true).unwrap();
        let stream =
            crate::PassthroughCodec::default().framed(TcpStream::from_std(socket).unwrap());
        let (conn, _) = UnauthedP2PStream::new(stream).handshake(eth_snap_hello()).await.unwrap();
        let (client, _) = EthSnapStream::handshake(
            conn,
            status,
            fork_filter,
            Arc::new(EthHandshake::default()),
            max_message_size,
        )
        .await
        .unwrap();
        (client, server.await.unwrap(), raw_socket)
    }

    /// Sends `msg` from `from` and returns the error `to` reports for it.
    async fn send_and_expect_error(
        from: &mut TestEthSnapStream,
        to: &mut TestEthSnapStream,
        msg: SnapProtocolMessage,
    ) -> SnapProtocolError {
        from.send(EthSnapMessage::Snap(msg)).await.unwrap();
        match to.next().await.unwrap() {
            Err(EthStreamError::InvalidSnapMessage(err)) => err,
            other => panic!("expected a snap error, got {other:?}"),
        }
    }

    fn get_byte_codes(request_id: u64, hashes: usize) -> SnapProtocolMessage {
        SnapProtocolMessage::GetByteCodes(GetByteCodesMessage {
            request_id,
            hashes: vec![B256::ZERO; hashes],
            response_bytes: u64::MAX,
        })
    }

    fn byte_codes(request_id: u64, codes: usize) -> SnapProtocolMessage {
        SnapProtocolMessage::ByteCodes(ByteCodesMessage {
            request_id,
            codes: vec![Bytes::new().into(); codes],
        })
    }

    /// Builds shared capabilities from matching local protocols and peer capabilities.
    fn shared_caps(local: Vec<Protocol>, peer: Vec<Capability>) -> SharedCapabilities {
        SharedCapabilities::try_new(local, peer).unwrap()
    }

    // A custom protocol with three messages.
    fn custom_protocol(name: &'static str) -> Protocol {
        Protocol::new(Capability::new_static(name, 1), 3)
    }

    // Installs `protocol` and returns the channels that send and receive its messages.
    fn install_custom<St>(
        mux: &mut RlpxProtocolMultiplexer<St>,
        protocol: &Protocol,
        limits: ProtocolIngressLimits,
    ) -> (UnboundedSender<BytesMut>, UnboundedReceiver<BytesMut>) {
        let (to_wire, mut outbound) = unbounded_channel();
        let (inbound, from_wire) = unbounded_channel();
        mux.install_protocol_with_limits(&protocol.cap, limits, |mut conn| {
            stream::poll_fn(move |cx| {
                while let Poll::Ready(Some(msg)) = conn.poll_next_unpin(cx) {
                    inbound.send(msg).unwrap();
                }
                outbound.poll_recv(cx)
            })
        })
        .unwrap();
        (to_wire, from_wire)
    }

    // Installs `protocol` with a consumer that never drains its queue.
    fn install_stalled<St>(
        mux: &mut RlpxProtocolMultiplexer<St>,
        protocol: &Protocol,
        limits: ProtocolIngressLimits,
    ) {
        mux.install_protocol_with_limits(&protocol.cap, limits, |conn| {
            stream::poll_fn(move |_| {
                let _conn = &conn;
                Poll::Pending
            })
        })
        .unwrap();
    }

    // Connects two peers that negotiate `eth` + `snap/2` + `protocol` over an in-memory pipe.
    async fn p2p_pair(protocol: &Protocol) -> (TestP2PStream, TestP2PStream) {
        let mut hello = eth_snap_hello();
        hello.protocols.push(protocol.clone());
        let (client, server) = duplex(64 * 1024);
        let connect = async |io| {
            let stream = crate::PassthroughCodec::default().framed(io);
            UnauthedP2PStream::new(stream).handshake(hello.clone()).await.unwrap().0
        };
        future::join(connect(client), connect(server)).await
    }

    // A handshake that ends by sending the status, which echoes the remote's.
    #[derive(Debug)]
    struct EchoHandshake;

    impl EthRlpxHandshake for EchoHandshake {
        fn handshake<'a>(
            &'a self,
            unauth: &'a mut dyn UnauthEth,
            status: UnifiedStatus,
            _: ForkFilter,
            _: Duration,
        ) -> Pin<Box<dyn Future<Output = Result<UnifiedStatus, EthStreamError>> + 'a + Send>>
        {
            Box::pin(async move {
                let msg = unauth.next().await.unwrap()?;
                unauth.send(msg.freeze()).await?;
                Ok(status)
            })
        }
    }

    // Runs the status handshake of `mux`.
    async fn into_eth_snap<St>(
        mux: RlpxProtocolMultiplexer<St>,
        handshake: impl EthRlpxHandshake,
    ) -> EthSnapStream<St>
    where
        St: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin,
    {
        let (status, fork_filter) = eth_handshake();
        mux.into_eth_snap_stream(status, fork_filter, Arc::new(handshake), MAX_MESSAGE_SIZE)
            .await
            .unwrap()
            .0
    }

    // Returns the next message and fails instead of hanging if there is none.
    async fn next_message<St>(stream: &mut EthSnapStream<St>) -> EthSnapMessage
    where
        St: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin,
    {
        timeout(Duration::from_secs(5), stream.next()).await.unwrap().unwrap().unwrap()
    }

    // Records whether the task was woken.
    #[derive(Debug, Default)]
    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[derive(Debug, Default)]
    struct TransportState {
        inbound: VecDeque<BytesMut>,
        sent_ids: Vec<u8>,
        // Number of frames the transport still accepts.
        capacity: usize,
    }

    // An in-memory transport that is pending without inbound frames or outbound capacity.
    #[derive(Clone, Debug, Default)]
    struct FakeTransport(Arc<Mutex<TransportState>>);

    impl FakeTransport {
        fn state(&self) -> MutexGuard<'_, TransportState> {
            self.0.lock().unwrap()
        }

        // Queues an inbound message with an id relative to the first shared capability.
        fn receive(&self, message: &[u8]) {
            let mut frame = vec![message[0] + crate::p2pstream::MAX_RESERVED_MESSAGE_ID + 1];
            frame.extend(snap::raw::Encoder::new().compress_vec(&message[1..]).unwrap());
            self.state().inbound.push_back(BytesMut::from(frame.as_slice()));
        }
    }

    impl Stream for FakeTransport {
        type Item = io::Result<BytesMut>;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.state()
                .inbound
                .pop_front()
                .map_or(Poll::Pending, |frame| Poll::Ready(Some(Ok(frame))))
        }
    }

    impl Sink<Bytes> for FakeTransport {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            if self.state().capacity == 0 {
                return Poll::Pending
            }
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Bytes) -> io::Result<()> {
            let mut state = self.state();
            state.capacity -= 1;
            state.sent_ids.push(item[0] - crate::p2pstream::MAX_RESERVED_MESSAGE_ID - 1);
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    // An established stream over a `FakeTransport` with the custom protocol that `install` adds,
    // and the offset of that protocol.
    fn fake_stream<T>(
        install: impl FnOnce(&mut RlpxProtocolMultiplexer<FakeTransport>, &Protocol) -> T,
    ) -> (EthSnapStream<FakeTransport>, FakeTransport, T, u8) {
        let protocol = custom_protocol("zzz");
        let caps = shared_caps(
            vec![EthVersion::Eth68.into(), Protocol::snap_2(), protocol.clone()],
            vec![EthVersion::Eth68.into(), Capability::snap_2(), protocol.cap.clone()],
        );
        let snap = caps.find(&Capability::snap_2()).unwrap().clone();
        let custom_offset = caps.find(&protocol.cap).unwrap().relative_message_id_offset();
        let transport = FakeTransport::default();
        let mut mux = RlpxProtocolMultiplexer::new(P2PStream::new(transport.clone(), caps));
        let installed = install(&mut mux, &protocol);
        let stream = EthSnapStream::new(mux.inner, &snap, MAX_MESSAGE_SIZE).unwrap();
        (stream, transport, installed, custom_offset)
    }

    /// Builds a hello advertising `eth` + `snap/2`.
    fn eth_snap_hello() -> crate::HelloMessageWithProtocols {
        let mut hello = eth_hello().0;
        hello.try_add_protocol(Protocol::snap_2()).unwrap();
        hello
    }

    #[test]
    fn eth_snap_layout_accepts_eth_then_snap() {
        let caps = shared_caps(
            vec![EthVersion::Eth68.into(), Protocol::snap_2()],
            vec![EthVersion::Eth68.into(), Capability::snap_2()],
        );
        let offset = eth_snap_layout(&caps).unwrap().relative_message_id_offset();
        assert_eq!(offset, caps.eth().unwrap().num_messages());
    }

    #[test]
    fn eth_snap_layout_rejects_missing_snap() {
        let caps = shared_caps(vec![EthVersion::Eth68.into()], vec![EthVersion::Eth68.into()]);
        assert!(eth_snap_layout(&caps).is_err());
    }

    #[test]
    fn eth_snap_layout_rejects_capability_before_eth() {
        // "aaa" sorts before "eth", so it takes relative offset 0 and eth no longer starts at 0.
        let cap = Capability::new_static("aaa", 1);
        let caps = shared_caps(
            vec![Protocol::new(cap.clone(), 5), EthVersion::Eth68.into(), Protocol::snap_2()],
            vec![cap, EthVersion::Eth68.into(), Capability::snap_2()],
        );
        assert!(eth_snap_layout(&caps).is_err());
    }

    #[test]
    fn eth_snap_layout_rejects_capability_between_eth_and_snap() {
        // "les" sorts between "eth" and "snap", leaving a gap so snap no longer directly follows
        // eth.
        let cap = Capability::new_static("les", 1);
        let caps = shared_caps(
            vec![EthVersion::Eth68.into(), Protocol::new(cap.clone(), 5), Protocol::snap_2()],
            vec![EthVersion::Eth68.into(), cap, Capability::snap_2()],
        );
        assert!(eth_snap_layout(&caps).is_err());
    }

    #[test]
    fn eth_snap_layout_rejects_capability_after_snap() {
        // "zzz" sorts after "snap"; eth+snap still line up, but its frames would be routed
        // incorrectly as snap, so the layout must be rejected (it belongs on the satellite
        // multiplexer).
        let cap = Capability::new_static("zzz", 1);
        let caps = shared_caps(
            vec![EthVersion::Eth68.into(), Protocol::snap_2(), Protocol::new(cap.clone(), 5)],
            vec![EthVersion::Eth68.into(), Capability::snap_2(), cap],
        );
        assert!(eth_snap_layout(&caps).is_err());
    }

    #[test]
    fn mask_id_rebases_into_combined_space() {
        let bytes = mask_id(Bytes::from_static(&[8, 0xcc]), 17).unwrap();
        assert_eq!(bytes[0], 17 + 8);
    }

    /// End-to-end: two peers negotiate `eth` + `snap/2`, then a `GetBlockAccessLists` request and
    /// its `BlockAccessLists` response round-trip over live [`EthSnapStream`]s.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_request_response_round_trips_over_the_wire() {
        reth_tracing::init_test_tracing();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let (status, fork_filter) = eth_handshake();
        let server_status = status;
        let server_fork_filter = fork_filter.clone();

        // Server: accept, negotiate, and answer one GetBlockAccessLists echoing the request id.
        let server = reth_concurrency::_async::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);
            let server_hello = eth_snap_hello();
            let (conn, _) = UnauthedP2PStream::new(stream).handshake(server_hello).await.unwrap();

            let (mut stream, _) = EthSnapStream::<_, EthNetworkPrimitives>::handshake(
                conn,
                server_status,
                server_fork_filter,
                Arc::new(EthHandshake::default()),
                MAX_MESSAGE_SIZE,
            )
            .await
            .unwrap();

            while let Some(Ok(msg)) = stream.next().await {
                if let EthSnapMessage::Snap(SnapProtocolMessage::GetBlockAccessLists(req)) = msg {
                    let response = SnapProtocolMessage::BlockAccessLists(BlockAccessListsMessage {
                        request_id: req.request_id,
                        block_access_lists: reth_eth_wire_types::BlockAccessLists(vec![None]),
                    });
                    stream.send(EthSnapMessage::Snap(response)).await.unwrap();
                }
            }
        });

        // Client: connect, negotiate, send the request, and await the correlated response.
        let conn = connect_passthrough(local_addr, eth_snap_hello()).await;
        let (mut stream, _) = EthSnapStream::<_, EthNetworkPrimitives>::handshake(
            conn,
            status,
            fork_filter,
            Arc::new(EthHandshake::default()),
            MAX_MESSAGE_SIZE,
        )
        .await
        .unwrap();

        stream
            .send(EthSnapMessage::Snap(SnapProtocolMessage::GetBlockAccessLists(
                GetBlockAccessListsMessage {
                    request_id: 7,
                    block_hashes: vec![B256::ZERO],
                    response_bytes: u64::MAX,
                },
            )))
            .await
            .unwrap();

        let response = loop {
            if let EthSnapMessage::Snap(SnapProtocolMessage::BlockAccessLists(resp)) =
                stream.next().await.unwrap().unwrap()
            {
                break resp;
            }
        };
        assert_eq!(response.request_id, 7);

        server.abort();
    }

    /// End-to-end: message ids removed by snap/2 are rejected after capability negotiation rather
    /// than being decoded as trie-node requests or responses.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_two_rejects_removed_trie_node_messages_over_the_wire() {
        reth_tracing::init_test_tracing();

        for removed_snap_id in [0x06, 0x07] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local_addr = listener.local_addr().unwrap();
            let (status, fork_filter) = eth_handshake();
            let server_status = status;
            let server_fork_filter = fork_filter.clone();

            let server = reth_concurrency::_async::spawn(async move {
                let (incoming, _) = listener.accept().await.unwrap();
                let stream = crate::PassthroughCodec::default().framed(incoming);
                let (conn, _) =
                    UnauthedP2PStream::new(stream).handshake(eth_snap_hello()).await.unwrap();
                let (mut stream, _) = EthSnapStream::<_, EthNetworkPrimitives>::handshake(
                    conn,
                    server_status,
                    server_fork_filter,
                    Arc::new(EthHandshake::default()),
                    MAX_MESSAGE_SIZE,
                )
                .await
                .unwrap();

                stream.next().await.expect("peer should send a frame").unwrap_err()
            });

            let conn = connect_passthrough(local_addr, eth_snap_hello()).await;
            let (mut stream, _) = EthSnapStream::<_, EthNetworkPrimitives>::handshake(
                conn,
                status,
                fork_filter,
                Arc::new(EthHandshake::default()),
                MAX_MESSAGE_SIZE,
            )
            .await
            .unwrap();

            let combined_id = stream.snap_offset as usize + removed_snap_id;
            stream
                .start_send_raw(RawCapabilityMessage::new(
                    combined_id,
                    Bytes::from_static(&[alloy_rlp::EMPTY_LIST_CODE]),
                ))
                .unwrap();
            stream.flush().await.unwrap();

            let error = server.await.unwrap();
            assert!(
                error.to_string().contains("invalid for snap"),
                "unexpected error for removed snap id {removed_snap_id:#x}: {error}"
            );
        }
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn unsolicited_snap_response_is_rejected() {
        let (mut client, mut server) = eth_snap_pair().await;

        let err = send_and_expect_error(&mut client, &mut server, byte_codes(7, 1)).await;
        assert!(matches!(
            err,
            SnapProtocolError::UnsolicitedResponse {
                message_id: SnapMessageId::ByteCodes,
                request_id: 7
            }
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_message_over_max_message_size_is_rejected() {
        const LIMIT: usize = 1024;
        let (client, mut server, mut raw_socket) = eth_snap_pair_with_max_message_size(LIMIT).await;

        // A snappy header that declares `LIMIT` bytes, so `LIMIT + 1` with the id, and no body: a
        // size check after decompressing would fail on the missing body instead.
        let payload = [0x80, 0x08];
        assert_eq!(snap::raw::decompress_len(&payload).unwrap(), LIMIT);
        let id = crate::p2pstream::MAX_RESERVED_MESSAGE_ID + 1 + client.snap_offset;
        let mut frame = 3u32.to_be_bytes().to_vec();
        frame.push(id);
        frame.extend_from_slice(&payload);
        raw_socket.write_all(&frame).unwrap();
        assert!(matches!(
            server.next().await.unwrap(),
            Err(EthStreamError::MessageTooBig(size)) if size == LIMIT + 1
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_response_to_sent_request_is_decoded_once() {
        let (mut client, mut server) = eth_snap_pair().await;
        server.send(EthSnapMessage::Snap(get_byte_codes(7, 2))).await.unwrap();
        assert!(matches!(
            client.next().await.unwrap().unwrap(),
            EthSnapMessage::Snap(SnapProtocolMessage::GetByteCodes(_))
        ));

        client.send(EthSnapMessage::Snap(byte_codes(7, 2))).await.unwrap();
        assert!(matches!(
            server.next().await.unwrap().unwrap(),
            EthSnapMessage::Snap(SnapProtocolMessage::ByteCodes(_))
        ));

        let err = send_and_expect_error(&mut client, &mut server, byte_codes(7, 2)).await;
        assert!(matches!(
            err,
            SnapProtocolError::UnsolicitedResponse {
                message_id: SnapMessageId::ByteCodes,
                request_id: 7
            }
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_response_of_other_type_is_rejected() {
        let (mut client, mut server) = eth_snap_pair().await;
        server.send(EthSnapMessage::Snap(get_byte_codes(7, 1))).await.unwrap();
        client.next().await.unwrap().unwrap();

        let response = SnapProtocolMessage::BlockAccessLists(BlockAccessListsMessage {
            request_id: 7,
            block_access_lists: BlockAccessLists(Vec::new()),
        });
        let err = send_and_expect_error(&mut client, &mut server, response).await;
        assert!(matches!(
            err,
            SnapProtocolError::UnsolicitedResponse {
                message_id: SnapMessageId::BlockAccessLists,
                request_id: 7
            }
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_response_with_more_entries_than_requested_is_rejected() {
        let (mut client, mut server) = eth_snap_pair().await;
        server.send(EthSnapMessage::Snap(get_byte_codes(7, 2))).await.unwrap();
        client.next().await.unwrap().unwrap();

        let err = send_and_expect_error(&mut client, &mut server, byte_codes(7, 3)).await;
        assert!(matches!(
            err,
            SnapProtocolError::ResponseExceedsRequest {
                message_id: SnapMessageId::ByteCodes,
                request_id: 7,
                max_items: 2
            }
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_range_proof_is_bounded() {
        let (mut client, mut server) = eth_snap_pair().await;
        let request = |request_id| {
            SnapProtocolMessage::GetAccountRange(GetAccountRangeMessage {
                request_id,
                root_hash: B256::ZERO,
                starting_hash: B256::ZERO,
                limit_hash: B256::repeat_byte(0xff),
                response_bytes: u64::MAX,
            })
        };
        let response = |request_id, proof_nodes| {
            SnapProtocolMessage::AccountRange(AccountRangeMessage {
                request_id,
                accounts: Vec::new(),
                proof: vec![Bytes::new().into(); proof_nodes],
            })
        };

        server.send(EthSnapMessage::Snap(request(1))).await.unwrap();
        client.next().await.unwrap().unwrap();
        client.send(EthSnapMessage::Snap(response(1, MAX_RANGE_PROOF_NODES))).await.unwrap();
        assert!(matches!(
            server.next().await.unwrap().unwrap(),
            EthSnapMessage::Snap(SnapProtocolMessage::AccountRange(_))
        ));

        server.send(EthSnapMessage::Snap(request(2))).await.unwrap();
        client.next().await.unwrap().unwrap();
        let err =
            send_and_expect_error(&mut client, &mut server, response(2, MAX_RANGE_PROOF_NODES + 1))
                .await;
        assert!(matches!(
            err,
            SnapProtocolError::ResponseExceedsRequest {
                message_id: SnapMessageId::AccountRange,
                request_id: 2,
                max_items: MAX_RANGE_PROOF_NODES
            }
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn snap_storage_ranges_hold_one_slot_list_per_account() {
        let (mut client, mut server) = eth_snap_pair().await;
        server
            .send(EthSnapMessage::Snap(SnapProtocolMessage::GetStorageRanges(
                GetStorageRangesMessage {
                    request_id: 7,
                    root_hash: B256::ZERO,
                    account_hashes: vec![B256::ZERO],
                    starting_hash: B256::ZERO.into(),
                    limit_hash: B256::repeat_byte(0xff).into(),
                    response_bytes: u64::MAX,
                },
            )))
            .await
            .unwrap();
        client.next().await.unwrap().unwrap();

        let response = SnapProtocolMessage::StorageRanges(StorageRangesMessage {
            request_id: 7,
            slots: vec![Vec::new(); 2],
            proof: Vec::new(),
        });
        let err = send_and_expect_error(&mut client, &mut server, response).await;
        assert!(matches!(
            err,
            SnapProtocolError::ResponseExceedsRequest {
                message_id: SnapMessageId::StorageRanges,
                request_id: 7,
                max_items: 1
            }
        ));
    }

    #[reth_concurrency::test]
    async fn snap_is_served_next_to_a_third_capability() {
        // Sorts before `eth`, between `eth` and `snap`, and after `snap`.
        for name in ["aaa", "les", "zzz"] {
            let protocol = custom_protocol(name);
            let (client, server) = p2p_pair(&protocol).await;
            let (mut client, mut server) =
                (RlpxProtocolMultiplexer::new(client), RlpxProtocolMultiplexer::new(server));
            let limits = ProtocolIngressLimits::default();
            let (client_tx, mut client_rx) = install_custom(&mut client, &protocol, limits);
            let (server_tx, mut server_rx) = install_custom(&mut server, &protocol, limits);
            let (mut client, mut server) = future::join(
                into_eth_snap(client, EthHandshake::default()),
                into_eth_snap(server, EchoHandshake),
            )
            .await;

            // A snap request and its response.
            client.send(EthSnapMessage::Snap(get_byte_codes(7, 2))).await.unwrap();
            assert!(matches!(
                next_message(&mut server).await,
                EthSnapMessage::Snap(SnapProtocolMessage::GetByteCodes(req)) if req.request_id == 7
            ));
            server.send(EthSnapMessage::Snap(byte_codes(7, 2))).await.unwrap();
            assert!(matches!(
                next_message(&mut client).await,
                EthSnapMessage::Snap(SnapProtocolMessage::ByteCodes(res)) if res.request_id == 7
            ));

            // `eth` messages, also through the broadcast path.
            let hashes = NewPooledTransactionHashes66(vec![B256::repeat_byte(1)]);
            client
                .send(EthSnapMessage::Eth(EthMessage::NewPooledTransactionHashes66(hashes)))
                .await
                .unwrap();
            client
                .start_send_broadcast(EthBroadcastMessage::Transactions(SharedTransactions(vec![])))
                .unwrap();
            client.flush().await.unwrap();
            assert!(matches!(
                next_message(&mut server).await,
                EthSnapMessage::Eth(EthMessage::NewPooledTransactionHashes66(_))
            ));
            assert!(matches!(
                next_message(&mut server).await,
                EthSnapMessage::Eth(EthMessage::Transactions(_))
            ));

            // The first and last message of the custom protocol, in both directions.
            for id in [0, 2] {
                let frame = BytesMut::from(&[id, 0xcc][..]);
                client_tx.send(frame.clone()).unwrap();
                server_tx.send(frame.clone()).unwrap();
                let received = future::join(client_rx.recv(), server_rx.recv());
                reth_concurrency::_async::select! {
                    msg = client.next() => panic!("unexpected client message {msg:?}"),
                    msg = server.next() => panic!("unexpected server message {msg:?}"),
                    received = received => {
                        assert_eq!(received, (Some(frame.clone()), Some(frame)));
                    }
                }
            }
        }
    }

    #[reth_concurrency::test]
    async fn snap_goes_before_custom_messages_on_a_slow_connection() {
        let (mut stream, transport, (custom_tx, _custom_rx), custom_offset) =
            fake_stream(|mux, protocol| {
                install_custom(mux, protocol, ProtocolIngressLimits::default())
            });
        for _ in 0..100 {
            custom_tx.send(BytesMut::from(&[0, 0xcc][..])).unwrap();
        }

        // Drives the stream like a session with an endless queue: sink first, then stream.
        let mut cx = Context::from_waker(noop_waker_ref());
        for request_id in 0..40 {
            transport.state().capacity = 1;
            if stream.poll_ready_unpin(&mut cx).is_ready() {
                stream
                    .start_send_unpin(EthSnapMessage::Snap(get_byte_codes(request_id, 1)))
                    .unwrap();
            }
            assert!(stream.poll_next_unpin(&mut cx).is_pending());
        }

        // The custom protocol only got the slot that was free before snap had to wait.
        let custom =
            |ids: &[u8]| ids.iter().map(|id| usize::from(*id == custom_offset)).sum::<usize>();
        assert_eq!(custom(&transport.state().sent_ids), 1);

        // Once snap has nothing left to send, the custom messages follow.
        transport.state().capacity = 200;
        assert!(stream.poll_ready_unpin(&mut cx).is_ready());
        for _ in 0..100 {
            assert!(stream.poll_next_unpin(&mut cx).is_pending());
        }
        assert_eq!(custom(&transport.state().sent_ids), 100);
    }

    #[reth_concurrency::test]
    async fn full_custom_queue_fails_the_stream() {
        let limits = ProtocolIngressLimits::default().with_max_buffered_messages(1);
        let (mut stream, transport, _, custom_offset) =
            fake_stream(|mux, protocol| install_stalled(mux, protocol, limits));

        // `eth` and `snap/2` don't use the queue, so only custom frames count.
        let mut request = get_byte_codes(1, 1).encode().0.to_vec();
        request[0] += stream.snap_offset;
        for _ in 0..3 {
            transport.receive(&request);
        }
        transport.receive(&[custom_offset, 0xcc]);
        transport.receive(&request);
        transport.receive(&[custom_offset, 0xcc]);

        for _ in 0..4 {
            assert!(matches!(stream.next().await, Some(Ok(EthSnapMessage::Snap(_)))));
        }
        assert!(matches!(
            stream.next().await,
            Some(Err(EthStreamError::P2PStreamError(
                P2PStreamError::SubprotocolInboundBufferFull { .. }
            )))
        ));
    }

    #[reth_concurrency::test]
    async fn ingress_pauses_while_a_custom_protocol_cannot_drain() {
        let limits = ProtocolIngressLimits::default().with_max_buffered_messages(1);
        let (mut stream, transport, (custom_tx, custom_rx), custom_offset) =
            fake_stream(|mux, protocol| install_custom(mux, protocol, limits));
        stream.inner.out_buffer.max_bytes = 1;
        for _ in 0..10 {
            custom_tx.send(BytesMut::from(&[0, 0xcc][..])).unwrap();
            transport.receive(&[custom_offset, 0xcc]);
        }

        // The full out buffer keeps the protocol from being polled, so reading stops before its
        // queue overflows.
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        let unread = transport.state().inbound.len();
        assert!(unread > 0);
        assert!(stream.poll_next_unpin(&mut cx).is_pending());
        assert_eq!(transport.state().inbound.len(), unread);

        // Reading resumes once the peer accepts data again.
        transport.state().capacity = 20;
        for _ in 0..20 {
            assert!(stream.poll_next_unpin(&mut cx).is_pending());
        }
        assert_eq!(custom_rx.len(), 10);
        assert_eq!(transport.state().sent_ids.len(), 10);
    }

    #[reth_concurrency::test]
    async fn stream_wakes_itself_while_work_is_left() {
        let flag = Arc::new(WakeFlag::default());
        let waker = Waker::from(flag.clone());
        let poll_until_idle = |stream: &mut EthSnapStream<FakeTransport>| {
            flag.0.store(true, Ordering::Relaxed);
            while flag.0.swap(false, Ordering::Relaxed) {
                assert!(stream.poll_next_unpin(&mut Context::from_waker(&waker)).is_pending());
            }
        };

        // More frames than one poll reads, for a protocol that doesn't read them and so doesn't
        // wake the stream either.
        let limits = ProtocolIngressLimits::default().with_max_buffered_messages(100);
        let (mut stream, transport, _, custom_offset) =
            fake_stream(|mux, protocol| install_stalled(mux, protocol, limits));
        for _ in 0..2 * MAX_INBOUND_MESSAGES_PER_POLL {
            transport.receive(&[custom_offset, 0xcc]);
        }
        poll_until_idle(&mut stream);
        assert!(transport.state().inbound.is_empty());

        // More messages than the out buffer holds.
        let (mut stream, transport, (custom_tx, _custom_rx), _) = fake_stream(|mux, protocol| {
            install_custom(mux, protocol, ProtocolIngressLimits::default())
        });
        stream.inner.out_buffer.max_bytes = 1;
        transport.state().capacity = 10;
        for _ in 0..10 {
            custom_tx.send(BytesMut::from(&[0, 0xcc][..])).unwrap();
        }
        poll_until_idle(&mut stream);
        assert_eq!(transport.state().sent_ids.len(), 10);
    }

    #[reth_concurrency::test]
    async fn closed_custom_protocol_ends_the_stream() {
        let (mut stream, ..) = fake_stream(|mux, protocol| {
            mux.install_protocol(&protocol.cap, |_| stream::empty()).unwrap()
        });
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(matches!(stream.poll_next_unpin(&mut cx), Poll::Ready(None)));
    }
}
