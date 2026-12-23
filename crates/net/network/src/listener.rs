//! Contains connection-oriented interfaces.

use futures::{ready, FutureExt, Stream, StreamExt};
use reth_concurrency::_async::time::{sleep, Sleep};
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
#[derive(Debug)]
pub struct ConnectionListener {
    /// Local address of the listener stream.
    local_address: SocketAddr,
    /// The active tcp listener for incoming connections.
    incoming: TcpListenerStream,
    /// Set after a persistent accept error, such as running out of file descriptors.
    ///
    /// Such an error comes back on every accept, so the listener waits for this timer before it
    /// accepts again. Otherwise the task that polls the listener would spin.
    accept_backoff: Option<Pin<Box<Sleep>>>,
}

impl ConnectionListener {
    /// Creates a new [`TcpListener`] that listens for incoming connections.
    pub async fn bind(addr: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        Ok(Self::new(listener, local_addr))
    }

    /// Creates a new connection listener stream.
    pub(crate) const fn new(listener: TcpListener, local_address: SocketAddr) -> Self {
        Self {
            local_address,
            incoming: TcpListenerStream { inner: listener },
            accept_backoff: None,
        }
    }

    /// Polls the type to make progress.
    pub fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<ListenerEvent> {
        let this = self.get_mut();
        if let Some(backoff) = &mut this.accept_backoff {
            ready!(backoff.poll_unpin(cx));
            this.accept_backoff = None;
        }
        match ready!(this.incoming.poll_next_unpin(cx)) {
            Some(Ok((stream, remote_addr))) => {
                if let Err(err) = stream.set_nodelay(true) {
                    tracing::warn!(target: "net", "set nodelay failed: {:?}", err);
                }
                Poll::Ready(ListenerEvent::Incoming { stream, remote_addr })
            }
            Some(Err(err)) => {
                this.on_accept_error(&err);
                Poll::Ready(ListenerEvent::Error(err))
            }
            None => {
                Poll::Ready(ListenerEvent::ListenerClosed { local_address: this.local_address })
            }
        }
    }

    /// Starts the accept backoff if `err` does not concern only the connection being accepted.
    fn on_accept_error(&mut self, err: &io::Error) {
        if matches!(
            err.kind(),
            io::ErrorKind::ConnectionRefused |
                io::ErrorKind::ConnectionAborted |
                io::ErrorKind::ConnectionReset
        ) {
            return
        }
        tracing::warn!(target: "net", %err, "Failed to accept TCP connection, retrying after backoff");
        self.accept_backoff = Some(Box::pin(sleep(ACCEPT_ERROR_BACKOFF)));
    }

    /// Returns the socket address this listener listens on.
    pub const fn local_address(&self) -> SocketAddr {
        self.local_address
    }
}

/// Event type produced by the [`TcpListenerStream`].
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
    /// This is the case if the [`TcpListenerStream`] should ever return `None`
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

/// A stream of incoming [`TcpStream`]s.
#[derive(Debug)]
struct TcpListenerStream {
    /// listener for incoming connections.
    inner: TcpListener,
}

impl Stream for TcpListenerStream {
    type Item = io::Result<(TcpStream, SocketAddr)>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.poll_accept(cx) {
            Poll::Ready(Ok(conn)) => Poll::Ready(Some(Ok(conn))),
            Poll::Ready(Err(err)) => Poll::Ready(Some(Err(err))),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_concurrency::_async::time;
    use std::{
        future::poll_fn,
        net::{Ipv4Addr, SocketAddrV4},
        pin::pin,
    };

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_incoming_listener() {
        let listener =
            ConnectionListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)))
                .await
                .unwrap();
        let local_addr = listener.local_address();

        reth_concurrency::_async::task::spawn(async move {
            let mut listener = pin!(listener);
            match poll_fn(|cx| listener.as_mut().poll(cx)).await {
                ListenerEvent::Incoming { .. } => {}
                _ => {
                    panic!("unexpected event")
                }
            }
        });

        let _ = TcpStream::connect(local_addr).await.unwrap();
    }

    #[reth_concurrency::test]
    async fn test_accept_error_backoff() {
        let mut listener =
            ConnectionListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
        let _client = TcpStream::connect(listener.local_address()).await.unwrap();
        time::pause();

        // A persistent error, such as EMFILE, pauses accepting even with a pending connection.
        listener.on_accept_error(&io::Error::other("too many open files"));
        let mut listener = pin!(listener);
        assert!(poll_fn(|cx| Poll::Ready(listener.as_mut().poll(cx))).await.is_pending());

        time::advance(ACCEPT_ERROR_BACKOFF - Duration::from_millis(1)).await;
        assert!(poll_fn(|cx| Poll::Ready(listener.as_mut().poll(cx))).await.is_pending());

        time::advance(Duration::from_millis(1)).await;
        match poll_fn(|cx| listener.as_mut().poll(cx)).await {
            ListenerEvent::Incoming { .. } => {}
            _ => panic!("unexpected event"),
        }
    }

    #[reth_concurrency::test]
    async fn test_connection_error_no_backoff() {
        let mut listener =
            ConnectionListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
        ] {
            listener.on_accept_error(&io::Error::from(kind));
            assert!(listener.accept_backoff.is_none());
        }
    }
}
