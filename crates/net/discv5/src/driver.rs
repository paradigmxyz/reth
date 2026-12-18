//! The task that runs the [`Service`] on its UDP sockets.

use crate::{
    config::ListenConfig,
    error::Error,
    service::{Command, Outbox, Service},
};
use reth_concurrency::{
    _async::{select, time},
    sync::time::Instant,
};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    future::pending,
    io,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::Duration,
};
use tokio::{net::UdpSocket, sync::mpsc};
use tracing::trace;

/// Size of the receive buffer, above the maximum packet size so that oversized datagrams are
/// recognised as such.
const RECV_BUFFER_SIZE: usize = 2048;

/// Maximum number of datagrams read from one socket per wakeup, so commands and timeouts are not
/// starved under load.
const RECV_BUDGET: usize = 64;

/// Maximum number of commands handled per wakeup.
const COMMAND_BUDGET: usize = 64;

/// Wakeup interval while the service has no deadline.
const IDLE_WAKEUP: Duration = Duration::from_secs(60);

/// Longest wait for full send buffers to drain while sending the outbox. Datagrams the sockets
/// still refuse after it are dropped.
const SEND_TIMEOUT: Duration = Duration::from_millis(100);

/// The UDP sockets of the node.
#[derive(Debug)]
pub(crate) struct Sockets {
    /// The IPv4 socket.
    pub(crate) ipv4: Option<Arc<UdpSocket>>,
    /// The IPv6 socket.
    pub(crate) ipv6: Option<Arc<UdpSocket>>,
}

impl Sockets {
    /// Binds the sockets of `listen_config`, IPv6 sockets IPv6-only, or adopts the given ones.
    pub(crate) async fn bind(listen_config: &ListenConfig) -> Result<Self, Error> {
        let sockets = match listen_config {
            ListenConfig::Ipv4 { ip, port } => {
                Self { ipv4: Some(bind_v4(SocketAddrV4::new(*ip, *port)).await?), ipv6: None }
            }
            ListenConfig::Ipv6 { ip, port } => {
                Self { ipv4: None, ipv6: Some(bind_v6(SocketAddrV6::new(*ip, *port, 0, 0))?) }
            }
            ListenConfig::DualStack { ipv4, ipv4_port, ipv6, ipv6_port } => Self {
                ipv4: Some(bind_v4(SocketAddrV4::new(*ipv4, *ipv4_port)).await?),
                ipv6: Some(bind_v6(SocketAddrV6::new(*ipv6, *ipv6_port, 0, 0))?),
            },
            ListenConfig::FromSockets { ipv4, ipv6 } => {
                Self { ipv4: ipv4.clone(), ipv6: ipv6.clone() }
            }
        };
        if sockets.ipv4.is_none() && sockets.ipv6.is_none() {
            return Err(Error::NoListenSocket)
        }
        Ok(sockets)
    }

    /// Returns the sockets as a [`ListenConfig`], with the ports actually bound.
    pub(crate) fn listen_config(&self) -> ListenConfig {
        ListenConfig::FromSockets { ipv4: self.ipv4.clone(), ipv6: self.ipv6.clone() }
    }

    /// Sends the datagrams of `outbox` in order, each on the socket of its destination's family.
    /// IPv4 destinations use the IPv6 socket if there is no IPv4 one.
    ///
    /// A full send buffer is waited for, for [`SEND_TIMEOUT`] in total. Datagrams it still refuses
    /// then are dropped, like datagrams that fail to send.
    async fn send_all(&self, outbox: &Outbox) {
        let mut deadline = None;
        for (to, packet) in outbox.iter() {
            let (socket, to) = match (to, &self.ipv4, &self.ipv6) {
                (SocketAddr::V4(_), Some(socket), _) | (SocketAddr::V6(_), _, Some(socket)) => {
                    (socket, to)
                }
                (SocketAddr::V4(v4), None, Some(socket)) => {
                    (socket, SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port()))
                }
                _ => {
                    trace!(target: "net::discv5", %to, "no socket for destination address family");
                    continue
                }
            };
            let mut result = socket.try_send_to(packet, to);
            if result.as_ref().is_err_and(|err| err.kind() == io::ErrorKind::WouldBlock) {
                let deadline = *deadline.get_or_insert_with(|| time::Instant::now() + SEND_TIMEOUT);
                result = time::timeout_at(deadline, socket.send_to(packet, to))
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::WouldBlock.into()));
            }
            if let Err(err) = result {
                trace!(target: "net::discv5", %to, %err, "dropped outgoing datagram");
            }
        }
    }
}

/// Runs `service` until `commands` is closed, i.e. every handle is dropped.
pub(crate) async fn run(
    mut service: Service,
    sockets: Sockets,
    mut commands: mpsc::Receiver<Command>,
) {
    let mut buf = vec![0; RECV_BUFFER_SIZE];
    let sleep = time::sleep(IDLE_WAKEUP);
    let mut sleep = std::pin::pin!(sleep);
    loop {
        sockets.send_all(service.outbox()).await;
        service.clear_outbox();
        let wait = service
            .next_timeout()
            .map_or(IDLE_WAKEUP, |deadline| deadline.saturating_duration_since(Instant::now()));
        sleep.as_mut().reset(time::Instant::now() + wait);

        select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                service.on_command(Instant::now(), command);
                for _ in 1..COMMAND_BUDGET {
                    let Ok(command) = commands.try_recv() else { break };
                    service.on_command(Instant::now(), command);
                }
            }
            _ = readable(sockets.ipv4.as_deref()) => {
                if let Some(socket) = &sockets.ipv4 {
                    receive(&mut service, socket, &mut buf);
                }
            }
            _ = readable(sockets.ipv6.as_deref()) => {
                if let Some(socket) = &sockets.ipv6 {
                    receive(&mut service, socket, &mut buf);
                }
            }
            () = &mut sleep => {}
        }

        let now = Instant::now();
        if service.next_timeout().is_some_and(|deadline| deadline <= now) {
            service.on_timeout(now);
        }
    }
    trace!(target: "net::discv5", "all handles dropped, stopping discv5 service");
}

/// Waits until `socket` is readable, forever if there is no socket.
async fn readable(socket: Option<&UdpSocket>) -> io::Result<()> {
    match socket {
        Some(socket) => socket.readable().await,
        None => pending().await,
    }
}

/// Feeds up to [`RECV_BUDGET`] datagrams from `socket` into the service.
fn receive(service: &mut Service, socket: &UdpSocket, buf: &mut [u8]) {
    for _ in 0..RECV_BUDGET {
        match socket.try_recv_from(buf) {
            Ok((len, src)) => {
                if let Some(datagram) = buf.get_mut(..len) {
                    service.on_datagram(Instant::now(), src, datagram);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => {
                trace!(target: "net::discv5", %err, "failed to receive datagram");
                break
            }
        }
    }
}

async fn bind_v4(addr: SocketAddrV4) -> io::Result<Arc<UdpSocket>> {
    UdpSocket::bind(addr).await.map(Arc::new)
}

/// Binds an IPv6-only socket, so an IPv4 socket can use the same port.
fn bind_v6(addr: SocketAddrV6) -> io::Result<Arc<UdpSocket>> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::V6(addr).into())?;
    UdpSocket::from_std(socket.into()).map(Arc::new)
}
