use crate::{
    capability::SharedCapabilities,
    disconnect::CanDisconnect,
    errors::{P2PHandshakeError, P2PStreamError},
    pinger::{PingState, Pinger, PingerEvent},
    protocol::ProtocolIngressLimits,
    DisconnectReason, HelloMessage, HelloMessageWithProtocols, ProtocolVersion,
};
use alloy_primitives::{
    bytes::{Buf, BufMut, Bytes, BytesMut},
    hex,
};
use alloy_rlp::{Decodable, Encodable, Error as RlpError, EMPTY_LIST_CODE};
use futures::{Sink, SinkExt, StreamExt};
use pin_project::pin_project;
use reth_codecs::add_arbitrary_tests;
use reth_concurrency::sync::time::Instant;
use reth_metrics::metrics::counter;
use reth_primitives_traits::GotExpected;
use std::{
    collections::VecDeque,
    future::Future,
    io,
    pin::Pin,
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio_stream::Stream;
use tracing::{debug, trace};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// [`MAX_PAYLOAD_SIZE`] is the default maximum size of an uncompressed message payload.
/// This is defined in [EIP-706](https://eips.ethereum.org/EIPS/eip-706).
///
/// See [`UnauthedP2PStream::with_max_payload_size`] to use a different limit.
pub const MAX_PAYLOAD_SIZE: usize = 16 * 1024 * 1024;

/// Maximum size of a decompressed `p2p` disconnect payload: [`DisconnectReason`] decodes at most
/// two bytes, a reason code optionally wrapped in a one-item list.
const MAX_DISCONNECT_PAYLOAD_SIZE: usize = 2;

/// Maximum number of bytes of a malformed peer message included in debug logs, so a peer cannot
/// turn one message into a multi-megabyte log record.
const MAX_LOGGED_PAYLOAD_SIZE: usize = 64;

/// [`MAX_RESERVED_MESSAGE_ID`] is the maximum message ID reserved for the `p2p` subprotocol. If
/// there are any incoming messages with an ID greater than this, they are subprotocol messages.
pub const MAX_RESERVED_MESSAGE_ID: u8 = 0x0f;

/// [`MAX_P2P_MESSAGE_ID`] is the maximum message ID in use for the `p2p` subprotocol.
const MAX_P2P_MESSAGE_ID: u8 = P2PMessageID::Pong as u8;

/// Snappy framed RLP empty list payload used by fixed `p2p` ping/pong control messages.
const SNAPPY_EMPTY_LIST_PAYLOAD: &[u8] = &[0x01, 0x00, EMPTY_LIST_CODE];

/// Wire-encoded `p2p` ping control message.
const SNAPPY_PING_MESSAGE: &[u8] = &[0x02, 0x01, 0x00, EMPTY_LIST_CODE];

/// Wire-encoded `p2p` pong control message.
const SNAPPY_PONG_MESSAGE: &[u8] = &[0x03, 0x01, 0x00, EMPTY_LIST_CODE];

/// [`HANDSHAKE_TIMEOUT`] determines the amount of time to wait before determining that a `p2p`
/// handshake has timed out.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// [`PING_TIMEOUT`] determines the amount of time to wait before determining that a `p2p` ping has
/// timed out.
const PING_TIMEOUT: Duration = Duration::from_secs(15);

/// [`PING_INTERVAL`] determines the amount of time to wait between sending `p2p` ping messages
/// when the peer is responsive.
const PING_INTERVAL: Duration = Duration::from_secs(60);

/// Maximum number of incoming pings that can arrive in a burst.
const PING_TOKEN_BUCKET_CAPACITY: u8 = 5;

/// [`MAX_P2P_CAPACITY`] is the maximum number of messages that can be buffered to be sent in the
/// `p2p` stream.
///
/// Note: this default is rather low because it is expected that the [`P2PStream`] wraps an
/// [`ECIESStream`](reth_ecies::stream::ECIESStream) which internally already buffers a few MB of
/// encoded data.
const MAX_P2P_CAPACITY: usize = 2;

/// Maximum size of the reusable compression scratch buffer in [`P2PStream`], covering the snappy
/// worst case of typical broadcast messages (soft-capped around 128KiB).
///
/// Messages with a larger compressed worst case are compressed through a one-off allocation
/// instead, so a single oversized message neither grows the scratch buffer for the connection's
/// lifetime nor causes shrink/regrow churn, see [`compress_frame`].
const MAX_COMPRESS_SCRATCH_SIZE: usize = 256 * 1024;

/// An un-authenticated [`P2PStream`]. This is consumed and returns a [`P2PStream`] after the
/// `Hello` handshake is completed.
#[pin_project]
#[derive(Debug)]
pub struct UnauthedP2PStream<S> {
    #[pin]
    inner: S,
    /// Maximum size of an uncompressed message payload, carried into the [`P2PStream`].
    max_payload_size: usize,
}

impl<S> UnauthedP2PStream<S> {
    /// Create a new `UnauthedP2PStream` from a type `S` which implements `Stream` and `Sink`.
    pub const fn new(inner: S) -> Self {
        Self { inner, max_payload_size: MAX_PAYLOAD_SIZE }
    }

    /// Sets the maximum size of an uncompressed message payload, which defaults to
    /// [`MAX_PAYLOAD_SIZE`].
    ///
    /// The limit applies to the handshake and to every message of the [`P2PStream`] it yields, in
    /// both directions.
    pub const fn with_max_payload_size(mut self, max_payload_size: usize) -> Self {
        self.max_payload_size = max_payload_size;
        self
    }

    /// Returns a reference to the inner stream.
    pub const fn inner(&self) -> &S {
        &self.inner
    }
}

impl<S> UnauthedP2PStream<S>
where
    S: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin,
{
    /// Consumes the `UnauthedP2PStream` and returns a `P2PStream` after the `Hello` handshake is
    /// completed successfully. This also returns the `Hello` message sent by the remote peer.
    pub async fn handshake(
        mut self,
        hello: HelloMessageWithProtocols,
    ) -> Result<(P2PStream<S>, HelloMessage), P2PStreamError> {
        // This stream always compresses messages with snappy, which needs `p2p` version 5
        // (EIP-706), so a lower local version fails here instead of being blamed on the peer.
        if hello.protocol_version < ProtocolVersion::V5 {
            return Err(P2PStreamError::HandshakeError(
                P2PHandshakeError::UnsupportedLocalProtocolVersion(hello.protocol_version),
            ))
        }

        trace!(?hello, "sending p2p hello to peer");

        // send our hello message with the Sink
        self.inner.send(alloy_rlp::encode(P2PMessage::Hello(hello.message())).into()).await?;

        let first_message_bytes =
            reth_concurrency::_async::time::timeout(HANDSHAKE_TIMEOUT, self.inner.next())
                .await
                .or(Err(P2PStreamError::HandshakeError(P2PHandshakeError::Timeout)))?
                .ok_or(P2PStreamError::HandshakeError(P2PHandshakeError::NoResponse))??;

        // Check that the uncompressed message length does not exceed the max payload size.
        // Note: The first message (Hello/Disconnect) is not snappy compressed. We will check the
        // decompressed length again for subsequent messages after the handshake.
        if first_message_bytes.len() > self.max_payload_size {
            return Err(P2PStreamError::MessageTooBig {
                message_size: first_message_bytes.len(),
                max_size: self.max_payload_size,
            })
        }

        // The first message sent MUST be a hello OR disconnect message
        //
        // If the first message is a disconnect message, we should not decode using
        // Decodable::decode, because the first message (either Disconnect or Hello) is not snappy
        // compressed, and the Decodable implementation assumes that non-hello messages are snappy
        // compressed.
        let their_hello = match P2PMessage::decode(&mut &first_message_bytes[..]) {
            Ok(P2PMessage::Hello(hello)) => Ok(hello),
            Ok(P2PMessage::Disconnect(reason)) => {
                if matches!(reason, DisconnectReason::TooManyPeers) {
                    // Too many peers is a very common disconnect reason that spams the DEBUG logs
                    trace!(%reason, "Disconnected by peer during handshake");
                } else {
                    debug!(%reason, "Disconnected by peer during handshake");
                };
                counter!("p2pstream.disconnected_errors").increment(1);
                Err(P2PStreamError::HandshakeError(P2PHandshakeError::Disconnected(reason)))
            }
            Err(err) => {
                debug!(
                    %err,
                    len = first_message_bytes.len(),
                    msg = %hex::encode(log_prefix(&first_message_bytes)),
                    "Failed to decode first message from peer"
                );
                Err(P2PStreamError::HandshakeError(err.into()))
            }
            Ok(msg) => {
                debug!(?msg, "expected hello message but received another message");
                Err(P2PStreamError::HandshakeError(P2PHandshakeError::NonHelloMessageInHandshake))
            }
        }?;

        trace!(
            hello=?their_hello,
            "validating incoming p2p hello from peer"
        );

        // The devp2p spec requires ignoring any difference in the `p2p` protocol version for
        // forward compatibility, but this stream cannot mimic a peer below version 5.
        if their_hello.protocol_version < ProtocolVersion::V5 {
            // send a disconnect message notifying the peer of the protocol version mismatch, best
            // effort: the peer may already have reset the connection, and the rejection must
            // still be returned.
            if let Err(err) =
                self.send_disconnect(DisconnectReason::IncompatibleP2PProtocolVersion).await
            {
                trace!(%err, "failed to disconnect rejected peer");
            }
            return Err(P2PStreamError::MismatchedProtocolVersion(GotExpected {
                got: their_hello.protocol_version,
                expected: hello.protocol_version,
            }))
        }

        // determine shared capabilities (currently returns only one capability)
        let capability_res =
            SharedCapabilities::try_new(hello.protocols, their_hello.capabilities.clone());

        let shared_capability = match capability_res {
            Err(err) => {
                // we don't share any capabilities, send a disconnect message (best effort).
                if let Err(err) = self.send_disconnect(DisconnectReason::UselessPeer).await {
                    trace!(%err, "failed to disconnect rejected peer");
                }
                Err(err)
            }
            Ok(cap) => Ok(cap),
        }?;

        let mut stream = P2PStream::new(self.inner, shared_capability);
        stream.set_max_payload_size(self.max_payload_size);

        Ok((stream, their_hello))
    }
}

impl<S> UnauthedP2PStream<S>
where
    S: Sink<Bytes, Error = io::Error> + Unpin,
{
    /// Send a disconnect message during the handshake. This is sent without snappy compression.
    pub async fn send_disconnect(
        &mut self,
        reason: DisconnectReason,
    ) -> Result<(), P2PStreamError> {
        trace!(
            %reason,
            "Sending disconnect message during the handshake",
        );
        self.inner
            .send(Bytes::from(alloy_rlp::encode(P2PMessage::Disconnect(reason))))
            .await
            .map_err(P2PStreamError::Io)
    }
}

impl<S> CanDisconnect<Bytes> for P2PStream<S>
where
    S: Sink<Bytes, Error = io::Error> + Unpin + Send + Sync,
{
    fn disconnect(
        &mut self,
        reason: DisconnectReason,
    ) -> Pin<Box<dyn Future<Output = Result<(), P2PStreamError>> + Send + '_>> {
        Box::pin(async move { self.disconnect(reason).await })
    }
}

/// A `P2PStream` wraps over any `Stream` that yields bytes and makes it compatible with `p2p`
/// protocol messages.
///
/// This stream supports multiple shared capabilities, that were negotiated during the handshake.
///
/// ### Message-ID based multiplexing
///
/// > Each capability is given as much of the message-ID space as it needs. All such capabilities
/// > must statically specify how many message IDs they require. On connection and reception of the
/// > Hello message, both peers have equivalent information about what capabilities they share
/// > (including versions) and are able to form consensus over the composition of message ID space.
///
/// > Message IDs are assumed to be compact from ID 0x10 onwards (0x00-0x0f is reserved for the
/// > "p2p" capability) and given to each shared (equal-version, equal-name) capability in
/// > alphabetic order. Capability names are case-sensitive. Capabilities which are not shared are
/// > ignored. If multiple versions are shared of the same (equal name) capability, the numerically
/// > highest wins, others are ignored.
///
/// See also <https://github.com/ethereum/devp2p/blob/master/rlpx.md#message-id-based-multiplexing>
///
/// This stream emits _non-empty_ Bytes that start with the normalized message id, so that the first
/// byte of each message starts from 0. If this stream only supports a single capability, for
/// example `eth` then the first byte of each message will match
/// [EthMessageID](reth_eth_wire_types::message::EthMessageID).
///
/// ### Sink behavior
///
/// The [`Sink`] impl batches writes: queued messages are drained into the underlying sink
/// unflushed, and the caller is responsible for driving [`Sink::poll_flush`] to deliver them to
/// the wire. Queued `p2p` control messages (ping/pong/disconnect) are the exception: they force a
/// flush from [`Sink::poll_ready`]. Keepalive pings are generated in `poll_ready`, so the sink
/// half must be polled regularly even if the caller has nothing to send.
#[pin_project]
#[derive(Debug)]
pub struct P2PStream<S> {
    #[pin]
    inner: S,

    /// The snappy encoder used for compressing outgoing messages
    encoder: snap::raw::Encoder,

    /// Reusable scratch buffer for compressing outgoing messages, see [`compress_frame`].
    ///
    /// Grow-only and capped at [`MAX_COMPRESS_SCRATCH_SIZE`]; kept fully initialized, so
    /// zero-initialization is only paid when the buffer grows and each message only copies out
    /// the exact compressed size instead of zeroing a worst-case sized buffer per message.
    compress_scratch: Vec<u8>,

    /// The snappy decoder used for decompressing incoming messages
    decoder: snap::raw::Decoder,

    /// The state machine used for keeping track of the peer's ping status.
    pinger: Pinger,

    /// Per-connection limit for incoming ping bursts.
    ping_token_bucket: PingTokenBucket,

    /// The supported capability for this stream.
    shared_capabilities: SharedCapabilities,

    /// Explicit frame limits registered by installed subprotocol handlers.
    inbound_protocol_limits: Vec<InboundProtocolLimit>,

    /// Maximum size of an uncompressed message payload, in both directions.
    max_payload_size: usize,

    /// Outgoing messages buffered for sending to the underlying stream.
    outgoing_messages: VecDeque<Bytes>,

    /// Maximum number of messages that we can buffer here before the [Sink] impl returns
    /// [`Poll::Pending`].
    outgoing_message_buffer_capacity: usize,

    /// Whether this stream is currently in the process of disconnecting by sending a disconnect
    /// message.
    disconnecting: bool,

    /// Whether the underlying sink has accepted messages that still need to be flushed.
    needs_flush: bool,

    /// Whether a queued p2p control message needs to be flushed even if no subprotocol messages
    /// are sent by the caller.
    needs_control_flush: bool,
}

impl<S> P2PStream<S> {
    /// Create a new [`P2PStream`] from the provided stream.
    /// New [`P2PStream`]s are assumed to have completed the `p2p` handshake successfully and are
    /// ready to send and receive subprotocol messages.
    pub fn new(inner: S, shared_capabilities: SharedCapabilities) -> Self {
        Self {
            inner,
            encoder: snap::raw::Encoder::new(),
            compress_scratch: Vec::new(),
            decoder: snap::raw::Decoder::new(),
            pinger: Pinger::new(PING_INTERVAL, PING_TIMEOUT),
            ping_token_bucket: PingTokenBucket::new(Instant::now()),
            shared_capabilities,
            inbound_protocol_limits: Vec::new(),
            max_payload_size: MAX_PAYLOAD_SIZE,
            outgoing_messages: VecDeque::new(),
            outgoing_message_buffer_capacity: MAX_P2P_CAPACITY,
            disconnecting: false,
            needs_flush: false,
            needs_control_flush: false,
        }
    }

    /// Returns a reference to the inner stream.
    pub const fn inner(&self) -> &S {
        &self.inner
    }

    /// Sets a custom outgoing message buffer capacity.
    ///
    /// # Panics
    ///
    /// If the provided capacity is `0`.
    pub const fn set_outgoing_message_buffer_capacity(&mut self, capacity: usize) {
        assert!(capacity != 0);
        self.outgoing_message_buffer_capacity = capacity;
    }

    /// Sets the maximum size of an uncompressed message payload, which defaults to
    /// [`MAX_PAYLOAD_SIZE`]. It applies to both incoming and outgoing messages.
    pub const fn set_max_payload_size(&mut self, max_payload_size: usize) {
        self.max_payload_size = max_payload_size;
    }

    /// Returns the shared capabilities for this stream.
    ///
    /// This includes all the shared capabilities that were negotiated during the handshake and
    /// their offsets based on the number of messages of each capability.
    pub const fn shared_capabilities(&self) -> &SharedCapabilities {
        &self.shared_capabilities
    }

    pub(crate) fn set_protocol_ingress_limits(
        &mut self,
        capability: &crate::capability::SharedCapability,
        limits: ProtocolIngressLimits,
    ) {
        let Some(max_frame_bytes) = limits.max_frame_bytes() else { return };
        if capability.num_messages() == 0 {
            return
        }

        let start = capability.message_id_offset();
        let end = u16::from(start) + u16::from(capability.num_messages());
        let configured = InboundProtocolLimit {
            capability: capability.capability().into_owned(),
            start,
            end,
            max_frame_bytes,
        };

        if let Some(current) = self
            .inbound_protocol_limits
            .iter_mut()
            .find(|current| current.capability == configured.capability)
        {
            *current = configured;
        } else {
            self.inbound_protocol_limits.push(configured);
        }
    }

    /// Rejects `eth` frames larger than `max_message_size` before they are decompressed, instead of
    /// after, when the `eth` codec checks the same limit.
    pub fn set_eth_max_message_size(&mut self, max_message_size: usize) {
        // Frames always hold the id byte, so a zero limit still rejects every non-empty payload.
        if let Ok(eth) = self.shared_capabilities.eth().cloned() {
            let limits = ProtocolIngressLimits::new(max_message_size.max(1));
            self.set_protocol_ingress_limits(&eth, limits);
        }
    }

    fn inbound_protocol_limit(&self, message_id: u8) -> Option<&InboundProtocolLimit> {
        self.inbound_protocol_limits.iter().find(|limit| limit.contains(message_id))
    }

    /// Returns `true` if the stream has outgoing capacity.
    fn has_outgoing_capacity(&self) -> bool {
        self.outgoing_messages.len() < self.outgoing_message_buffer_capacity
    }

    /// Queues in a _snappy_ encoded [`P2PMessage::Pong`] message.
    fn send_pong(&mut self) {
        self.outgoing_messages.push_back(Bytes::from_static(SNAPPY_PONG_MESSAGE));
        self.needs_control_flush = true;
    }

    /// Queues in a _snappy_ encoded [`P2PMessage::Ping`] message.
    pub fn send_ping(&mut self) {
        self.outgoing_messages.push_back(Bytes::from_static(SNAPPY_PING_MESSAGE));
        self.needs_control_flush = true;
    }

    /// Returns whether the local keepalive timed out waiting for a pong.
    pub const fn ping_timed_out(&self) -> bool {
        matches!(self.pinger.state(), PingState::TimedOut)
    }
}

/// Per-connection bucket that restores one incoming ping token per second.
#[derive(Debug)]
struct PingTokenBucket {
    tokens: u8,
    last_refill: Instant,
}

impl PingTokenBucket {
    const fn new(now: Instant) -> Self {
        Self { tokens: PING_TOKEN_BUCKET_CAPACITY, last_refill: now }
    }

    fn try_take(&mut self, now: Instant) -> bool {
        let refill = now.saturating_duration_since(self.last_refill).as_secs();
        if refill > 0 {
            self.tokens = u64::from(self.tokens)
                .saturating_add(refill)
                .min(u64::from(PING_TOKEN_BUCKET_CAPACITY)) as u8;
            self.last_refill += Duration::from_secs(refill);
        }

        if self.tokens == 0 {
            return false
        }

        if self.tokens == PING_TOKEN_BUCKET_CAPACITY {
            self.last_refill = now;
        }
        self.tokens -= 1;
        true
    }
}

#[derive(Debug)]
struct InboundProtocolLimit {
    capability: crate::Capability,
    start: u8,
    end: u16,
    max_frame_bytes: usize,
}

impl InboundProtocolLimit {
    const fn contains(&self, message_id: u8) -> bool {
        message_id >= self.start && (message_id as u16) < self.end
    }
}

/// Gracefully disconnects the connection by sending a disconnect message and stop reading new
/// messages.
pub trait DisconnectP2P {
    /// Starts to gracefully disconnect.
    fn start_disconnect(&mut self, reason: DisconnectReason) -> Result<(), P2PStreamError>;

    /// Returns `true` if the connection is about to disconnect.
    fn is_disconnecting(&self) -> bool;
}

impl<S> DisconnectP2P for P2PStream<S> {
    /// Starts to gracefully disconnect the connection by sending a Disconnect message and stop
    /// reading new messages.
    ///
    /// Once disconnect process has started, the [`Stream`] will terminate immediately.
    ///
    /// # Errors
    ///
    /// Returns an error only if the message fails to compress.
    fn start_disconnect(&mut self, reason: DisconnectReason) -> Result<(), P2PStreamError> {
        // clear any buffered messages and queue in
        self.outgoing_messages.clear();
        let disconnect = P2PMessage::Disconnect(reason);
        let buf = alloy_rlp::encode(&disconnect);

        // we do not add the capability offset because the disconnect message is a `p2p` reserved
        // message
        let compressed =
            compress_frame(&mut self.encoder, &mut self.compress_scratch, buf[0], &buf[1..])
                .map_err(|err| {
                    debug!(
                        %err,
                        msg=%hex::encode(&buf[1..]),
                        "error compressing disconnect"
                    );
                    err
                })?;

        self.outgoing_messages.push_back(compressed);
        self.needs_control_flush = true;
        self.disconnecting = true;
        Ok(())
    }

    fn is_disconnecting(&self) -> bool {
        self.disconnecting
    }
}

impl<S> P2PStream<S>
where
    S: Sink<Bytes, Error = io::Error> + Unpin + Send,
{
    /// Disconnects the connection by sending a disconnect message.
    ///
    /// This future resolves once the disconnect message has been sent and the stream has been
    /// closed.
    pub async fn disconnect(&mut self, reason: DisconnectReason) -> Result<(), P2PStreamError> {
        self.start_disconnect(reason)?;
        self.close().await
    }
}

impl<S> P2PStream<S>
where
    S: Sink<Bytes, Error = io::Error> + Unpin,
{
    /// Drains queued p2p frames into the underlying sink without flushing the underlying sink.
    fn poll_drain_outgoing(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), P2PStreamError>> {
        let mut this = self.as_mut().project();
        while !this.outgoing_messages.is_empty() {
            ready!(this.inner.as_mut().poll_ready(cx))?;
            let message = this.outgoing_messages.pop_front().expect("checked non-empty");
            this.inner.as_mut().start_send(message)?;
            *this.needs_flush = true;
        }

        Poll::Ready(Ok(()))
    }
}

// S must also be `Sink` because we need to be able to respond with ping messages to follow the
// protocol
impl<S> Stream for P2PStream<S>
where
    S: Stream<Item = io::Result<BytesMut>> + Sink<Bytes, Error = io::Error> + Unpin,
{
    type Item = Result<BytesMut, P2PStreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.disconnecting {
            // if disconnecting, stop reading messages
            return Poll::Ready(None)
        }

        let mut ping_batch_time = None;

        // we should loop here to ensure we don't return Poll::Pending if we have a message to
        // return behind any pings we need to respond to
        while let Poll::Ready(res) = this.inner.poll_next_unpin(cx) {
            let bytes = match res {
                Some(Ok(bytes)) => bytes,
                Some(Err(err)) => return Poll::Ready(Some(Err(err.into()))),
                None => return Poll::Ready(None),
            };

            if bytes.is_empty() {
                // empty messages are not allowed
                return Poll::Ready(Some(Err(P2PStreamError::EmptyProtocolMessage)))
            }

            // first decode disconnect reasons, because they can be encoded in a variety of forms
            // over the wire, in both snappy compressed and uncompressed forms.
            //
            // see: [crate::disconnect::tests::test_decode_known_reasons]
            let id = bytes[0];
            if id == P2PMessageID::Disconnect as u8 {
                // We can't handle the error here because disconnect reasons are encoded as both:
                // * snappy compressed, AND
                // * uncompressed
                // over the network.
                //
                // If the decoding succeeds, we already checked the id and know this is a
                // disconnect message, so we can return with the reason.
                //
                // If the decoding fails, we continue, and will attempt to decode it again if the
                // message is snappy compressed. Failure handling in that step is the primary point
                // where an error is returned if the disconnect reason is malformed.
                if let Ok(reason) = DisconnectReason::decode(&mut &bytes[1..]) {
                    return Poll::Ready(Some(Err(P2PStreamError::Disconnected(reason))))
                }
            }

            if id == P2PMessageID::Ping as u8 || id == P2PMessageID::Pong as u8 {
                validate_ping_pong_payload(&mut this.decoder, id, &bytes[1..])?;

                if id == P2PMessageID::Ping as u8 {
                    // Use the timestamp of the first ping for every ping in this poll, so buffered
                    // pings form one burst. The tradeoff is that a poll that takes more than one
                    // second can reject a later ping. Considered acceptable.
                    let now = *ping_batch_time.get_or_insert_with(Instant::now);
                    if !this.ping_token_bucket.try_take(now) {
                        return Poll::Ready(Some(Err(P2PStreamError::TooManyPings)))
                    }

                    trace!("Received Ping, Sending Pong");
                    this.send_pong();
                    // This is required because the `Sink` may not be polled externally, and if
                    // that happens, the pong will never be sent.
                    cx.waker().wake_by_ref();
                } else {
                    // if we were waiting for a pong, this will reset the pinger state
                    this.pinger.on_pong()?;
                }
                continue
            }

            // Hello and the unassigned reserved ids are rejected whatever their payload, so reject
            // them before allocating and decompressing a payload of the peer-advertised size.
            if id == P2PMessageID::Hello as u8 {
                return Poll::Ready(Some(Err(P2PStreamError::HandshakeError(
                    P2PHandshakeError::HelloNotInHandshake,
                ))))
            }
            if id > MAX_P2P_MESSAGE_ID && id <= MAX_RESERVED_MESSAGE_ID {
                return Poll::Ready(Some(Err(P2PStreamError::UnknownReservedMessageId(id))))
            }

            if id > MAX_RESERVED_MESSAGE_ID && this.shared_capabilities.find_by_offset(id).is_none()
            {
                return Poll::Ready(Some(Err(P2PStreamError::UnknownSubprotocolMessageId(id))))
            }

            // first check that the compressed message length does not exceed the max
            // payload size
            let decompressed_len = snap::raw::decompress_len(&bytes[1..])?;
            if decompressed_len > this.max_payload_size {
                return Poll::Ready(Some(Err(P2PStreamError::MessageTooBig {
                    message_size: decompressed_len,
                    max_size: this.max_payload_size,
                })))
            }

            if id == P2PMessageID::Disconnect as u8 &&
                decompressed_len > MAX_DISCONNECT_PAYLOAD_SIZE
            {
                return Poll::Ready(Some(Err(P2PStreamError::MessageTooBig {
                    message_size: decompressed_len,
                    max_size: MAX_DISCONNECT_PAYLOAD_SIZE,
                })))
            }

            let frame_len = decompressed_len + 1;
            if let Some(limit) = this.inbound_protocol_limit(id) &&
                frame_len > limit.max_frame_bytes
            {
                counter!("p2pstream.subprotocol_message_too_big").increment(1);
                return Poll::Ready(Some(Err(P2PStreamError::SubprotocolMessageTooBig {
                    capability: limit.capability.clone(),
                    message_size: frame_len,
                    max_size: limit.max_frame_bytes,
                })))
            }

            // create a buffer to hold the decompressed message, adding a byte to the length for
            // the message ID byte, which is the first byte in this buffer
            let mut decompress_buf = BytesMut::zeroed(frame_len);

            // each message following a successful handshake is compressed with snappy, so we need
            // to decompress the message before we can decode it.
            this.decoder.decompress(&bytes[1..], &mut decompress_buf[1..]).map_err(|err| {
                debug!(
                    %err,
                    len = bytes.len() - 1,
                    msg = %hex::encode(log_prefix(&bytes[1..])),
                    "error decompressing p2p message"
                );
                err
            })?;

            match id {
                _ if id == P2PMessageID::Disconnect as u8 => {
                    // At this point, the `decompress_buf` contains the snappy decompressed
                    // disconnect message.
                    //
                    // It's possible we already tried to RLP decode this, but it was snappy
                    // compressed, so we need to RLP decode it again.
                    let reason = DisconnectReason::decode(&mut &decompress_buf[1..]).inspect_err(|err| {
                        debug!(
                            %err, msg=%hex::encode(&decompress_buf[1..]), "Failed to decode disconnect message from peer"
                        );
                    })?;
                    return Poll::Ready(Some(Err(P2PStreamError::Disconnected(reason))))
                }
                _ => {
                    // we have received a message that is outside the `p2p` reserved message space,
                    // so it is a subprotocol message.

                    // Peers must be able to identify messages meant for different subprotocols
                    // using a single message ID byte, and those messages must be distinct from the
                    // lower-level `p2p` messages.
                    //
                    // To ensure that messages for subprotocols are distinct from messages meant
                    // for the `p2p` capability, message IDs 0x00 - 0x0f are reserved for `p2p`
                    // messages, so subprotocol messages must have an ID of 0x10 or higher.
                    //
                    // To ensure that messages for two different capabilities are distinct from
                    // each other, all shared capabilities are first ordered lexicographically.
                    // Message IDs are then reserved in this order, starting at 0x10, reserving a
                    // message ID for each message the capability supports.
                    //
                    // For example, if the shared capabilities are `eth/67` (containing 10
                    // messages), and "qrs/65" (containing 8 messages):
                    //
                    //  * The special case of `p2p`: `p2p` is reserved message IDs 0x00 - 0x0f.
                    //  * `eth/67` is reserved message IDs 0x10 - 0x19.
                    //  * `qrs/65` is reserved message IDs 0x1a - 0x21.
                    //
                    decompress_buf[0] = bytes[0] - MAX_RESERVED_MESSAGE_ID - 1;

                    return Poll::Ready(Some(Ok(decompress_buf)))
                }
            }
        }

        Poll::Pending
    }
}

/// Returns the prefix of a peer message that is included in debug logs.
pub(crate) fn log_prefix(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.len().min(MAX_LOGGED_PAYLOAD_SIZE)]
}

/// Validates a compressed Ping or Pong payload without allocating from its advertised size.
fn validate_ping_pong_payload(
    decoder: &mut snap::raw::Decoder,
    message_id: u8,
    compressed_payload: &[u8],
) -> Result<(), P2PStreamError> {
    if snap::raw::decompress_len(compressed_payload)? != 1 {
        return Err(P2PStreamError::InvalidPingPongPayload(message_id))
    }

    let mut payload = [0u8; 1];
    decoder.decompress(compressed_payload, &mut payload)?;
    if payload != [EMPTY_LIST_CODE] {
        return Err(P2PStreamError::InvalidPingPongPayload(message_id))
    }

    Ok(())
}

impl<S> Sink<Bytes> for P2PStream<S>
where
    S: Sink<Bytes, Error = io::Error> + Unpin,
{
    type Error = P2PStreamError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.as_mut().get_mut();

        // Poll the pinger to determine if we should send a ping; `send_ping` and
        // `start_disconnect` set `needs_control_flush`.
        match this.pinger.poll_ping(cx) {
            Poll::Pending => {}
            Poll::Ready(Ok(PingerEvent::Ping)) => {
                this.send_ping();
            }
            Poll::Ready(Ok(PingerEvent::Timeout) | Err(_)) => {
                this.start_disconnect(DisconnectReason::PingTimeout)?;
            }
        }

        // Control messages (ping/pong/disconnect) must reach the wire even if the caller never
        // sends a message, so they force a flush. Subprotocol messages are only drained into the
        // underlying sink (unflushed) once the buffer is full; the caller is responsible for
        // flushing the batch via `poll_flush`.
        if self.needs_control_flush {
            ready!(self.as_mut().poll_flush(cx))?;
        } else if !self.has_outgoing_capacity() {
            ready!(self.as_mut().poll_drain_outgoing(cx))?;
        }

        // both branches above fully drain the queue, and an empty queue always has capacity
        debug_assert!(self.has_outgoing_capacity());
        Poll::Ready(Ok(()))
    }

    fn start_send(self: Pin<&mut Self>, item: Bytes) -> Result<(), Self::Error> {
        if item.len() > self.max_payload_size {
            return Err(P2PStreamError::MessageTooBig {
                message_size: item.len(),
                max_size: self.max_payload_size,
            })
        }

        if item.is_empty() {
            // empty messages are not allowed
            return Err(P2PStreamError::EmptyProtocolMessage)
        }

        // ensure we have free capacity
        if !self.has_outgoing_capacity() {
            return Err(P2PStreamError::SendBufferFull)
        }

        let this = self.project();

        // all messages sent in this stream are subprotocol messages, so we need to switch the
        // message id based on the offset
        let compressed = compress_frame(
            this.encoder,
            this.compress_scratch,
            item[0] + MAX_RESERVED_MESSAGE_ID + 1,
            &item[1..],
        )
        .map_err(|err| {
            debug!(
                %err,
                msg=%hex::encode(&item[1..]),
                "error compressing p2p message"
            );
            err
        })?;
        this.outgoing_messages.push_back(compressed);

        Ok(())
    }

    /// Returns `Poll::Ready(Ok(()))` when no buffered items remain.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.as_mut().poll_drain_outgoing(cx))?;

        let mut this = self.project();

        if *this.needs_flush {
            ready!(this.inner.as_mut().poll_flush(cx))?;
            *this.needs_flush = false;
        }
        *this.needs_control_flush = false;

        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.as_mut().poll_flush(cx))?;
        ready!(self.project().inner.poll_close(cx))?;

        Poll::Ready(Ok(()))
    }
}

/// This represents only the reserved `p2p` subprotocol messages.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub enum P2PMessage {
    /// The first packet sent over the connection, and sent once by both sides.
    Hello(HelloMessage),

    /// Inform the peer that a disconnection is imminent; if received, a peer should disconnect
    /// immediately.
    Disconnect(DisconnectReason),

    /// Requests an immediate reply of [`P2PMessage::Pong`] from the peer.
    Ping,

    /// Reply to the peer's [`P2PMessage::Ping`] packet.
    Pong,
}

impl P2PMessage {
    /// Gets the [`P2PMessageID`] for the given message.
    pub const fn message_id(&self) -> P2PMessageID {
        match self {
            Self::Hello(_) => P2PMessageID::Hello,
            Self::Disconnect(_) => P2PMessageID::Disconnect,
            Self::Ping => P2PMessageID::Ping,
            Self::Pong => P2PMessageID::Pong,
        }
    }
}

impl Encodable for P2PMessage {
    /// The [`Encodable`] implementation for [`P2PMessage::Ping`] and [`P2PMessage::Pong`] encodes
    /// the message as RLP, and prepends a snappy header to the RLP bytes for all variants except
    /// the [`P2PMessage::Hello`] variant, because the hello message is never compressed in the
    /// `p2p` subprotocol.
    fn encode(&self, out: &mut dyn BufMut) {
        (self.message_id() as u8).encode(out);
        match self {
            Self::Hello(msg) => msg.encode(out),
            Self::Disconnect(msg) => msg.encode(out),
            Self::Ping => {
                // Ping payload is _always_ snappy encoded
                out.put_slice(SNAPPY_EMPTY_LIST_PAYLOAD);
            }
            Self::Pong => {
                // Pong payload is _always_ snappy encoded
                out.put_slice(SNAPPY_EMPTY_LIST_PAYLOAD);
            }
        }
    }

    fn length(&self) -> usize {
        let payload_len = match self {
            Self::Hello(msg) => msg.length(),
            Self::Disconnect(msg) => msg.length(),
            // snappy encoded empty RLP list payload
            Self::Ping | Self::Pong => SNAPPY_EMPTY_LIST_PAYLOAD.len(),
        };
        payload_len + 1 // (1 for length of p2p message id)
    }
}

impl Decodable for P2PMessage {
    /// The [`Decodable`] implementation for [`P2PMessage`] assumes that each of the message
    /// variants are snappy compressed, except for the [`P2PMessage::Hello`] variant since the
    /// hello message is never compressed in the `p2p` subprotocol.
    ///
    /// The [`Decodable`] implementation for [`P2PMessage::Ping`] and [`P2PMessage::Pong`] expects
    /// a snappy encoded payload, see [`Encodable`] implementation.
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        /// Removes the snappy prefix from the Ping/Pong buffer
        fn advance_snappy_ping_pong_payload(buf: &mut &[u8]) -> alloy_rlp::Result<()> {
            if buf.len() < 3 {
                return Err(RlpError::InputTooShort)
            }
            if buf[..3] != [0x01, 0x00, EMPTY_LIST_CODE] {
                return Err(RlpError::Custom("expected snappy payload"))
            }
            buf.advance(3);
            Ok(())
        }

        let message_id = u8::decode(&mut &buf[..])?;
        let id = P2PMessageID::try_from(message_id)
            .or(Err(RlpError::Custom("unknown p2p message id")))?;
        buf.advance(1);
        match id {
            P2PMessageID::Hello => Ok(Self::Hello(HelloMessage::decode(buf)?)),
            P2PMessageID::Disconnect => Ok(Self::Disconnect(DisconnectReason::decode(buf)?)),
            P2PMessageID::Ping => {
                advance_snappy_ping_pong_payload(buf)?;
                Ok(Self::Ping)
            }
            P2PMessageID::Pong => {
                advance_snappy_ping_pong_payload(buf)?;
                Ok(Self::Pong)
            }
        }
    }
}

/// Message IDs for `p2p` subprotocol messages.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum P2PMessageID {
    /// Message ID for the [`P2PMessage::Hello`] message.
    Hello = 0x00,

    /// Message ID for the [`P2PMessage::Disconnect`] message.
    Disconnect = 0x01,

    /// Message ID for the [`P2PMessage::Ping`] message.
    Ping = 0x02,

    /// Message ID for the [`P2PMessage::Pong`] message.
    Pong = 0x03,
}

impl From<P2PMessage> for P2PMessageID {
    fn from(msg: P2PMessage) -> Self {
        match msg {
            P2PMessage::Hello(_) => Self::Hello,
            P2PMessage::Disconnect(_) => Self::Disconnect,
            P2PMessage::Ping => Self::Ping,
            P2PMessage::Pong => Self::Pong,
        }
    }
}

impl TryFrom<u8> for P2PMessageID {
    type Error = P2PStreamError;

    fn try_from(id: u8) -> Result<Self, Self::Error> {
        match id {
            0x00 => Ok(Self::Hello),
            0x01 => Ok(Self::Disconnect),
            0x02 => Ok(Self::Ping),
            0x03 => Ok(Self::Pong),
            _ => Err(P2PStreamError::UnknownReservedMessageId(id)),
        }
    }
}

/// Snappy-compresses an id-prefixed `p2p` message payload into a frame carrying the given wire
/// message id.
///
/// Frames whose worst-case compressed size fits within [`MAX_COMPRESS_SCRATCH_SIZE`] are
/// compressed through the reusable `scratch` buffer and copied out at their exact size; larger
/// frames use a one-off allocation, see [`MAX_COMPRESS_SCRATCH_SIZE`].
fn compress_frame(
    encoder: &mut snap::raw::Encoder,
    scratch: &mut Vec<u8>,
    wire_id: u8,
    payload: &[u8],
) -> Result<Bytes, snap::Error> {
    let needed = 1 + snap::raw::max_compress_len(payload.len());

    if needed > MAX_COMPRESS_SCRATCH_SIZE {
        let mut compressed = vec![0u8; needed];
        let compressed_size = encoder.compress(payload, &mut compressed[1..])?;
        compressed[0] = wire_id;
        compressed.truncate(compressed_size + 1);
        return Ok(compressed.into())
    }

    if scratch.len() < needed {
        scratch.resize(needed, 0);
    }
    let compressed_size = encoder.compress(payload, &mut scratch[1..])?;
    scratch[0] = wire_id;
    Ok(Bytes::copy_from_slice(&scratch[..compressed_size + 1]))
}

/// Returns the largest `RLPx` frame body that carries a `p2p` message whose uncompressed payload
/// is at most `max_payload_size`: the message id followed by the worst-case snappy encoding of the
/// payload.
///
/// Returns [`usize::MAX`] if snappy cannot compress a payload of `max_payload_size` bytes, which
/// leaves the limit to the `RLPx` frame header.
pub fn max_frame_size_for_payload(max_payload_size: usize) -> usize {
    match snap::raw::max_compress_len(max_payload_size) {
        // Snappy reports inputs too large to compress with a zero length.
        0 => usize::MAX,
        len => len + 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        capability::SharedCapability,
        protocol::Protocol,
        test_utils::{eth_hello, reset::ResetAfterReply},
        Capability, EthVersion,
    };
    use alloy_rlp::RlpEncodable;
    use futures::task::noop_waker_ref;
    use rand::Rng;
    use reth_network_peers::PeerId;
    use test_case::test_case;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::codec::Decoder;

    /// A sink that records started frames and counts flushes, to observe batching behavior.
    #[derive(Default)]
    struct FlushCountingTransport {
        incoming: VecDeque<io::Result<BytesMut>>,
        sent: Vec<Bytes>,
        flushes: usize,
    }

    #[derive(Default)]
    struct InboundTransport {
        incoming: VecDeque<BytesMut>,
    }

    impl Stream for InboundTransport {
        type Item = io::Result<BytesMut>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Ready(self.incoming.pop_front().map(Ok))
        }
    }

    impl Sink<Bytes> for InboundTransport {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, _item: Bytes) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for FlushCountingTransport {
        type Item = io::Result<BytesMut>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            match self.incoming.pop_front() {
                Some(item) => Poll::Ready(Some(item)),
                None => Poll::Pending,
            }
        }
    }

    impl Sink<Bytes> for FlushCountingTransport {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, item: Bytes) -> Result<(), Self::Error> {
            self.sent.push(item);
            Ok(())
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            self.flushes += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn eth_shared_capabilities() -> SharedCapabilities {
        SharedCapabilities::try_new(vec![EthVersion::Eth68.into()], vec![Capability::eth_68()])
            .unwrap()
    }

    fn stream_with_incoming(frame: BytesMut) -> P2PStream<FlushCountingTransport> {
        let mut transport = FlushCountingTransport::default();
        transport.incoming.push_back(Ok(frame));
        P2PStream::new(transport, eth_shared_capabilities())
    }

    fn stream_with_incoming_pings(count: usize) -> P2PStream<FlushCountingTransport> {
        let mut transport = FlushCountingTransport::default();
        transport.incoming.extend((0..count).map(|_| Ok(BytesMut::from(SNAPPY_PING_MESSAGE))));
        P2PStream::new(transport, eth_shared_capabilities())
    }

    fn compressed_p2p_message(message_id: P2PMessageID, payload: &[u8]) -> BytesMut {
        let mut encoder = snap::raw::Encoder::new();
        let mut scratch = Vec::new();
        let message =
            compress_frame(&mut encoder, &mut scratch, message_id as u8, payload).unwrap();
        BytesMut::from(message.as_ref())
    }

    // Encodes the `eth_hello` hello with a raw `p2p` version.
    fn eth_hello_with_version(version: u8) -> Bytes {
        let hello = eth_hello().0.message();
        let mut out = BytesMut::new();
        (P2PMessageID::Hello as u8).encode(&mut out);
        RawHello {
            protocol_version: version,
            client_version: hello.client_version,
            capabilities: hello.capabilities,
            port: hello.port,
            id: hello.id,
        }
        .encode(&mut out);
        out.freeze()
    }

    // A hello with a raw `p2p` version, as `ProtocolVersion` stops at 5.
    #[derive(RlpEncodable)]
    struct RawHello {
        protocol_version: u8,
        client_version: String,
        capabilities: Vec<Capability>,
        port: u16,
        id: PeerId,
    }

    #[reth_concurrency::test]
    async fn rejects_ping_pong_with_oversized_payload_before_decompression() {
        const SIXTEEN_MIB_SNAPPY_HEADER: [u8; 4] = [0x80, 0x80, 0x80, 0x08];

        for message_id in [P2PMessageID::Ping, P2PMessageID::Pong] {
            let frame = BytesMut::from(
                [
                    message_id as u8,
                    SIXTEEN_MIB_SNAPPY_HEADER[0],
                    SIXTEEN_MIB_SNAPPY_HEADER[1],
                    SIXTEEN_MIB_SNAPPY_HEADER[2],
                    SIXTEEN_MIB_SNAPPY_HEADER[3],
                ]
                .as_slice(),
            );
            assert_eq!(snap::raw::decompress_len(&frame[1..]).unwrap(), MAX_PAYLOAD_SIZE);

            let mut stream = stream_with_incoming(frame);
            let waker = noop_waker_ref();
            let mut cx = Context::from_waker(waker);

            match Pin::new(&mut stream).poll_next(&mut cx) {
                Poll::Ready(Some(Err(P2PStreamError::InvalidPingPongPayload(id)))) => {
                    assert_eq!(id, message_id as u8)
                }
                result => panic!("unexpected poll result: {result:?}"),
            }
            assert!(stream.outgoing_messages.is_empty());
        }
    }

    #[reth_concurrency::test]
    async fn rejects_oversized_disconnect_before_decompression() {
        // A snappy header advertising a 16 MiB payload, with no compressed body behind it.
        let frame =
            BytesMut::from([P2PMessageID::Disconnect as u8, 0x80, 0x80, 0x80, 0x08].as_slice());
        let mut stream = stream_with_incoming(frame);

        assert!(matches!(
            stream.next().await.unwrap().unwrap_err(),
            P2PStreamError::MessageTooBig {
                message_size: MAX_PAYLOAD_SIZE,
                max_size: MAX_DISCONNECT_PAYLOAD_SIZE,
            }
        ));
    }

    #[reth_concurrency::test]
    async fn rejects_hello_and_reserved_ids_before_decompression() {
        // Truncated snappy headers, so rejection can't depend on the payload. 0x00 is the raw
        // Hello id; an RLP-encoded Hello (0x80) is rejected earlier as an unknown subprotocol.
        let mut stream =
            stream_with_incoming(BytesMut::from([P2PMessageID::Hello as u8, 0x80].as_slice()));
        assert!(matches!(
            stream.next().await.unwrap().unwrap_err(),
            P2PStreamError::HandshakeError(P2PHandshakeError::HelloNotInHandshake)
        ));

        let mut stream =
            stream_with_incoming(BytesMut::from([MAX_RESERVED_MESSAGE_ID, 0x80].as_slice()));
        assert!(matches!(
            stream.next().await.unwrap().unwrap_err(),
            P2PStreamError::UnknownReservedMessageId(MAX_RESERVED_MESSAGE_ID)
        ));
    }

    #[reth_concurrency::test]
    async fn rejects_ping_pong_with_non_list_payload() {
        for message_id in [P2PMessageID::Ping, P2PMessageID::Pong] {
            let frame = compressed_p2p_message(message_id, &[alloy_rlp::EMPTY_STRING_CODE]);
            let mut stream = stream_with_incoming(frame);
            let waker = noop_waker_ref();
            let mut cx = Context::from_waker(waker);

            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut cx),
                Poll::Ready(Some(Err(P2PStreamError::InvalidPingPongPayload(id))))
                    if id == message_id as u8
            ));
            assert!(stream.outgoing_messages.is_empty());
        }
    }

    #[reth_concurrency::test]
    async fn accepts_ping_with_empty_list_payload() {
        let mut stream = stream_with_incoming(BytesMut::from(SNAPPY_PING_MESSAGE));
        let waker = noop_waker_ref();
        let mut cx = Context::from_waker(waker);

        assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
        assert_eq!(stream.outgoing_messages.len(), 1);
        assert_eq!(stream.outgoing_messages.front().unwrap().as_ref(), SNAPPY_PONG_MESSAGE);
    }

    #[reth_concurrency::test]
    fn ping_token_bucket_limits_bursts_and_refills() {
        let now = Instant::now();
        let mut bucket = PingTokenBucket::new(now);

        for _ in 0..PING_TOKEN_BUCKET_CAPACITY {
            assert!(bucket.try_take(now));
        }
        assert!(!bucket.try_take(now));

        let one_refill = now + Duration::from_secs(1);
        assert!(bucket.try_take(one_refill));
        assert!(!bucket.try_take(one_refill));

        // The extra half second checks that refill time accumulated while the bucket is full is
        // discarded. Otherwise, the next token could arrive less than one second after the burst.
        let full_refill = one_refill +
            Duration::from_secs(u64::from(PING_TOKEN_BUCKET_CAPACITY)) +
            Duration::from_millis(500);
        for _ in 0..PING_TOKEN_BUCKET_CAPACITY {
            assert!(bucket.try_take(full_refill));
        }
        assert!(!bucket.try_take(full_refill));
        assert!(!bucket.try_take(full_refill + Duration::from_millis(999)));
        assert!(bucket.try_take(full_refill + Duration::from_secs(1)));
    }

    #[reth_concurrency::test]
    async fn accepts_ping_burst_at_token_bucket_capacity() {
        let mut stream = stream_with_incoming_pings(usize::from(PING_TOKEN_BUCKET_CAPACITY));
        let waker = noop_waker_ref();
        let mut cx = Context::from_waker(waker);

        assert!(Pin::new(&mut stream).poll_next(&mut cx).is_pending());
        assert_eq!(stream.outgoing_messages.len(), usize::from(PING_TOKEN_BUCKET_CAPACITY));
    }

    #[reth_concurrency::test]
    async fn rejects_ping_burst_over_token_bucket_capacity() {
        let mut stream = stream_with_incoming_pings(usize::from(PING_TOKEN_BUCKET_CAPACITY) + 1);
        let waker = noop_waker_ref();
        let mut cx = Context::from_waker(waker);

        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Ready(Some(Err(P2PStreamError::TooManyPings)))
        ));
        assert_eq!(stream.outgoing_messages.len(), usize::from(PING_TOKEN_BUCKET_CAPACITY));
    }

    #[reth_concurrency::test]
    async fn rejects_subprotocol_frame_before_decompression_when_declared_size_exceeds_limit() {
        let cap = Capability::new_static("test", 1);
        let shared_capabilities =
            SharedCapabilities::try_new(vec![Protocol::new(cap.clone(), 1)], vec![cap.clone()])
                .unwrap();
        let shared_capability = shared_capabilities.find(&cap).unwrap().clone();
        let wire_id = shared_capability.message_id_offset();
        let mut encoder = snap::raw::Encoder::new();
        let mut scratch = Vec::new();
        let accepted = compress_frame(&mut encoder, &mut scratch, wire_id, &[0; 3]).unwrap();
        let oversized = compress_frame(&mut encoder, &mut scratch, wire_id, &[0; 4]).unwrap();
        let transport = InboundTransport {
            incoming: [accepted, oversized]
                .into_iter()
                .map(|frame| BytesMut::from(frame.as_ref()))
                .collect(),
        };
        let mut stream = P2PStream::new(transport, shared_capabilities);
        stream.set_protocol_ingress_limits(&shared_capability, ProtocolIngressLimits::new(4));

        let frame = stream.next().await.unwrap().unwrap();
        assert_eq!(frame.len(), 4);

        assert!(matches!(
            stream.next().await.unwrap().unwrap_err(),
            P2PStreamError::SubprotocolMessageTooBig {
                capability,
                message_size: 5,
                max_size: 4,
            } if capability == cap
        ));
    }

    #[reth_concurrency::test]
    async fn zero_message_protocol_does_not_replace_neighboring_frame_limit() {
        let zero = Capability::new_static("aaa", 1);
        let limited = Capability::new_static("bbb", 1);
        let shared_capabilities = SharedCapabilities::try_new(
            vec![Protocol::new(zero.clone(), 0), Protocol::new(limited.clone(), 1)],
            vec![zero.clone(), limited.clone()],
        )
        .unwrap();
        let zero_shared = shared_capabilities.find(&zero).unwrap().clone();
        let limited_shared = shared_capabilities.find(&limited).unwrap().clone();
        assert_eq!(zero_shared.message_id_offset(), limited_shared.message_id_offset());

        let mut encoder = snap::raw::Encoder::new();
        let mut scratch = Vec::new();
        let oversized =
            compress_frame(&mut encoder, &mut scratch, limited_shared.message_id_offset(), &[0; 4])
                .unwrap();
        let transport =
            InboundTransport { incoming: VecDeque::from([BytesMut::from(oversized.as_ref())]) };
        let mut stream = P2PStream::new(transport, shared_capabilities);
        stream.set_protocol_ingress_limits(&limited_shared, ProtocolIngressLimits::new(4));
        stream.set_protocol_ingress_limits(&zero_shared, ProtocolIngressLimits::new(1));

        assert!(matches!(
            stream.next().await.unwrap().unwrap_err(),
            P2PStreamError::SubprotocolMessageTooBig {
                capability,
                message_size: 5,
                max_size: 4,
            } if capability == limited
        ));
    }

    #[reth_concurrency::test]
    async fn poll_ready_drains_full_subprotocol_queue_without_flushing_inner() {
        let mut stream =
            P2PStream::new(FlushCountingTransport::default(), eth_shared_capabilities());
        stream.set_outgoing_message_buffer_capacity(1);
        Pin::new(&mut stream).start_send(Bytes::from_static(&[0x00, EMPTY_LIST_CODE])).unwrap();

        let waker = noop_waker_ref();
        let mut cx = Context::from_waker(waker);
        assert!(Pin::new(&mut stream).poll_ready(&mut cx).is_ready());

        // the full queue was drained into the inner sink to make room, but not flushed
        assert_eq!(stream.inner().sent.len(), 1);
        assert_eq!(stream.inner().flushes, 0);

        // the caller-driven flush pushes the batch out with a single inner flush
        assert!(Pin::new(&mut stream).poll_flush(&mut cx).is_ready());
        assert_eq!(stream.inner().flushes, 1);

        // flushing again is a no-op on the inner sink
        assert!(Pin::new(&mut stream).poll_flush(&mut cx).is_ready());
        assert_eq!(stream.inner().flushes, 1);
    }

    #[reth_concurrency::test]
    async fn poll_ready_flushes_queued_control_messages() {
        let mut stream =
            P2PStream::new(FlushCountingTransport::default(), eth_shared_capabilities());
        stream.send_ping();

        let waker = noop_waker_ref();
        let mut cx = Context::from_waker(waker);
        assert!(Pin::new(&mut stream).poll_ready(&mut cx).is_ready());

        // control messages must not wait for a caller-driven flush
        assert_eq!(stream.inner().sent.len(), 1);
        assert_eq!(stream.inner().flushes, 1);
    }

    #[reth_concurrency::test]
    async fn test_can_disconnect() {
        reth_tracing::init_test_tracing();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let expected_disconnect = DisconnectReason::UselessPeer;

        let handle = reth_concurrency::_async::spawn(async move {
            // roughly based off of the design of tokio::net::TcpListener
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);

            let (server_hello, _) = eth_hello();

            let (mut p2p_stream, _) =
                UnauthedP2PStream::new(stream).handshake(server_hello).await.unwrap();

            p2p_stream.disconnect(expected_disconnect).await.unwrap();
        });

        let outgoing = TcpStream::connect(local_addr).await.unwrap();
        let sink = crate::PassthroughCodec::default().framed(outgoing);

        let (client_hello, _) = eth_hello();

        let (mut p2p_stream, _) =
            UnauthedP2PStream::new(sink).handshake(client_hello).await.unwrap();

        let err = p2p_stream.next().await.unwrap().unwrap_err();
        match err {
            P2PStreamError::Disconnected(reason) => assert_eq!(reason, expected_disconnect),
            e => panic!("unexpected err: {e}"),
        }

        handle.await.unwrap();
    }

    #[reth_concurrency::test]
    async fn test_can_disconnect_weird_disconnect_encoding() {
        reth_tracing::init_test_tracing();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let expected_disconnect = DisconnectReason::SubprotocolSpecific;

        let handle = reth_concurrency::_async::spawn(async move {
            // roughly based off of the design of tokio::net::TcpListener
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);

            let (server_hello, _) = eth_hello();

            let (mut p2p_stream, _) =
                UnauthedP2PStream::new(stream).handshake(server_hello).await.unwrap();

            // Unrolled `disconnect` method, without compression
            p2p_stream.outgoing_messages.clear();

            p2p_stream.outgoing_messages.push_back(Bytes::from(alloy_rlp::encode(
                P2PMessage::Disconnect(DisconnectReason::SubprotocolSpecific),
            )));
            p2p_stream.disconnecting = true;
            p2p_stream.close().await.unwrap();
        });

        let outgoing = TcpStream::connect(local_addr).await.unwrap();
        let sink = crate::PassthroughCodec::default().framed(outgoing);

        let (client_hello, _) = eth_hello();

        let (mut p2p_stream, _) =
            UnauthedP2PStream::new(sink).handshake(client_hello).await.unwrap();

        let err = p2p_stream.next().await.unwrap().unwrap_err();
        match err {
            P2PStreamError::Disconnected(reason) => assert_eq!(reason, expected_disconnect),
            e => panic!("unexpected err: {e}"),
        }

        handle.await.unwrap();
    }

    #[reth_concurrency::test]
    async fn test_handshake_passthrough() {
        // create a p2p stream and server, then confirm that the two are authed
        // create tcpstream
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let handle = reth_concurrency::_async::spawn(async move {
            // roughly based off of the design of tokio::net::TcpListener
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);

            let (server_hello, _) = eth_hello();

            let unauthed_stream = UnauthedP2PStream::new(stream);
            let (p2p_stream, _) = unauthed_stream.handshake(server_hello).await.unwrap();

            // ensure that the two share a single capability, eth67
            assert_eq!(
                *p2p_stream.shared_capabilities.iter_caps().next().unwrap(),
                SharedCapability::Eth {
                    version: EthVersion::Eth67,
                    offset: MAX_RESERVED_MESSAGE_ID + 1
                }
            );
        });

        let outgoing = TcpStream::connect(local_addr).await.unwrap();
        let sink = crate::PassthroughCodec::default().framed(outgoing);

        let (client_hello, _) = eth_hello();

        let unauthed_stream = UnauthedP2PStream::new(sink);
        let (p2p_stream, _) = unauthed_stream.handshake(client_hello).await.unwrap();

        // ensure that the two share a single capability, eth67
        assert_eq!(
            *p2p_stream.shared_capabilities.iter_caps().next().unwrap(),
            SharedCapability::Eth {
                version: EthVersion::Eth67,
                offset: MAX_RESERVED_MESSAGE_ID + 1
            }
        );

        // make sure the server receives the message and asserts before ending the test
        handle.await.unwrap();
    }

    /// An `eth` message larger than [`MAX_PAYLOAD_SIZE`], as the stream yields and accepts it: a
    /// relative message id (0) followed by the payload.
    fn oversized_eth_message() -> Vec<u8> {
        vec![0u8; MAX_PAYLOAD_SIZE + 4 * 1024 * 1024]
    }

    #[reth_concurrency::test]
    async fn max_payload_size_bounds_both_directions() {
        let message = oversized_eth_message();
        let mut encoder = snap::raw::Encoder::new();
        let wire_id = MAX_RESERVED_MESSAGE_ID + 1;
        let frame = compress_frame(&mut encoder, &mut Vec::new(), wire_id, &message[1..])
            .map(|frame| BytesMut::from(frame.as_ref()))
            .unwrap();
        let payload_len = message.len() - 1;

        let mut default_stream = stream_with_incoming(frame.clone());
        assert!(matches!(
            default_stream.next().await.unwrap().unwrap_err(),
            P2PStreamError::MessageTooBig { message_size, max_size: MAX_PAYLOAD_SIZE }
                if message_size == payload_len
        ));
        assert!(matches!(
            Pin::new(&mut default_stream).start_send(Bytes::from(message.clone())).unwrap_err(),
            P2PStreamError::MessageTooBig { max_size: MAX_PAYLOAD_SIZE, .. }
        ));

        let mut raised_stream = stream_with_incoming(frame);
        raised_stream.set_max_payload_size(2 * MAX_PAYLOAD_SIZE);
        assert!(raised_stream.next().await.unwrap().unwrap().as_ref() == message.as_slice());
        Pin::new(&mut raised_stream).start_send(Bytes::from(message)).unwrap();
    }

    #[reth_concurrency::test]
    async fn handshake_carries_max_payload_size_into_the_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let message = oversized_eth_message();
        let expected = message.clone();

        let handle = reth_concurrency::_async::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);
            let (server_hello, _) = eth_hello();
            let (mut p2p_stream, _) = UnauthedP2PStream::new(stream)
                .with_max_payload_size(2 * MAX_PAYLOAD_SIZE)
                .handshake(server_hello)
                .await
                .unwrap();
            assert!(p2p_stream.next().await.unwrap().unwrap().as_ref() == expected.as_slice());
        });

        let outgoing = TcpStream::connect(local_addr).await.unwrap();
        let sink = crate::PassthroughCodec::default().framed(outgoing);
        let (client_hello, _) = eth_hello();
        let (mut p2p_stream, _) = UnauthedP2PStream::new(sink)
            .with_max_payload_size(2 * MAX_PAYLOAD_SIZE)
            .handshake(client_hello)
            .await
            .unwrap();
        p2p_stream.send(Bytes::from(message)).await.unwrap();

        handle.await.unwrap();
    }

    #[test_case(5 => Ok(ProtocolVersion::V5); "same version")]
    #[test_case(6 => Ok(ProtocolVersion::V5); "higher peer version")]
    #[test_case(
        4 => Err(GotExpected { got: ProtocolVersion::V4, expected: ProtocolVersion::V5 });
        "lower peer version"
    )]
    fn test_handshake_protocol_version(
        peer_version: u8,
    ) -> Result<ProtocolVersion, GotExpected<ProtocolVersion>> {
        reth_concurrency::Runtime::new().run_async(move || async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let local_addr = listener.local_addr().unwrap();

            let handle = reth_concurrency::_async::spawn(async move {
                let (incoming, _) = listener.accept().await.unwrap();
                let stream = crate::PassthroughCodec::default().framed(incoming);
                UnauthedP2PStream::new(stream).handshake(eth_hello().0).await
            });

            let outgoing = TcpStream::connect(local_addr).await.unwrap();
            let mut sink = crate::PassthroughCodec::default().framed(outgoing);

            sink.send(eth_hello_with_version(peer_version)).await.unwrap();

            // The peer gets the local hello, then a disconnect if the versions are incompatible.
            let response = sink.next().await.unwrap().unwrap();
            assert!(matches!(P2PMessage::decode(&mut &response[..]), Ok(P2PMessage::Hello(_))));
            let result = match handle.await.unwrap() {
                Ok((_, hello)) => Ok(hello.protocol_version),
                Err(P2PStreamError::MismatchedProtocolVersion(err)) => Err(err),
                Err(err) => panic!("expected mismatched protocol version error, got {err:?}"),
            };
            if result.is_err() {
                let disconnect =
                    P2PMessage::Disconnect(DisconnectReason::IncompatibleP2PProtocolVersion);
                assert_eq!(sink.next().await.unwrap().unwrap(), alloy_rlp::encode(disconnect));
            }
            result
        })
    }

    #[reth_concurrency::test]
    async fn test_handshake_local_protocol_version() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();

        let handle = reth_concurrency::_async::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            let stream = crate::PassthroughCodec::default().framed(incoming);
            let (mut hello, _) = eth_hello();
            hello.protocol_version = ProtocolVersion::V4;
            UnauthedP2PStream::new(stream).handshake(hello).await
        });

        let outgoing = TcpStream::connect(local_addr).await.unwrap();
        let mut sink = crate::PassthroughCodec::default().framed(outgoing);

        // A local v4 hello fails before anything is sent, so the peer only sees the stream close.
        let err = handle.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            P2PStreamError::HandshakeError(P2PHandshakeError::UnsupportedLocalProtocolVersion(
                ProtocolVersion::V4
            ))
        ));
        assert!(sink.next().await.is_none());
    }

    #[reth_concurrency::test]
    async fn hello_rejection_survives_failed_disconnect() {
        // The peer resets the connection after its hello, so the local disconnect fails.
        let handshake = async |their_hello| {
            UnauthedP2PStream::new(ResetAfterReply::new(their_hello))
                .handshake(eth_hello().0)
                .await
                .unwrap_err()
        };

        assert!(matches!(
            handshake(eth_hello_with_version(4)).await,
            P2PStreamError::MismatchedProtocolVersion(GotExpected {
                got: ProtocolVersion::V4,
                expected: ProtocolVersion::V5
            })
        ));

        let (mut no_shared_capability, _) = eth_hello();
        no_shared_capability.protocols = vec![Protocol::new(Capability::new_static("zzz", 1), 1)];
        assert!(matches!(
            handshake(alloy_rlp::encode(P2PMessage::Hello(no_shared_capability.message())).into())
                .await,
            P2PStreamError::HandshakeError(P2PHandshakeError::NoSharedCapabilities)
        ));
    }

    #[test]
    fn snappy_ping_pong_consts_match_rlp_encoding() {
        assert_eq!(alloy_rlp::encode(P2PMessage::Ping).as_slice(), SNAPPY_PING_MESSAGE);
        assert_eq!(alloy_rlp::encode(P2PMessage::Pong).as_slice(), SNAPPY_PONG_MESSAGE);
    }

    #[test]
    fn snappy_decode_encode_ping() {
        let snappy_ping = b"\x02\x01\0\xc0";
        let ping = P2PMessage::decode(&mut &snappy_ping[..]).unwrap();
        assert!(matches!(ping, P2PMessage::Ping));
        assert_eq!(alloy_rlp::encode(ping), &snappy_ping[..]);
    }

    #[test]
    fn snappy_decode_encode_pong() {
        let snappy_pong = b"\x03\x01\0\xc0";
        let pong = P2PMessage::decode(&mut &snappy_pong[..]).unwrap();
        assert!(matches!(pong, P2PMessage::Pong));
        assert_eq!(alloy_rlp::encode(pong), &snappy_pong[..]);
    }

    #[test]
    fn max_frame_size_for_payload_fits_incompressible_payload() {
        let mut payload = vec![0u8; MAX_PAYLOAD_SIZE];
        rand::rng().fill(&mut payload[..]);
        let frame = compress_frame(&mut snap::raw::Encoder::new(), &mut Vec::new(), 0x10, &payload)
            .unwrap();
        assert!(frame.len() > MAX_PAYLOAD_SIZE);
        assert!(frame.len() <= max_frame_size_for_payload(MAX_PAYLOAD_SIZE));

        assert_eq!(max_frame_size_for_payload(usize::MAX), usize::MAX);
    }
}
