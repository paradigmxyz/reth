//! A dedicated `eth` + `snap/2` stream.
//!
//! [`EthSnapStream`] carries `eth` as the primary protocol and `snap/2` (EIP-8189) as a typed
//! side-channel over a single `RLPx` connection. It owns the raw [`P2PStream`] directly and reuses
//! the transport-free [`EthStreamInner`] codec for `eth` framing, demultiplexing the two protocols
//! by capability message-id offset.
//!
//! It is the only stream that serves `snap/2`: the satellite multiplexer used for other
//! subprotocols deliberately doesn't (see [`multiplex`](crate::multiplex)).

use crate::{
    capability::{SharedCapabilities, SharedCapability},
    errors::{EthStreamError, P2PStreamError},
    ethstream::list_exceeds_items,
    handshake::EthRlpxHandshake,
    message::EthBroadcastMessage,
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
    /// The raw `RLPx` stream carrying both `eth` and `snap/2` frames.
    conn: P2PStream<St>,
    /// Transport-free `eth` codec, reused from [`EthStream`](crate::EthStream).
    eth: EthStreamInner<N>,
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
        let eth_version = conn.shared_capabilities().eth_version()?;
        let snap = eth_snap_layout(conn.shared_capabilities())?;
        let snap_offset = snap.relative_message_id_offset();

        // Snap frames share the handshake's limit until Status, then the `eth` limit. The
        // `P2PStream` checks both from the snappy header, before decompressing. A zero limit still
        // rejects every non-empty payload, as frames always hold the id byte.
        conn.set_protocol_ingress_limits(
            &snap,
            ProtocolIngressLimits::new(handshake.max_message_size().max(1)),
        );
        let their_status =
            handshake.handshake(&mut conn, status, fork_filter, HANDSHAKE_TIMEOUT).await?;
        conn.set_protocol_ingress_limits(
            &snap,
            ProtocolIngressLimits::new(eth_max_message_size.max(1)),
        );
        let eth = EthStreamInner::with_max_message_size(eth_version, eth_max_message_size);
        Ok((Self { conn, eth, snap_offset, pending_snap_responses: BTreeMap::new() }, their_status))
    }
}

impl<St, N: NetworkPrimitives> EthSnapStream<St, N> {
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
        &self.conn
    }

    /// Returns mutable access to the underlying [`P2PStream`].
    #[inline]
    pub const fn inner_mut(&mut self) -> &mut P2PStream<St> {
        &mut self.conn
    }

    /// Consumes this type and returns the underlying [`P2PStream`].
    #[inline]
    pub fn into_inner(self) -> P2PStream<St> {
        self.conn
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
        self.conn.start_send_unpin(item.encoded()).map_err(Into::into)
    }

    /// Sends a raw capability message over the connection.
    ///
    /// Raw messages are not recorded as requests, so the response to an `eth` or `snap/2` request
    /// sent this way is rejected as unsolicited. Send requests as [`EthSnapMessage`]s instead.
    pub fn start_send_raw(&mut self, msg: RawCapabilityMessage) -> Result<(), EthStreamError> {
        self.conn.start_send_unpin(msg.encoded()).map_err(Into::into)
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
        let mut bytes = match ready!(this.conn.poll_next_unpin(cx)) {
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
        self.get_mut().conn.poll_ready_unpin(cx).map_err(Into::into)
    }

    fn start_send(self: Pin<&mut Self>, item: EthSnapMessage<N>) -> Result<(), Self::Error> {
        let this = self.get_mut();
        let bytes = match item {
            EthSnapMessage::Eth(msg) => this.eth.encode_message(msg)?,
            EthSnapMessage::Snap(msg) => {
                if let Some((request_id, response)) = PendingSnapResponse::for_request(&msg) {
                    this.pending_snap_responses.insert(request_id, response);
                }
                // Reclaim the freshly-encoded buffer as mutable without copying the payload, then
                // rebase the snap-relative id into the combined message space.
                let mut buf =
                    msg.encode().0.try_into_mut().unwrap_or_else(|b| BytesMut::from(b.as_ref()));
                mask_snap(&mut buf, this.snap_offset)?;
                buf.freeze()
            }
        };
        this.conn.start_send_unpin(bytes).map_err(Into::into)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().conn.poll_flush_unpin(cx).map_err(Into::into)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().conn.poll_close_unpin(cx).map_err(Into::into)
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

/// Rebases a snap-relative message id to the combined message space.
#[inline]
fn mask_snap(bytes: &mut BytesMut, snap_offset: u8) -> Result<(), io::Error> {
    let id = bytes.first().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    bytes[0] =
        id.checked_add(snap_offset).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handshake::{EthHandshake, MAX_HANDSHAKE_MESSAGE_SIZE},
        message::MAX_MESSAGE_SIZE,
        protocol::Protocol,
        test_utils::{connect_passthrough, eth_handshake, eth_hello},
        UnauthedP2PStream,
    };
    use reth_eth_wire_types::{
        snap::{
            AccountRangeMessage, BlockAccessListsMessage, ByteCodesMessage, GetAccountRangeMessage,
            GetBlockAccessListsMessage, GetByteCodesMessage, GetStorageRangesMessage,
            StorageRangesMessage,
        },
        BlockAccessLists, EthVersion,
    };
    use std::io::Write;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::codec::{Decoder, Framed};

    type TestEthSnapStream =
        EthSnapStream<Framed<TcpStream, crate::PassthroughCodec>, EthNetworkPrimitives>;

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

        let (conn, raw_socket) = connect_raw(local_addr).await;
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

    /// Completes the p2p handshake with `eth_snap_hello` at `addr`, and also returns a handle to
    /// the socket for writing raw frames.
    async fn connect_raw(
        addr: std::net::SocketAddr,
    ) -> (P2PStream<Framed<TcpStream, crate::PassthroughCodec>>, std::net::TcpStream) {
        let socket = std::net::TcpStream::connect(addr).unwrap();
        let raw_socket = socket.try_clone().unwrap();
        socket.set_nonblocking(true).unwrap();
        let stream =
            crate::PassthroughCodec::default().framed(TcpStream::from_std(socket).unwrap());
        let (conn, _) = UnauthedP2PStream::new(stream).handshake(eth_snap_hello()).await.unwrap();
        (conn, raw_socket)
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
    fn mask_snap_rebases_into_combined_space() {
        let mut bytes = BytesMut::from(&[8u8, 0xcc][..]);
        mask_snap(&mut bytes, 17).unwrap();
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
    async fn snap_message_before_status_is_checked_against_handshake_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let (status, fork_filter) = eth_handshake();
        let server = reth_concurrency::_async::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);
            let (conn, _) =
                UnauthedP2PStream::new(stream).handshake(eth_snap_hello()).await.unwrap();
            EthSnapStream::<_, EthNetworkPrimitives>::handshake(
                conn,
                status,
                fork_filter,
                Arc::new(EthHandshake::default()),
                MAX_MESSAGE_SIZE,
            )
            .await
        });

        let (conn, mut raw_socket) = connect_raw(local_addr).await;
        let snap_offset =
            eth_snap_layout(conn.shared_capabilities()).unwrap().relative_message_id_offset();

        // A snappy header that declares the handshake limit, so one byte over it with the id, and
        // no body: a size check after decompressing would fail on the missing body instead.
        let payload = [0x80, 0x80, 0x04];
        assert_eq!(snap::raw::decompress_len(&payload).unwrap(), MAX_HANDSHAKE_MESSAGE_SIZE);
        let mut frame = 4u32.to_be_bytes().to_vec();
        frame.push(crate::p2pstream::MAX_RESERVED_MESSAGE_ID + 1 + snap_offset);
        frame.extend_from_slice(&payload);
        raw_socket.write_all(&frame).unwrap();

        assert!(matches!(
            server.await.unwrap(),
            Err(EthStreamError::P2PStreamError(P2PStreamError::SubprotocolMessageTooBig {
                message_size,
                max_size: MAX_HANDSHAKE_MESSAGE_SIZE,
                ..
            })) if message_size == MAX_HANDSHAKE_MESSAGE_SIZE + 1
        ));
        drop(conn);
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
    async fn snap_message_at_max_message_size_is_accepted_after_status() {
        // Above the handshake limit, so this also checks that Status raises the snap limit.
        const LIMIT: usize = 2 * MAX_HANDSHAKE_MESSAGE_SIZE;
        let (mut client, mut server, _) = eth_snap_pair_with_max_message_size(LIMIT).await;
        server.send(EthSnapMessage::Snap(get_byte_codes(7, 1))).await.unwrap();
        assert!(client.next().await.unwrap().is_ok());

        let byte_codes = |len: usize| {
            SnapProtocolMessage::ByteCodes(ByteCodesMessage {
                request_id: 7,
                codes: vec![vec![0; len].into()],
            })
        };
        let overhead = byte_codes(LIMIT).encode().len() - LIMIT;
        let response = byte_codes(LIMIT - overhead);
        assert_eq!(response.encode().len(), LIMIT);

        client.send(EthSnapMessage::Snap(response)).await.unwrap();
        assert!(matches!(
            server.next().await.unwrap().unwrap(),
            EthSnapMessage::Snap(SnapProtocolMessage::ByteCodes(_))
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
}
