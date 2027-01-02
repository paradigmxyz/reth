//! Contains connection-oriented interfaces.

use futures::{ready, stream, stream::BoxStream, StreamExt};
use reth_concurrency::_async::time::sleep;
use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream};

/// How long the listener waits before it accepts again after a persistent accept error.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

/// A tcp connection listener.
///
/// Listens for incoming connections.
#[must_use = "Transport does nothing unless polled."]
#[derive(derive_more::Debug)]
pub struct ConnectionListener {
    /// Local address of the listener stream.
    local_address: SocketAddr,
    /// Accepted connections, paused for a moment after a persistent accept error.
    #[debug(skip)]
    incoming: BoxStream<'static, io::Result<(TcpStream, SocketAddr)>>,
}

impl ConnectionListener {
    /// Creates a new [`TcpListener`] that listens for incoming connections.
    pub async fn bind(addr: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        Ok(Self::new(listener, local_addr))
    }

    /// Creates a new connection listener stream.
    pub(crate) fn new(listener: TcpListener, local_address: SocketAddr) -> Self {
        let incoming = stream::unfold(listener, async |listener| {
            let accepted = listener.accept().await;
            if let Err(err) = &accepted {
                accept_error_backoff(err).await;
            }
            Some((accepted, listener))
        });
        Self { local_address, incoming: incoming.boxed() }
    }

    /// Polls the type to make progress.
    pub fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<ListenerEvent> {
        let this = self.get_mut();
        match ready!(this.incoming.poll_next_unpin(cx)) {
            Some(Ok((stream, mut remote_addr))) => {
                if let Err(err) = stream.set_nodelay(true) {
                    tracing::warn!(target: "net", "set nodelay failed: {:?}", err);
                }
                // Dual-stack listeners report IPv4 peers as IPv4-mapped IPv6 addresses. Native
                // IPv6 addresses keep their scope id and flow info.
                if let SocketAddr::V6(v6) = remote_addr &&
                    let Some(v4) = v6.ip().to_ipv4_mapped()
                {
                    remote_addr = SocketAddr::from((v4, v6.port()));
                }
                Poll::Ready(ListenerEvent::Incoming { stream, remote_addr })
            }
            Some(Err(err)) => Poll::Ready(ListenerEvent::Error(err)),
            None => {
                Poll::Ready(ListenerEvent::ListenerClosed { local_address: this.local_address })
            }
        }
    }

    /// Returns the socket address this listener listens on.
    pub const fn local_address(&self) -> SocketAddr {
        self.local_address
    }
}

/// Event type produced by the [`ConnectionListener`].
pub enum ListenerEvent {
    /// Received a new incoming.
    Incoming {
        /// Accepted connection
        stream: TcpStream,
        /// Address of the remote peer.
        remote_addr: SocketAddr,
    },
    /// Returned when the underlying connection listener has been closed.
    ///
    /// This is the case if the listener stream should ever return `None`
    ListenerClosed {
        /// Address of the closed listener.
        local_address: SocketAddr,
    },
    /// Encountered an error when accepting a connection.
    ///
    /// This is a non-fatal error as the listener continues to listen for new connections to
    /// accept.
    Error(io::Error),
}

// Waits before the next accept, unless `err` concerns only the connection being accepted.
//
// Other errors, such as running out of file descriptors, come back on every accept.
async fn accept_error_backoff(err: &io::Error) {
    if !matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused |
            io::ErrorKind::ConnectionAborted |
            io::ErrorKind::ConnectionReset
    ) {
        tracing::error!(target: "net", %err, "Failed to accept TCP connection, retrying after backoff");
        sleep(ACCEPT_ERROR_BACKOFF).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_concurrency::_async::time;
    use std::{
        future::poll_fn,
        net::{Ipv4Addr, SocketAddrV4, UdpSocket},
        pin::pin,
    };

    #[reth_concurrency::test]
    async fn test_incoming_listener() {
        let mut listener = pin!(ConnectionListener::bind(SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::UNSPECIFIED,
            0
        )))
        .await
        .unwrap());
        let _client = TcpStream::connect(listener.local_address()).await.unwrap();

        let event = poll_fn(|cx| listener.as_mut().poll(cx)).await;
        assert!(matches!(event, ListenerEvent::Incoming { .. }));
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn test_accept_error_backoff() {
        // A udp socket with a pending datagram is ready, but every accept on it fails.
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let local_address = socket.local_addr().unwrap();
        socket.send_to(&[0], local_address).unwrap();
        socket.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(socket2::Socket::from(socket).into()).unwrap();
        let mut listener = pin!(ConnectionListener::new(listener, local_address));

        let start = time::Instant::now();
        let event = poll_fn(|cx| listener.as_mut().poll(cx)).await;
        assert!(matches!(event, ListenerEvent::Error(_)));
        assert_eq!(start.elapsed(), ACCEPT_ERROR_BACKOFF);
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn test_connection_error_no_backoff() {
        let start = time::Instant::now();
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
        ] {
            accept_error_backoff(&kind.into()).await;
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_incoming_ipv4_on_dual_stack_listener() {
        use socket2::{Domain, Protocol, Socket, Type};
        use std::net::{IpAddr, Ipv6Addr};

        // Disable IPV6_V6ONLY so the test doesn't depend on the host's default.
        let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).unwrap();
        socket.set_only_v6(false).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into()).unwrap();
        socket.listen(128).unwrap();
        let listener = TcpListener::from_std(socket.into()).unwrap();
        let local_addr = listener.local_addr().unwrap();
        let listener = ConnectionListener::new(listener, local_addr);
        let port = local_addr.port();
        let _stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();

        let mut listener = pin!(listener);
        let ListenerEvent::Incoming { remote_addr, .. } =
            poll_fn(|cx| listener.as_mut().poll(cx)).await
        else {
            panic!("unexpected event")
        };
        assert_eq!(remote_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
}
