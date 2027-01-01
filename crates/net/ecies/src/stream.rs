//! The ECIES Stream implementation which wraps over [`AsyncRead`] and [`AsyncWrite`].

use crate::{
    algorithm::FrameSizeWidth, codec::ECIESCodec, error::ECIESErrorImpl, ECIESError,
    EgressECIESValue, IngressECIESValue,
};
use alloy_primitives::{
    bytes::{Bytes, BytesMut},
    B512 as PeerId,
};
use futures::{ready, Sink, SinkExt, TryStreamExt};
use reth_concurrency::_async::time::timeout;
use secp256k1::SecretKey;
use std::{
    fmt::Debug,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_stream::Stream;
use tokio_util::codec::{Decoder, Framed};
use tracing::{instrument, trace};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Write buffer size at which the underlying `Framed` transport starts flushing frames to the
/// socket from `poll_ready`, replacing the tokio-util default of 8KiB.
///
/// `RLPx` callers queue batches of messages (e.g. transaction broadcasts) and drive one flush per
/// batch; the 8KiB default splits such a batch into one write syscall per few messages. A larger
/// boundary batches them into fewer, larger writes. Once grown, the write buffer's capacity is
/// retained for the connection's lifetime, so this also bounds the resident write buffer per
/// connection.
pub const DEFAULT_BACKPRESSURE_BOUNDARY: usize = 64 * 1024;

/// `ECIES` stream over TCP exchanging raw bytes
#[derive(Debug)]
#[pin_project::pin_project]
pub struct ECIESStream<Io> {
    #[pin]
    stream: Framed<Io, ECIESCodec>,
    remote_id: PeerId,
}

impl<Io> ECIESStream<Io>
where
    Io: AsyncRead + AsyncWrite + Unpin,
{
    /// Connect to an `ECIES` server
    #[instrument(level = "trace", target = "net::ecies", skip(transport, secret_key))]
    pub async fn connect(
        transport: Io,
        secret_key: SecretKey,
        remote_id: PeerId,
    ) -> Result<Self, ECIESError> {
        Self::connect_with_timeout(transport, secret_key, remote_id, HANDSHAKE_TIMEOUT).await
    }

    /// Wrapper around `connect_no_timeout` which enforces a timeout.
    pub async fn connect_with_timeout(
        transport: Io,
        secret_key: SecretKey,
        remote_id: PeerId,
        timeout_limit: Duration,
    ) -> Result<Self, ECIESError> {
        timeout(timeout_limit, Self::connect_without_timeout(transport, secret_key, remote_id))
            .await
            .map_err(|_| ECIESError::from(ECIESErrorImpl::StreamTimeout))?
    }

    /// Connect to an `ECIES` server with no timeout.
    pub async fn connect_without_timeout(
        transport: Io,
        secret_key: SecretKey,
        remote_id: PeerId,
    ) -> Result<Self, ECIESError> {
        let ecies = ECIESCodec::new_client(secret_key, remote_id)?;

        let mut transport = ecies.framed(transport);
        transport.set_backpressure_boundary(DEFAULT_BACKPRESSURE_BOUNDARY);

        trace!("sending ecies auth ...");
        transport.send(EgressECIESValue::Auth).await?;

        trace!("waiting for ecies ack ...");

        let msg = transport.try_next().await?;

        // `Framed` returns `None` if the underlying stream is no longer readable, and the codec is
        // unable to decode another message from the (partially filled) buffer. This usually happens
        // if the remote drops the TcpStream.
        let msg = msg.ok_or(ECIESErrorImpl::UnreadableStream)?;

        trace!("parsing ecies ack ...");
        if matches!(msg, IngressECIESValue::Ack) {
            Ok(Self { stream: transport, remote_id })
        } else {
            Err(ECIESErrorImpl::InvalidHandshake {
                expected: IngressECIESValue::Ack,
                msg: Some(msg),
            }
            .into())
        }
    }

    /// Listen on a just connected ECIES client
    pub async fn incoming(transport: Io, secret_key: SecretKey) -> Result<Self, ECIESError> {
        let ecies = ECIESCodec::new_server(secret_key)?;

        trace!("incoming ecies stream");
        let mut transport = ecies.framed(transport);
        transport.set_backpressure_boundary(DEFAULT_BACKPRESSURE_BOUNDARY);
        let msg = transport.try_next().await?;

        // `Framed` returns `None` if the underlying stream is no longer readable, and the codec is
        // unable to decode another message from the (partially filled) buffer. This usually happens
        // if the remote drops the TcpStream.
        let msg = msg.ok_or(ECIESErrorImpl::UnreadableStream)?;

        trace!("receiving ecies auth");
        let remote_id = match &msg {
            IngressECIESValue::AuthReceive(remote_id) => *remote_id,
            _ => {
                return Err(ECIESErrorImpl::InvalidHandshake {
                    expected: IngressECIESValue::AuthReceive(Default::default()),
                    msg: Some(msg),
                }
                .into())
            }
        };

        trace!("sending ecies ack");
        transport.send(EgressECIESValue::Ack).await?;

        Ok(Self { stream: transport, remote_id })
    }

    /// Get the remote id
    pub const fn remote_id(&self) -> PeerId {
        self.remote_id
    }
}

impl<Io> ECIESStream<Io> {
    /// Sets the write buffer size at which the underlying transport starts flushing to the socket
    /// from `poll_ready`, overriding [`DEFAULT_BACKPRESSURE_BOUNDARY`].
    ///
    /// A larger boundary batches more frames into a single write syscall when many messages are
    /// sent back to back, at the cost of buffering more encrypted data in memory per connection.
    pub fn set_backpressure_boundary(&mut self, boundary: usize) {
        self.stream.set_backpressure_boundary(boundary);
    }

    /// Sets the maximum frame body size in bytes, which defaults to `16 MiB - 1` and is capped at
    /// the most an `RLPx` frame header of the current [`FrameSizeWidth`] can describe.
    ///
    /// The limit applies to every frame sent and to every frame received after the first, which
    /// is capped at 2 KiB instead. An incoming frame over the limit fails at its header, so it
    /// also bounds how much a peer can make the stream buffer for a single frame.
    pub fn set_max_frame_size(&mut self, max_frame_size: usize) {
        self.stream.codec_mut().set_max_frame_size(max_frame_size);
    }

    /// Sets the width of the `frame-size` field in `RLPx` frame headers, which defaults to
    /// [`FrameSizeWidth::Standard`].
    ///
    /// Both peers must use the same width, and set it before sending or receiving any frame. The
    /// maximum frame body size still defaults to `16 MiB - 1`: raise it with
    /// [`Self::set_max_frame_size`], in either order.
    pub fn set_frame_size_width(&mut self, width: FrameSizeWidth) {
        self.stream.codec_mut().set_frame_size_width(width);
    }
}

impl<Io> Stream for ECIESStream<Io>
where
    Io: AsyncRead + Unpin,
{
    type Item = Result<BytesMut, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match ready!(self.project().stream.poll_next(cx)) {
            Some(Ok(IngressECIESValue::Message(body))) => Poll::Ready(Some(Ok(body))),
            Some(Err(err)) => Poll::Ready(Some(Err(io::Error::other(err)))),
            Some(Ok(other)) => Poll::Ready(Some(Err(io::Error::other(format!(
                "ECIES stream protocol error: expected message, received {other:?}"
            ))))),
            None => Poll::Ready(None),
        }
    }
}

impl<Io> Sink<Bytes> for ECIESStream<Io>
where
    Io: AsyncWrite + Unpin,
{
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.project().stream.poll_ready(cx)
    }

    fn start_send(self: Pin<&mut Self>, item: Bytes) -> Result<(), Self::Error> {
        self.project().stream.start_send(EgressECIESValue::Message(item))?;
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.project().stream.poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.project().stream.poll_close(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::MAX_FRAME_SIZE;
    use futures::StreamExt;
    use reth_network_peers::pk2id;
    use tokio::net::{TcpListener, TcpStream};

    #[reth_concurrency::test]
    async fn can_write_and_read() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_key = SecretKey::new(&mut rand::rng());

        let handle = reth_concurrency::_async::spawn(async move {
            // roughly based off of the design of tokio::net::TcpListener
            let (incoming, _) = listener.accept().await.unwrap();
            let mut stream = ECIESStream::incoming(incoming, server_key).await.unwrap();

            // use the stream to get the next message
            let message = stream.next().await.unwrap().unwrap();
            assert_eq!(message, Bytes::from("hello"));
        });

        // create the server pubkey
        let server_id = pk2id(&server_key.public_key());

        let client_key = SecretKey::new(&mut rand::rng());
        let outgoing = TcpStream::connect(addr).await.unwrap();
        let mut client_stream =
            ECIESStream::connect(outgoing, client_key, server_id).await.unwrap();
        client_stream.send(Bytes::from("hello")).await.unwrap();

        // make sure the server receives the message and asserts before ending the test
        handle.await.unwrap();
    }

    #[reth_concurrency::test]
    async fn connection_should_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_key = SecretKey::new(&mut rand::rng());

        let _handle = reth_concurrency::_async::spawn(async move {
            // Delay accepting the connection for longer than the client's timeout period
            reth_concurrency::_async::time::sleep(Duration::from_secs(11)).await;
            let (incoming, _) = listener.accept().await.unwrap();
            let mut stream = ECIESStream::incoming(incoming, server_key).await.unwrap();

            // use the stream to get the next message
            let message = stream.next().await.unwrap().unwrap();
            assert_eq!(message, Bytes::from("hello"));
        });

        // create the server pubkey
        let server_id = pk2id(&server_key.public_key());

        let client_key = SecretKey::new(&mut rand::rng());
        let outgoing = TcpStream::connect(addr).await.unwrap();

        // Attempt to connect, expecting a timeout due to the server's delayed response
        let connect_result = ECIESStream::connect_with_timeout(
            outgoing,
            client_key,
            server_id,
            Duration::from_secs(1),
        )
        .await;

        // Assert that a timeout error occurred
        assert!(
            matches!(connect_result, Err(e) if e.to_string() == ECIESErrorImpl::StreamTimeout.to_string())
        );
    }

    #[reth_concurrency::test]
    async fn rejects_frame_larger_than_header_can_describe() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_key = SecretKey::new(&mut rand::rng());

        let handle = reth_concurrency::_async::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            ECIESStream::incoming(incoming, server_key).await.unwrap()
        });

        let server_id = pk2id(&server_key.public_key());
        let client_key = SecretKey::new(&mut rand::rng());
        let outgoing = TcpStream::connect(addr).await.unwrap();
        let mut client_stream =
            ECIESStream::connect(outgoing, client_key, server_id).await.unwrap();
        let mut server_stream = handle.await.unwrap();

        // A larger limit does not lift the cap of the frame header.
        client_stream.set_max_frame_size(usize::MAX);
        let err = client_stream.send(Bytes::from(vec![0; MAX_FRAME_SIZE + 1])).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            err.to_string(),
            ECIESErrorImpl::FrameTooLarge { size: MAX_FRAME_SIZE + 1, max_size: MAX_FRAME_SIZE }
                .to_string()
        );

        // A frame header whose MAC does not match keeps the codec error as the read error source.
        client_stream.stream.write_buffer_mut().extend_from_slice(&[0; 32]);
        client_stream.flush().await.unwrap();
        let err = server_stream.try_next().await.unwrap_err();
        let source = err.get_ref().and_then(|source| source.downcast_ref::<ECIESError>());
        assert!(
            matches!(source.map(ECIESError::inner), Some(ECIESErrorImpl::TagCheckHeaderFailed)),
            "{err:?}"
        );
    }

    #[reth_concurrency::test]
    async fn incoming_eof_before_auth_is_unreadable_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_key = SecretKey::new(&mut rand::rng());

        // Close the connection without sending any auth data.
        drop(TcpStream::connect(addr).await.unwrap());
        let (incoming, _) = listener.accept().await.unwrap();

        let err = ECIESStream::incoming(incoming, server_key).await.unwrap_err();
        assert!(matches!(err.inner(), ECIESErrorImpl::UnreadableStream), "{err:?}");
    }

    #[reth_concurrency::test]
    async fn rejects_incoming_frame_over_max_frame_size() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_key = SecretKey::new(&mut rand::rng());

        let handle = reth_concurrency::_async::spawn(async move {
            let (incoming, _) = listener.accept().await.unwrap();
            ECIESStream::incoming(incoming, server_key).await.unwrap()
        });

        let server_id = pk2id(&server_key.public_key());
        let client_key = SecretKey::new(&mut rand::rng());
        let outgoing = TcpStream::connect(addr).await.unwrap();
        let mut client_stream =
            ECIESStream::connect(outgoing, client_key, server_id).await.unwrap();
        let mut server_stream = handle.await.unwrap();
        server_stream.set_max_frame_size(64);

        // The first frame is capped at the initial handshake size instead.
        let message = Bytes::from(vec![0; 128]);
        client_stream.send(message.clone()).await.unwrap();
        assert_eq!(server_stream.try_next().await.unwrap().unwrap(), message);

        client_stream.send(message).await.unwrap();
        let err = server_stream.try_next().await.unwrap_err();
        let source = err.get_ref().and_then(|source| source.downcast_ref::<ECIESError>());
        assert!(
            matches!(
                source.map(ECIESError::inner),
                Some(ECIESErrorImpl::FrameTooLarge { size: 128, max_size: 64 })
            ),
            "{err:?}"
        );
    }
}
