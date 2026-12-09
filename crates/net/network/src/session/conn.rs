//! Connection types for a session

use futures::{Sink, SinkExt, Stream, StreamExt};
use reth_ecies::stream::ECIESStream;
use reth_eth_wire::{
    errors::{EthStreamError, P2PStreamError},
    message::EthBroadcastMessage,
    multiplex::{ProtocolConnection, ProtocolProxy, RlpxSatelliteStream},
    snap::SnapProtocolMessage,
    EthMessage, EthNetworkPrimitives, EthSnapMessage, EthSnapStream, EthStream, EthVersion,
    NetworkPrimitives, P2PStream, SnapStreamInner,
};
use reth_eth_wire_types::RawCapabilityMessage;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::net::TcpStream;

/// The type of the underlying peer network connection.
pub type EthPeerConnection<N> = EthStream<P2PStream<ECIESStream<TcpStream>>, N>;

/// Various connection types that at least support the ETH protocol.
pub type EthSatelliteConnection<N = EthNetworkPrimitives> =
    RlpxSatelliteStream<ECIESStream<TcpStream>, EthStream<ProtocolProxy, N>>;

/// A dedicated `eth` + `snap/2` connection.
pub type EthSnapConnection<N = EthNetworkPrimitives> = EthSnapStream<ECIESStream<TcpStream>, N>;

/// Connection types that support the ETH protocol.
///
/// This can be either:
/// - A connection that only supports the ETH protocol
/// - A connection that supports the ETH protocol and `snap/2` ([`EthSnapStream`])
/// - A connection that supports the ETH protocol and at least one other `RLPx` protocol
// This type is boxed because the underlying stream is ~6KB,
// mostly coming from `P2PStream`'s `snap::Encoder` (2072), and `ECIESStream` (3600).
#[derive(Debug)]
pub enum EthRlpxConnection<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// A connection that only supports the ETH protocol.
    EthOnly(Box<EthPeerConnection<N>>),
    /// A dedicated connection that supports the ETH protocol and `snap/2` (EIP-8189).
    EthSnap(Box<EthSnapConnection<N>>),
    /// A connection that supports the ETH protocol and __at least one other__ `RLPx` protocol.
    ///
    /// Carries a [`SatelliteSnap`] if `snap/2` is one of them.
    Satellite(Box<EthSatelliteConnection<N>>, Option<SatelliteSnap>),
}

impl<N: NetworkPrimitives> EthRlpxConnection<N> {
    /// Returns the negotiated ETH version.
    #[inline]
    pub(crate) const fn version(&self) -> EthVersion {
        match self {
            Self::EthOnly(conn) => conn.version(),
            Self::EthSnap(conn) => conn.version(),
            Self::Satellite(conn, _) => conn.primary().version(),
        }
    }

    /// Returns `true` if `snap/2` was negotiated on this connection.
    #[inline]
    pub(crate) const fn supports_snap(&self) -> bool {
        matches!(self, Self::EthSnap(_) | Self::Satellite(_, Some(_)))
    }

    /// Consumes this type and returns the wrapped [`P2PStream`].
    #[inline]
    pub(crate) fn into_inner(self) -> P2PStream<ECIESStream<TcpStream>> {
        match self {
            Self::EthOnly(conn) => conn.into_inner(),
            Self::EthSnap(conn) => conn.into_inner(),
            Self::Satellite(conn, _) => conn.into_inner(),
        }
    }

    /// Returns mutable access to the underlying stream.
    #[inline]
    pub(crate) fn inner_mut(&mut self) -> &mut P2PStream<ECIESStream<TcpStream>> {
        match self {
            Self::EthOnly(conn) => conn.inner_mut(),
            Self::EthSnap(conn) => conn.inner_mut(),
            Self::Satellite(conn, _) => conn.inner_mut(),
        }
    }

    /// Returns access to the underlying stream.
    #[inline]
    pub(crate) const fn inner(&self) -> &P2PStream<ECIESStream<TcpStream>> {
        match self {
            Self::EthOnly(conn) => conn.inner(),
            Self::EthSnap(conn) => conn.inner(),
            Self::Satellite(conn, _) => conn.inner(),
        }
    }

    /// Same as [`Sink::start_send`] but accepts a [`EthBroadcastMessage`] instead.
    #[inline]
    pub fn start_send_broadcast(
        &mut self,
        item: EthBroadcastMessage<N>,
    ) -> Result<(), EthStreamError> {
        match self {
            Self::EthOnly(conn) => conn.start_send_broadcast(item),
            Self::EthSnap(conn) => conn.start_send_broadcast(item),
            Self::Satellite(conn, _) => conn.primary_mut().start_send_broadcast(item),
        }
    }

    /// Sends a raw capability message over the connection
    pub fn start_send_raw(&mut self, msg: RawCapabilityMessage) -> Result<(), EthStreamError> {
        match self {
            Self::EthOnly(conn) => conn.start_send_raw(msg),
            Self::EthSnap(conn) => conn.start_send_raw(msg),
            Self::Satellite(conn, _) => conn.primary_mut().start_send_raw(msg),
        }
    }

    /// Queues a `snap/2` message to be sent on the wire.
    ///
    /// Returns an error on connections that did not negotiate `snap/2`, so a caller never believes
    /// a request was sent when it was discarded.
    pub fn start_send_snap(&mut self, msg: SnapProtocolMessage) -> Result<(), EthStreamError> {
        match self {
            Self::EthSnap(conn) => conn.start_send_unpin(EthSnapMessage::Snap(msg)),
            Self::Satellite(conn, Some(snap)) => {
                let mut msg = snap.codec.encode_message(msg);
                // The primary adds the `eth` offset, so the id only needs the distance to `snap/2`.
                msg[0] = msg[0]
                    .checked_add(snap.eth_to_snap_offset)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                conn.primary_mut().inner_mut().start_send_unpin(msg.freeze())?;
                Ok(())
            }
            Self::EthOnly(_) | Self::Satellite(_, None) => {
                Err(P2PStreamError::CapabilityNotShared.into())
            }
        }
    }

    /// Sets whether to reject block announcement messages (`NewBlock`, `NewBlockHashes`) before
    /// RLP decoding to avoid memory amplification from deserializing blocks that will be discarded.
    pub fn set_reject_block_announcements(&mut self, reject: bool) {
        match self {
            Self::EthOnly(conn) => conn.set_reject_block_announcements(reject),
            Self::EthSnap(conn) => conn.set_reject_block_announcements(reject),
            Self::Satellite(conn, _) => conn.primary_mut().set_reject_block_announcements(reject),
        }
    }
}

impl<N: NetworkPrimitives> From<EthPeerConnection<N>> for EthRlpxConnection<N> {
    #[inline]
    fn from(conn: EthPeerConnection<N>) -> Self {
        Self::EthOnly(Box::new(conn))
    }
}

impl<N: NetworkPrimitives> From<EthSnapConnection<N>> for EthRlpxConnection<N> {
    #[inline]
    fn from(conn: EthSnapConnection<N>) -> Self {
        Self::EthSnap(Box::new(conn))
    }
}

impl<N: NetworkPrimitives> From<EthSatelliteConnection<N>> for EthRlpxConnection<N> {
    #[inline]
    fn from(conn: EthSatelliteConnection<N>) -> Self {
        Self::Satellite(Box::new(conn), None)
    }
}

/// Delegates a call to the active variant's boxed stream (every variant is `Unpin`).
macro_rules! delegate_call {
    ($self:ident.$method:ident($($args:ident),+)) => {
        match $self.get_mut() {
            Self::EthOnly(l) => l.$method($($args),+),
            Self::EthSnap(s) => s.$method($($args),+),
            Self::Satellite(r, _) => r.$method($($args),+),
        }
    };
}

impl<N: NetworkPrimitives> Stream for EthRlpxConnection<N> {
    type Item = Result<EthSnapMessage<N>, EthStreamError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.get_mut() {
            Self::EthOnly(l) => lift_eth(l.poll_next_unpin(cx)),
            Self::EthSnap(s) => s.poll_next_unpin(cx),
            Self::Satellite(r, None) => lift_eth(r.poll_next_unpin(cx)),
            Self::Satellite(r, Some(snap)) => {
                // Drain buffered `snap/2` frames before the satellite reads more from the wire, so
                // neither protocol's inbound queue grows while the other is polled.
                if let Poll::Ready(Some(msg)) = snap.poll_next_message(cx) {
                    return Poll::Ready(Some(msg))
                }
                if let Some(end) = snap.end.take() {
                    return Poll::Ready(end.map(Err))
                }
                match r.poll_next_unpin(cx) {
                    Poll::Ready(Some(Ok(msg))) => Poll::Ready(Some(Ok(EthSnapMessage::Eth(msg)))),
                    Poll::Ready(Some(Err(err))) => snap.poll_end(cx, Some(err)),
                    Poll::Ready(None) => snap.poll_end(cx, None),
                    Poll::Pending => snap.poll_next_message(cx),
                }
            }
        }
    }
}

impl<N: NetworkPrimitives> Sink<EthMessage<N>> for EthRlpxConnection<N> {
    type Error = EthStreamError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        delegate_call!(self.poll_ready_unpin(cx))
    }

    fn start_send(self: Pin<&mut Self>, item: EthMessage<N>) -> Result<(), Self::Error> {
        match self.get_mut() {
            Self::EthOnly(l) => l.start_send_unpin(item),
            Self::Satellite(r, _) => r.start_send_unpin(item),
            Self::EthSnap(s) => s.start_send_unpin(EthSnapMessage::Eth(item)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        delegate_call!(self.poll_flush_unpin(cx))
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        delegate_call!(self.poll_close_unpin(cx))
    }
}

/// The `snap/2` side of an [`EthRlpxConnection::Satellite`] connection.
///
/// Inbound `snap/2` frames arrive through a protocol installed on the multiplexer. Outbound ones
/// are sent through the `eth` primary, so they share its queue and backpressure.
#[derive(Debug)]
pub struct SatelliteSnap {
    /// Inbound `snap/2` frames with snap-relative message ids.
    inbound: ProtocolConnection,
    /// Distance from the `eth` message id offset to the `snap/2` one.
    eth_to_snap_offset: u8,
    /// Transport-free `snap/2` codec.
    codec: SnapStreamInner,
    /// End of the connection (`None`) or its error, held back until the `snap/2` frames queued
    /// before it are delivered.
    end: Option<Option<EthStreamError>>,
}

impl SatelliteSnap {
    /// Creates the `snap/2` side from its installed protocol connection.
    pub(crate) fn new(inbound: ProtocolConnection, eth_to_snap_offset: u8) -> Self {
        Self { inbound, eth_to_snap_offset, codec: SnapStreamInner::default(), end: None }
    }

    /// Polls and decodes the next buffered inbound `snap/2` frame.
    fn poll_next_message<N: NetworkPrimitives>(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<EthSnapMessage<N>, EthStreamError>>> {
        self.inbound.poll_next_unpin(cx).map(|frame| {
            frame.map(|frame| self.codec.decode_message(&frame).map(EthSnapMessage::Snap))
        })
    }

    /// Ends the connection with `end`, after the `snap/2` frames that the poll which reached the
    /// end queued before it, as the dedicated stream would deliver them first.
    fn poll_end<N: NetworkPrimitives>(
        &mut self,
        cx: &mut Context<'_>,
        end: Option<EthStreamError>,
    ) -> Poll<Option<Result<EthSnapMessage<N>, EthStreamError>>> {
        if let Poll::Ready(Some(msg)) = self.poll_next_message(cx) {
            self.end = Some(end);
            return Poll::Ready(Some(msg))
        }
        Poll::Ready(end.map(Err))
    }
}

/// Lifts a polled `eth` item into the shared [`EthSnapMessage`] item type.
#[inline]
fn lift_eth<N: NetworkPrimitives>(
    poll: Poll<Option<Result<EthMessage<N>, EthStreamError>>>,
) -> Poll<Option<Result<EthSnapMessage<N>, EthStreamError>>> {
    poll.map(|opt| opt.map(|res| res.map(EthSnapMessage::Eth)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn assert_eth_stream<N, St>()
    where
        N: NetworkPrimitives,
        St: Stream<Item = Result<EthMessage<N>, EthStreamError>> + Sink<EthMessage<N>>,
    {
    }

    const fn assert_eth_snap_stream<N, St>()
    where
        N: NetworkPrimitives,
        St: Stream<Item = Result<EthSnapMessage<N>, EthStreamError>> + Sink<EthMessage<N>>,
    {
    }

    #[test]
    const fn test_eth_stream_variants() {
        assert_eth_stream::<EthNetworkPrimitives, EthSatelliteConnection<EthNetworkPrimitives>>();
        assert_eth_snap_stream::<EthNetworkPrimitives, EthRlpxConnection<EthNetworkPrimitives>>();
    }
}
