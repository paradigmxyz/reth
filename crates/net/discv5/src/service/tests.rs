//! State machine tests: services wired back to back over an in-memory network with an explicit
//! clock.

use super::*;
use crate::{
    config::{ListenConfig, DEFAULT_AUTO_NAT_LISTEN_DURATION},
    wire::{message::tests::tampered, MASKING_IV_SIZE, MAX_PACKET_SIZE, STATIC_HEADER_SIZE},
};
use alloy_primitives::Bytes;
use proptest::prelude::*;
use std::{
    collections::HashSet,
    net::{Ipv4Addr, Ipv6Addr},
};
use tokio::sync::oneshot::error::TryRecvError;

/// Returns the shared state of a fresh service, for tests of the handle.
pub(crate) fn start_service_shared() -> Arc<Shared> {
    TestNode::new(30303).service.shared()
}

/// A service with its channels.
struct TestNode {
    service: Service,
    key: SecretKey,
    /// Socket the node receives on.
    addr: SocketAddr,
    /// IPv6 socket of a dual-stack node: it receives there too and sends to IPv6 sockets from it.
    addr6: Option<SocketAddr>,
    events: mpsc::Receiver<Event>,
    /// Keeps the command channel open for [`TalkRequest`] responses.
    _commands_tx: mpsc::Sender<Command>,
    commands: mpsc::Receiver<Command>,
}

impl TestNode {
    /// A node on 127.0.0.1 advertising `port`, without ENR updates from address votes.
    fn new(port: u16) -> Self {
        let key = SecretKey::new(&mut rand::rng());
        let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(port).build(&key).unwrap();
        Self::with_enr(key, enr, SocketAddr::from((Ipv4Addr::LOCALHOST, port)), false)
    }

    /// A node on 127.0.0.1 and `::1` advertising `port` on both, without ENR updates from address
    /// votes.
    fn dual_stack(port: u16) -> Self {
        let key = SecretKey::new(&mut rand::rng());
        let enr = Enr::builder()
            .ip4(Ipv4Addr::LOCALHOST)
            .udp4(port)
            .ip6(Ipv6Addr::LOCALHOST)
            .udp6(port)
            .build(&key)
            .unwrap();
        let listen_config = ListenConfig::DualStack {
            ipv4: Ipv4Addr::LOCALHOST,
            ipv4_port: port,
            ipv6: Ipv6Addr::LOCALHOST,
            ipv6_port: port,
        };
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let addr6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
        Self::build(key, enr, addr, Some(addr6), listen_config, false)
    }

    fn with_enr(key: SecretKey, enr: Enr<SecretKey>, addr: SocketAddr, enr_update: bool) -> Self {
        Self::build(key, enr, addr, None, ListenConfig::from(addr), enr_update)
    }

    fn build(
        key: SecretKey,
        enr: Enr<SecretKey>,
        addr: SocketAddr,
        addr6: Option<SocketAddr>,
        listen_config: ListenConfig,
        enr_update: bool,
    ) -> Self {
        let mut builder = Config::builder(addr).listen_config(listen_config);
        if !enr_update {
            builder = builder.disable_enr_update();
        }
        let (events_tx, events) = mpsc::channel(1024);
        let (commands_tx, commands) = mpsc::channel(1024);
        let service = Service::new(key, enr, &builder.build(), events_tx, commands_tx.downgrade());
        Self { service, key, addr, addr6, events, _commands_tx: commands_tx, commands }
    }

    fn id(&self) -> NodeId {
        self.service.local_id
    }

    fn enr(&self) -> Enr<SecretKey> {
        self.service.local_enr()
    }

    fn take_events(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok()).collect()
    }

    /// Returns the table status of `node_id`, `None` if it is not in the table.
    fn table_status(&self, node_id: NodeId) -> Option<NodeStatus> {
        let k = kbucket_key(node_id);
        self.service
            .shared
            .kbuckets
            .read()
            .get_bucket(&k)
            .and_then(|bucket| bucket.get(&k))
            .map(|node| node.status)
    }

    fn table_record(&self, node_id: NodeId) -> Option<Enr<SecretKey>> {
        let k = kbucket_key(node_id);
        self.service
            .shared
            .kbuckets
            .read()
            .get_bucket(&k)
            .and_then(|bucket| bucket.get(&k))
            .map(|node| node.value.clone())
    }

    /// Inserts `enr` into the table as a connected node, if its bucket has room.
    fn insert_connected(&self, enr: Enr<SecretKey>) {
        let _ = self.insert(enr, ConnectionState::Connected);
    }

    /// Inserts `enr` into the table.
    fn insert(&self, enr: Enr<SecretKey>, state: ConnectionState) -> InsertResult<NodeId> {
        let status = NodeStatus { direction: ConnectionDirection::Outgoing, state };
        self.service.shared.kbuckets.write().insert_or_update(
            &kbucket_key(enr.node_id()),
            enr,
            status,
            Instant::now(),
        )
    }

    /// Returns a key whose node id is in this node's farthest bucket.
    fn far_key(&self) -> SecretKey {
        let local = kbucket_key(self.id());
        std::iter::repeat_with(|| SecretKey::new(&mut rand::rng()))
            .find(|key| {
                kbucket_key(NodeId::from(key.public_key())).log2_distance(&local) == Some(256)
            })
            .unwrap()
    }

    /// Fills this node's farthest bucket with disconnected members: `first`, then nodes on a
    /// socket nobody listens on.
    fn fill_far_bucket(&self, first: Option<Enr<SecretKey>>) {
        let filler = std::iter::repeat_with(|| {
            let key = self.far_key();
            Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(1).build(&key).unwrap()
        });
        for enr in first.into_iter().chain(filler).take(MAX_NODES_PER_BUCKET) {
            assert_eq!(self.insert(enr, ConnectionState::Disconnected), InsertResult::Inserted);
        }
    }

    /// Describes a packet this node is about to receive from `from`: the message type of a
    /// message packet on a session it holds, `WHOAREYOU`, `HANDSHAKE`, or `RANDOM` for a message
    /// packet it cannot decrypt.
    fn describe(&self, from: SocketAddr, datagram: &[u8]) -> Description {
        let mut buf = datagram.to_vec();
        let Ok(packet) = decode_packet(&self.service.local_mask, &mut buf) else {
            return Description::label("UNRECOGNIZED")
        };
        match packet.kind {
            PacketKind::WhoAreYou { .. } => Description::label("WHOAREYOU"),
            PacketKind::Handshake { .. } => Description::label("HANDSHAKE"),
            PacketKind::Message { src_id } => {
                let Some(peer) = self.service.sessions.peek(&(src_id, canonical(from))) else {
                    return Description::label("RANDOM")
                };
                let Ok(plaintext) = peer.session.decrypt_in_place(
                    &packet.nonce,
                    packet.authenticated_data,
                    packet.ciphertext,
                ) else {
                    return Description::label("RANDOM")
                };
                Description::message(&Message::decode(plaintext).unwrap())
            }
        }
    }

    /// Moves the node to `socket`: it receives and sends there and its record advertises it.
    fn move_to(&mut self, socket: SocketAddr) {
        self.service.shared.local_enr.write().set_udp_socket(socket, &self.key).unwrap();
        self.addr = socket;
    }

    /// Returns the plaintext of a message packet from `from` on a session this node holds.
    fn plaintext(&self, from: SocketAddr, datagram: &[u8]) -> Vec<u8> {
        let mut buf = datagram.to_vec();
        let packet = decode_packet(&self.service.local_mask, &mut buf).unwrap();
        let PacketKind::Message { src_id } = packet.kind else { panic!("not a message packet") };
        let peer = self.service.sessions.peek(&(src_id, canonical(from))).unwrap();
        peer.session
            .decrypt_in_place(&packet.nonce, packet.authenticated_data, packet.ciphertext)
            .unwrap()
            .to_vec()
    }
}

/// What a packet in the network log carried.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Description {
    label: &'static str,
    request_id: Option<RequestId>,
    /// `total` and record count of a NODES message.
    nodes: Option<(u8, usize)>,
}

impl Description {
    const fn label(label: &'static str) -> Self {
        Self { label, request_id: None, nodes: None }
    }

    fn message(message: &Message<'_>) -> Self {
        let (label, nodes) = match message {
            Message::Ping { .. } => ("PING", None),
            Message::Pong { .. } => ("PONG", None),
            Message::FindNode { .. } => ("FINDNODE", None),
            Message::Nodes { total, records, .. } => {
                ("NODES", Some((*total, records.clone().into_decoded().len())))
            }
            Message::TalkReq { .. } => ("TALKREQ", None),
            Message::TalkResp { .. } => ("TALKRESP", None),
        };
        Self { label, request_id: Some(message.request_id()), nodes }
    }
}

/// A packet that crossed the network.
#[derive(Debug, Clone)]
struct Sent {
    from: SocketAddr,
    to: SocketAddr,
    description: Description,
    bytes: Vec<u8>,
}

/// Services connected by an in-memory network.
struct Net {
    nodes: Vec<TestNode>,
    now: Instant,
    log: Vec<Sent>,
    /// Packets to these sockets are dropped.
    unreachable: HashSet<SocketAddr>,
}

impl Net {
    fn new(nodes: usize) -> Self {
        Self::with_nodes((0..nodes).map(|i| TestNode::new(30001 + i as u16)).collect())
    }

    fn with_nodes(nodes: Vec<TestNode>) -> Self {
        Self { nodes, now: Instant::now(), log: Vec::new(), unreachable: HashSet::new() }
    }

    /// Delivers packets and handle commands until the network is quiet.
    fn run(&mut self) {
        for _ in 0..10_000 {
            let mut idle = true;
            for node in &mut self.nodes {
                while let Ok(command) = node.commands.try_recv() {
                    node.service.on_command(self.now, command);
                }
            }
            let mut packets = Vec::new();
            for node in &mut self.nodes {
                for (to, bytes) in node.service.outbox().iter() {
                    let from = node.addr6.filter(|_| to.is_ipv6()).unwrap_or(node.addr);
                    packets.push((from, to, bytes.to_vec()));
                }
                node.service.clear_outbox();
            }
            for (from, to, mut bytes) in packets {
                idle = false;
                self.deliver(from, to, &mut bytes);
            }
            if idle {
                return
            }
        }
        panic!("network did not settle");
    }

    /// Delivers one datagram and logs it.
    fn deliver(&mut self, from: SocketAddr, to: SocketAddr, bytes: &mut [u8]) {
        let dropped = self.unreachable.contains(&to);
        let receiver = self.nodes.iter_mut().find(|node| node.addr == to || node.addr6 == Some(to));
        let description = receiver
            .as_ref()
            .map_or(Description::label("NOBODY"), |node| node.describe(from, bytes));
        self.log.push(Sent { from, to, description, bytes: bytes.to_vec() });
        if let Some(receiver) = receiver &&
            !dropped
        {
            receiver.service.on_datagram(self.now, from, bytes);
        }
    }

    /// Moves the clock forward, runs timeouts and settles the network.
    fn advance(&mut self, by: Duration) {
        self.now += by;
        for node in &mut self.nodes {
            node.service.on_timeout(self.now);
        }
        self.run();
    }

    /// Advances the clock in steps of `step` until `until` has passed.
    fn advance_by_steps(&mut self, until: Duration, step: Duration) {
        let end = self.now + until;
        while self.now < end {
            self.advance(step);
        }
    }

    /// Node 0 and `count` nodes in its farthest bucket on ports 30002 and up. The bucket is full
    /// of disconnected members, node 1 first.
    fn with_far_nodes(count: u16) -> Self {
        let mut net = Self::new(1);
        for port in 30002..30002 + count {
            let key = net.nodes[0].far_key();
            let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(port).build(&key).unwrap();
            let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
            net.nodes.push(TestNode::with_enr(key, enr, addr, false));
        }
        net.nodes[0].fill_far_bucket(Some(net.nodes[1].enr()));
        net
    }

    fn command(&mut self, node: usize, command: Command) {
        self.nodes[node].service.on_command(self.now, command);
        self.run();
    }

    fn ping(&mut self, from: usize, to: usize) -> oneshot::Receiver<Result<Pong, RequestError>> {
        let (callback, rx) = oneshot::channel();
        let enr = self.nodes[to].enr();
        self.command(from, Command::Ping { enr, callback: Some(callback) });
        rx
    }

    fn find_node(
        &mut self,
        from: usize,
        target: NodeId,
    ) -> oneshot::Receiver<Result<Vec<Enr<SecretKey>>, RequestError>> {
        let (callback, rx) = oneshot::channel();
        self.command(from, Command::FindNode { target, callback });
        rx
    }

    fn request_enr(
        &mut self,
        from: usize,
        to: usize,
    ) -> oneshot::Receiver<Result<Enr<SecretKey>, RequestError>> {
        let (callback, rx) = oneshot::channel();
        let node = &self.nodes[to];
        let command = Command::RequestEnr {
            node_id: node.id(),
            public_key: node.enr().public_key(),
            socket: node.addr,
            callback,
        };
        self.command(from, command);
        rx
    }

    fn talk_req(
        &mut self,
        from: usize,
        to: usize,
        request: &[u8],
    ) -> oneshot::Receiver<Result<Vec<u8>, RequestError>> {
        let (callback, rx) = oneshot::channel();
        let enr = self.nodes[to].enr();
        let command = Command::TalkReq {
            enr,
            protocol: b"proto".to_vec(),
            request: request.to_vec(),
            callback,
        };
        self.command(from, command);
        rx
    }

    /// Returns the labels of the packets sent from `from` to `to`, in order.
    fn labels(&self, from: usize, to: usize) -> Vec<&'static str> {
        let (from, to) = (self.nodes[from].addr, self.nodes[to].addr);
        self.log
            .iter()
            .filter(|sent| sent.from == from && sent.to == to)
            .map(|sent| sent.description.label)
            .collect()
    }

    /// Returns the labels of all packets between `a` and `b`, prefixed with the sender index.
    fn conversation(&self, a: usize, b: usize) -> Vec<(usize, &'static str)> {
        let (addr_a, addr_b) = (self.nodes[a].addr, self.nodes[b].addr);
        self.log
            .iter()
            .filter_map(|sent| match (sent.from, sent.to) {
                (from, to) if from == addr_a && to == addr_b => Some((a, sent.description.label)),
                (from, to) if from == addr_b && to == addr_a => Some((b, sent.description.label)),
                _ => None,
            })
            .collect()
    }

    /// Establishes a session between `a` and `b` by a ping from `a`, both nodes ending up in the
    /// other's table.
    fn connect(&mut self, a: usize, b: usize) {
        let pong = self.ping(a, b).try_recv().unwrap().unwrap();
        assert_eq!(pong.recipient, self.nodes[a].addr);
        assert!(self.nodes[a].table_status(self.nodes[b].id()).unwrap().is_connected());
        assert!(self.nodes[b].table_status(self.nodes[a].id()).unwrap().is_connected());
    }
}

/// Returns a record of `key` padded close to the 300 byte limit.
fn padded_record(key: &SecretKey, port: u16) -> Enr<SecretKey> {
    (0..300)
        .rev()
        .find_map(|pad| {
            Enr::builder()
                .ip4(Ipv4Addr::LOCALHOST)
                .udp4(port)
                .add_value(b"pad", &Bytes::from(vec![0xab; pad]))
                .build(key)
                .ok()
        })
        .unwrap()
}

/// Returns the key of a session with node `peer`.
fn session_key(net: &Net, peer: usize) -> PeerKey {
    (net.nodes[peer].id(), net.nodes[peer].addr)
}

/// Returns a key whose node id is at log2 `distance` from `local`.
pub(crate) fn key_at_distance(local: NodeId, distance: u64) -> SecretKey {
    let local = kbucket_key(local);
    std::iter::repeat_with(|| SecretKey::new(&mut rand::rng()))
        .find(|key| {
            kbucket_key(NodeId::from(key.public_key())).log2_distance(&local) == Some(distance)
        })
        .unwrap()
}

/// Returns a record of `key` advertising the UDP socket `socket`.
fn record_at(key: &SecretKey, socket: SocketAddr) -> Enr<SecretKey> {
    let mut builder = Enr::builder();
    builder.ip(socket.ip());
    match socket {
        SocketAddr::V4(_) => builder.udp4(socket.port()),
        SocketAddr::V6(_) => builder.udp6(socket.port()),
    };
    builder.build(key).unwrap()
}

/// Puts [`MAX_PROOF_PINGS`] provoked proof pings to sockets nobody listens on in flight on `node`.
fn fill_proof_pings(net: &mut Net, node: usize) {
    for port in 40000..40000 + MAX_PROOF_PINGS as u16 {
        let enr = record_at(
            &SecretKey::new(&mut rand::rng()),
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        );
        let contact = Contact::from_enr(net.nodes[node].service.ip_mode, enr).unwrap();
        net.nodes[node].service.start_request(
            net.now,
            contact,
            RequestKind::Ping {
                callback: None,
                provoked_by: Some(Ipv4Addr::LOCALHOST.into()),
                incoming: true,
            },
        );
    }
    net.run();
}

/// Returns a net of dual-stack node 0 and one node on each of the IPv4 addresses `ips`, each of
/// which contacted node 0. Their records prefer an IPv6 socket nobody listens on, each in another
/// subnet, so that the proof pings of node 0 stay in flight.
fn net_with_unanswered_proof_pings(ips: &[[u8; 4]]) -> Net {
    let mut nodes = vec![TestNode::dual_stack(30001)];
    for (i, ip) in ips.iter().enumerate() {
        let key = SecretKey::new(&mut rand::rng());
        let enr = Enr::builder()
            .ip4(Ipv4Addr::from(*ip))
            .udp4(30303)
            .ip6(Ipv6Addr::new(0x2001, 0xdb8, i as u16, 0, 0, 0, 0, 1))
            .udp6(30303)
            .build(&key)
            .unwrap();
        nodes.push(TestNode::with_enr(key, enr, v4(*ip), false));
    }
    let mut net = Net::with_nodes(nodes);
    for i in 1..=ips.len() {
        let _ = net.ping(i, 0).try_recv().unwrap().unwrap();
    }
    net
}

/// Returns the addresses of the nodes that provoked the proof pings `node` has in flight, sorted.
fn provoked_proof_pings(node: &TestNode) -> Vec<IpAddr> {
    let mut provoked = node
        .service
        .requests
        .values()
        .filter_map(|request| match request.kind {
            RequestKind::Ping { provoked_by, .. } => provoked_by,
            _ => None,
        })
        .collect::<Vec<_>>();
    provoked.sort();
    provoked
}

/// Returns a net of two dual-stack nodes, node 1's id and its IPv4 and IPv6 sockets. Node 0 holds a
/// session it initiated with node 1 on IPv4 whose record prefers IPv6, but node 1 is not a member
/// of its table.
fn dual_stack_net_with_unproven_node() -> (Net, NodeId, SocketAddr, SocketAddr) {
    let mut net = Net::with_nodes(vec![TestNode::dual_stack(30001), TestNode::dual_stack(30002)]);
    let id = net.nodes[1].id();
    let (v4, v6) = (net.nodes[1].addr, net.nodes[1].addr6.unwrap());
    // Node 1 holds node 0 already, so it does not ping node 0 back.
    net.nodes[1].insert_connected(net.nodes[0].enr());

    // Node 0 learns node 1's record, but the ping to its preferred socket is lost.
    net.unreachable.insert(v6);
    let (callback, mut record) = oneshot::channel();
    let command = Command::RequestEnr {
        node_id: id,
        public_key: net.nodes[1].enr().public_key(),
        socket: v4,
        callback,
    };
    net.command(0, command);
    assert_eq!(record.try_recv().unwrap().unwrap(), net.nodes[1].enr());
    net.advance(REQUEST_TIMEOUT);
    net.unreachable.remove(&v6);
    (net, id, v4, v6)
}

/// Like [`dual_stack_net_with_unproven_node`], and node 0 has [`MAX_PROOF_PINGS`] proof pings in
/// flight.
fn dual_stack_net_with_unproven_node_and_full_cap() -> (Net, NodeId, SocketAddr, SocketAddr) {
    let (mut net, id, v4, v6) = dual_stack_net_with_unproven_node();
    fill_proof_pings(&mut net, 0);
    (net, id, v4, v6)
}

/// Returns a net of two dual-stack nodes, node 1's id, the record of node 1 that node 0's table
/// holds as a connected member, and node 1's IPv4 and IPv6 sockets. That record has only the IPv4
/// socket. Node 1's own record is newer and prefers its IPv6 socket.
fn dual_stack_net_with_outdated_member() -> (Net, NodeId, Enr<SecretKey>, SocketAddr, SocketAddr) {
    let net = Net::with_nodes(vec![TestNode::dual_stack(30001), TestNode::dual_stack(30002)]);
    let id = net.nodes[1].id();
    let (v4, v6) = (net.nodes[1].addr, net.nodes[1].addr6.unwrap());
    // Node 1 holds node 0 already, so it does not ping node 0 back.
    net.nodes[1].insert_connected(net.nodes[0].enr());

    let key = net.nodes[1].key;
    let old = record_at(&key, v4);
    net.nodes[1].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();
    assert!(old.seq() < net.nodes[1].enr().seq());
    assert_eq!(
        net.nodes[0].insert(old.clone(), ConnectionState::Connected),
        InsertResult::Inserted
    );
    (net, id, old, v4, v6)
}

/// Returns a node on `socket` whose node id is at log2 `distance` from `local`.
fn node_at(local: NodeId, distance: u64, socket: SocketAddr) -> TestNode {
    let key = key_at_distance(local, distance);
    TestNode::with_enr(key, record_at(&key, socket), socket, false)
}

/// Returns the socket on port 30303 of an IPv4 address.
fn v4(ip: [u8; 4]) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::from(ip), 30303))
}

/// Returns the socket on port 30303 of an IPv6 address.
fn v6(ip: &str) -> SocketAddr {
    SocketAddr::new(ip.parse().unwrap(), 30303)
}

/// Asserts that no bucket of `node` holds more than [`MAX_NODES_PER_SUBNET_BUCKET`] members of one
/// IPv4 /24 or IPv6 /48 outside the local network, and the table no more than
/// [`MAX_NODES_PER_SUBNET_TABLE`].
fn assert_subnet_limits(node: &TestNode) {
    let ip_mode = node.service.ip_mode;
    let subnet = |enr: &Enr<SecretKey>| match ip_mode.get_contactable_addr(enr)?.ip() {
        IpAddr::V4(ip) if !(ip.is_loopback() || ip.is_private() || ip.is_link_local()) => {
            Some(ip.octets()[..3].to_vec())
        }
        IpAddr::V6(ip)
            if !(ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()) =>
        {
            Some(ip.octets()[..6].to_vec())
        }
        _ => None,
    };
    let kbuckets = node.service.shared.kbuckets.read();
    let mut table = HashMap::<Vec<u8>, usize>::new();
    for bucket in kbuckets.buckets_iter() {
        let mut in_bucket = HashMap::<Vec<u8>, usize>::new();
        for subnet in bucket.iter().filter_map(|node| subnet(&node.value)) {
            *in_bucket.entry(subnet.clone()).or_default() += 1;
            *table.entry(subnet).or_default() += 1;
        }
        assert!(in_bucket.values().all(|n| *n <= MAX_NODES_PER_SUBNET_BUCKET), "{in_bucket:?}");
    }
    assert!(table.values().all(|n| *n <= MAX_NODES_PER_SUBNET_TABLE), "{table:?}");
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn ping_establishes_session_and_proves_both_nodes() {
    let mut net = Net::new(2);
    let pong = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(pong, Pong { enr_seq: 1, recipient: net.nodes[0].addr });

    // The incoming side answers first and pings strictly after its response, once.
    assert_eq!(
        net.conversation(0, 1),
        [(0, "RANDOM"), (1, "WHOAREYOU"), (0, "HANDSHAKE"), (1, "PONG"), (1, "PING"), (0, "PONG")]
    );
    let (a, b) = (net.nodes[0].id(), net.nodes[1].id());
    let a_enr = net.nodes[0].enr();
    let b_enr = net.nodes[1].enr();
    assert!(net.nodes[0].table_status(b).unwrap().is_connected());
    assert!(!net.nodes[0].table_status(b).unwrap().is_incoming());
    assert!(net.nodes[1].table_status(a).unwrap().is_connected());
    assert!(net.nodes[1].table_status(a).unwrap().is_incoming());

    let events = net.nodes[0].take_events();
    assert!(matches!(
        &events[..],
        [
            Event::SessionEstablished(enr, socket),
            Event::NodeInserted { node_id, replaced: None },
        ] if *enr == b_enr && *socket == net.nodes[1].addr && *node_id == b
    ));
    let events = net.nodes[1].take_events();
    assert!(matches!(
        &events[..],
        [
            Event::SessionEstablished(enr, socket),
            Event::NodeInserted { node_id, replaced: None },
        ] if *enr == a_enr && *socket == net.nodes[0].addr && *node_id == a
    ));
    assert_eq!(net.nodes[0].table_record(b), Some(b_enr));
    assert_eq!(net.nodes[0].service.shared.active_sessions.load(Ordering::Relaxed), 1);
    assert_eq!(net.nodes[1].service.shared.active_sessions.load(Ordering::Relaxed), 1);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn second_request_waits_for_handshake() {
    let mut net = Net::new(2);
    let (callback, mut ping) = oneshot::channel();
    let enr = net.nodes[1].enr();
    net.nodes[0].service.on_command(net.now, Command::Ping { enr, callback: Some(callback) });
    let mut talk = net.talk_req(0, 1, b"hi");
    // Dropping the request answers it.
    drop(net.nodes[1].take_events());
    net.run();
    assert_eq!(ping.try_recv().unwrap().unwrap().recipient, net.nodes[0].addr);
    assert_eq!(talk.try_recv().unwrap(), Ok(Vec::new()));
    // One handshake, the second request goes over the new session.
    assert_eq!(net.labels(0, 1), ["RANDOM", "HANDSHAKE", "TALKREQ", "PONG"]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn request_enr_with_and_without_session() {
    let mut net = Net::new(2);
    let enr = net.request_enr(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(enr, net.nodes[1].enr());
    assert_eq!(net.labels(0, 1), ["RANDOM", "HANDSHAKE", "PONG"]);
    assert_eq!(net.labels(1, 0), ["WHOAREYOU", "NODES", "PING"]);

    let enr = net.request_enr(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(enr, net.nodes[1].enr());
    assert_eq!(net.labels(0, 1).last(), Some(&"FINDNODE"));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn findnode_response_is_split_into_packets() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    // Fill node 1's table with large records.
    for _ in 0..64 {
        net.nodes[1].insert_connected(padded_record(&SecretKey::new(&mut rand::rng()), 30303));
    }
    let distances = Distances::new((241..=256).rev()).unwrap();
    let contact = Contact::from_enr(IpMode::Ip4, net.nodes[1].enr()).unwrap();
    net.nodes[0].service.start_request(
        net.now,
        contact,
        RequestKind::find_node(distances, FindNodePurpose::Refresh),
    );
    net.run();

    let nodes = net
        .log
        .iter()
        .filter(|sent| sent.description.label == "NODES")
        .map(|sent| {
            assert!(sent.bytes.len() <= MAX_PACKET_SIZE);
            sent.description.nodes.unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(nodes.len(), usize::from(MAX_NODES_PACKETS));
    assert!(nodes.iter().all(|(total, _)| *total == MAX_NODES_PACKETS));
    assert_eq!(nodes.iter().map(|(_, records)| records).sum::<usize>(), QUERY_RESULTS);
    assert!(net.nodes[0].service.requests.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn findnode_at_distance_zero_and_empty_distances() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    for distances in [Distances::new([0, 256]).unwrap(), Distances::default()] {
        let contact = Contact::from_enr(IpMode::Ip4, net.nodes[1].enr()).unwrap();
        net.nodes[0].service.start_request(
            net.now,
            contact,
            RequestKind::find_node(distances, FindNodePurpose::Refresh),
        );
        net.run();
    }
    let nodes = net.log.iter().filter_map(|sent| sent.description.nodes).collect::<Vec<_>>();
    // Distance zero yields the responder's record, its table holds only the requester. An empty
    // request still gets one empty NODES message.
    assert_eq!(nodes, [(1, 1), (1, 0)]);
    assert!(net.nodes[0].service.requests.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn talk_request_is_answered() {
    let mut net = Net::new(2);
    let mut dropped = net.talk_req(0, 1, b"hi");
    let Some(Event::TalkRequest(request)) =
        net.nodes[1].take_events().into_iter().find(|e| matches!(e, Event::TalkRequest(_)))
    else {
        panic!("no talk request")
    };
    assert_eq!((request.protocol(), request.body()), (&b"proto"[..], &b"hi"[..]));
    assert_eq!(*request.node_id(), net.nodes[0].id());
    assert_eq!(request.socket(), net.nodes[0].addr);
    assert_eq!(dropped.try_recv(), Err(TryRecvError::Empty));
    drop(request);
    net.run();
    assert_eq!(dropped.try_recv().unwrap(), Ok(Vec::new()));

    let mut answered = net.talk_req(0, 1, b"again");
    let Some(Event::TalkRequest(request)) =
        net.nodes[1].take_events().into_iter().find(|e| matches!(e, Event::TalkRequest(_)))
    else {
        panic!("no talk request")
    };
    request.respond(b"yo".to_vec());
    net.run();
    assert_eq!(answered.try_recv().unwrap(), Ok(b"yo".to_vec()));
    assert_eq!(net.labels(1, 0).iter().filter(|label| **label == "TALKRESP").count(), 2);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn oversized_talk_request_is_rejected() {
    let mut net = Net::new(2);
    let (callback, mut rx) = oneshot::channel();
    let enr = net.nodes[1].enr();
    let request = vec![0; MAX_MESSAGE_SIZE];
    net.command(0, Command::TalkReq { enr, protocol: b"p".to_vec(), request, callback });
    assert_eq!(rx.try_recv().unwrap(), Err(RequestError::MessageTooLarge));
    assert!(net.log.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn whoareyou_resend_is_byte_identical() {
    let mut net = Net::new(2);
    net.unreachable.insert(net.nodes[0].addr);
    let _ping = net.ping(0, 1);
    let mut random = net.log[0].bytes.clone();
    let challenge = net.log[1].bytes.clone();
    assert_eq!(challenge.len(), MIN_PACKET_SIZE);

    // The same packet again, e.g. a retransmission, gets the identical challenge.
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    net.deliver(a, b, &mut random.clone());
    net.run();
    assert_eq!(net.log.last().unwrap().bytes, challenge);

    // So does another packet of the node, with another nonce.
    let mut other = Vec::new();
    encode_random_packet(&mut other, &HeaderMask::new(&net.nodes[1].id()), &net.nodes[0].id());
    net.deliver(a, b, &mut other);
    net.run();
    assert_eq!(net.log.last().unwrap().bytes, challenge);

    // An expired challenge is replaced.
    net.now += REQUEST_TIMEOUT;
    net.deliver(a, b, &mut random);
    net.run();
    let last = &net.log.last().unwrap().bytes;
    assert_eq!(last.len(), MIN_PACKET_SIZE);
    assert_ne!(*last, challenge);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn handshake_needs_a_pending_challenge() {
    let mut net = Net::new(2);
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    let handshake = net.log.iter().find(|sent| sent.description.label == "HANDSHAKE").unwrap();
    let mut handshake = handshake.bytes.clone();

    // A replayed handshake finds no challenge and gets no answer.
    let sent = net.log.len();
    net.deliver(a, b, &mut handshake);
    net.run();
    assert_eq!(net.log.len(), sent + 1);
    // The session survives the replay.
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(0, 1).last(), Some(&"PING"));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn forged_handshake_keeps_the_challenge() {
    let mut net = Net::new(2);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    // Node 1 challenges node 0, whose handshake never reaches node 1.
    net.unreachable.insert(a);
    let mut ping = net.ping(0, 1);
    net.unreachable.clear();
    net.unreachable.insert(b);
    let mut challenge = net.log[1].bytes.clone();
    net.deliver(b, a, &mut challenge);
    net.run();
    net.unreachable.clear();
    assert_eq!(net.labels(0, 1), ["RANDOM", "HANDSHAKE"]);
    let mut handshake = net.log.last().unwrap().bytes.clone();

    // The id signature follows the masking IV, the static header, the source id and the two size
    // bytes, and the header mask is a stream cipher, so the flipped bit stays in place.
    let mut forged = handshake.clone();
    forged[MASKING_IV_SIZE + STATIC_HEADER_SIZE + 32 + 2] ^= 1;
    net.deliver(a, b, &mut forged);
    net.run();
    assert_eq!(ping.try_recv(), Err(TryRecvError::Empty));

    // The forged packet did not cost node 1 its challenge.
    net.deliver(a, b, &mut handshake);
    net.run();
    let _ = ping.try_recv().unwrap().unwrap();
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn forged_handshakes_drop_the_challenge() {
    let mut net = Net::new(2);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    // Node 1 challenges node 0, whose handshake never reaches node 1.
    net.unreachable.insert(a);
    let mut ping = net.ping(0, 1);
    net.unreachable.clear();
    net.unreachable.insert(b);
    let mut challenge = net.log[1].bytes.clone();
    net.deliver(b, a, &mut challenge);
    net.run();
    net.unreachable.clear();
    let mut handshake = net.log.last().unwrap().bytes.clone();
    let key = session_key(&net, 0);

    let mut forged = handshake.clone();
    forged[MASKING_IV_SIZE + STATIC_HEADER_SIZE + 32 + 2] ^= 1;
    for failures in 1..=MAX_HANDSHAKE_FAILURES {
        net.deliver(a, b, &mut forged.clone());
        net.run();
        let challenge = net.nodes[1].service.challenges.peek(&key).map(|c| c.failures);
        let expected = (failures < MAX_HANDSHAKE_FAILURES).then_some(failures);
        assert_eq!(challenge, expected);
    }

    // The genuine handshake finds no challenge any more and gets no answer.
    net.deliver(a, b, &mut handshake);
    net.run();
    assert_eq!(ping.try_recv(), Err(TryRecvError::Empty));
    assert!(net.nodes[1].service.sessions.peek(&key).is_none());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn handshake_without_record_needs_a_known_record() {
    // Node 1 knows node 0's record with the current sequence number, so node 0 leaves it out.
    let mut net = Net::new(2);
    net.nodes[1].insert_connected(net.nodes[0].enr());
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    let handshake = net.log.iter().find(|sent| sent.description.label == "HANDSHAKE").unwrap();
    assert!(handshake.bytes.len() < 200, "handshake carried a record");

    // A node whose challenge carried no known record drops a handshake without one.
    let mut net = Net::new(2);
    net.nodes[1].insert_connected(net.nodes[0].enr());
    net.unreachable.insert(net.nodes[0].addr);
    let mut ping = net.ping(0, 1);
    net.unreachable.clear();
    let key = (net.nodes[0].id(), net.nodes[0].addr);
    net.nodes[1].service.challenges.peek_mut(&key).unwrap().enr = None;
    let mut challenge = net.log[1].bytes.clone();
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    net.deliver(b, a, &mut challenge);
    net.run();
    assert_eq!(net.labels(0, 1), ["RANDOM", "HANDSHAKE"]);
    // The challenge, dropped and then delivered by hand.
    assert_eq!(net.labels(1, 0), ["WHOAREYOU", "WHOAREYOU"]);
    assert!(net.nodes[1].service.sessions.is_empty());
    assert_eq!(ping.try_recv(), Err(TryRecvError::Empty));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn sessions_are_per_socket() {
    // Node 1 and node 2 share a key, i.e. one node reachable on two sockets.
    let key = SecretKey::new(&mut rand::rng());
    let enr = |port| Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(port).build(&key).unwrap();
    let mut net = Net::with_nodes(vec![
        TestNode::new(30001),
        TestNode::with_enr(key, enr(30002), SocketAddr::from((Ipv4Addr::LOCALHOST, 30002)), false),
        TestNode::with_enr(key, enr(30003), SocketAddr::from((Ipv4Addr::LOCALHOST, 30003)), false),
    ]);
    let first = net.ping(1, 0).try_recv().unwrap().unwrap();
    let second = net.ping(2, 0).try_recv().unwrap().unwrap();
    assert_eq!(first.recipient.port(), 30002);
    assert_eq!(second.recipient.port(), 30003);
    let id = net.nodes[1].id();
    let sessions = &net.nodes[0].service.sessions;
    assert!(sessions.contains(&(id, net.nodes[1].addr)));
    assert!(sessions.contains(&(id, net.nodes[2].addr)));
    // Each socket did its own handshake.
    assert_eq!(net.labels(1, 0)[..2], ["RANDOM", "HANDSHAKE"]);
    assert_eq!(net.labels(2, 0)[..2], ["RANDOM", "HANDSHAKE"]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn lost_session_is_reestablished() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    // Node 1 restarts with the same key and record.
    let key = net.nodes[1].key;
    let enr = net.nodes[1].enr();
    net.nodes[1] = TestNode::with_enr(key, enr, net.nodes[1].addr, false);
    let start = net.log.len();

    let pong = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(pong.recipient, net.nodes[0].addr);
    let labels = net.log[start..]
        .iter()
        .map(|sent| (sent.from == net.nodes[0].addr, sent.description.label))
        .collect::<Vec<_>>();
    assert_eq!(
        labels[..4],
        [(true, "RANDOM"), (false, "WHOAREYOU"), (true, "HANDSHAKE"), (false, "PONG")]
    );
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn requests_on_a_lost_session_are_sent_again() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    // Node 1 restarts with the same key and record: it lost the session.
    let key = net.nodes[1].key;
    let enr = net.nodes[1].enr();
    net.nodes[1] = TestNode::with_enr(key, enr, b, false);
    // Two requests go out on the old session before node 1's challenge arrives.
    net.unreachable.insert(a);
    let start = net.log.len();
    let mut first = net.ping(0, 1);
    let mut second = net.ping(0, 1);
    let mut challenge = net.log[start..]
        .iter()
        .find(|sent| sent.description.label == "WHOAREYOU")
        .unwrap()
        .bytes
        .clone();
    net.unreachable.clear();
    net.deliver(b, a, &mut challenge);
    net.run();
    assert_eq!(first.try_recv().unwrap().unwrap().recipient, a);
    assert_eq!(second.try_recv().unwrap().unwrap().recipient, a);
    assert!(net.nodes[0].service.requests.is_empty());
    assert!(net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn crossed_handshakes_keep_one_session() {
    let mut net = Net::new(2);
    // Both nodes ping the other before they hear from it, so their handshakes cross.
    let (callback, mut first) = oneshot::channel();
    let enr = net.nodes[1].enr();
    net.nodes[0].service.on_command(net.now, Command::Ping { enr, callback: Some(callback) });
    let (callback, mut second) = oneshot::channel();
    let enr = net.nodes[0].enr();
    net.nodes[1].service.on_command(net.now, Command::Ping { enr, callback: Some(callback) });
    net.run();
    assert_eq!(first.try_recv().unwrap().unwrap().recipient, net.nodes[0].addr);
    assert_eq!(second.try_recv().unwrap().unwrap().recipient, net.nodes[1].addr);
    assert!(net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
    assert!(net.nodes[1].table_status(net.nodes[0].id()).unwrap().is_connected());
    // Both hold the same session: neither needs a handshake for its next request.
    let start = net.log.len();
    net.ping(0, 1).try_recv().unwrap().unwrap();
    net.ping(1, 0).try_recv().unwrap().unwrap();
    let labels = net.log[start..].iter().map(|sent| sent.description.label).collect::<Vec<_>>();
    assert_eq!(labels, ["PING", "PONG", "PING", "PONG"]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn stale_session_does_not_win_a_crossed_handshake() {
    let mut net = Net::new(2);
    // Node `x` has the lower id, the one whose session wins a crossed handshake.
    let (x, y) = if net.nodes[0].id().raw() < net.nodes[1].id().raw() { (0, 1) } else { (1, 0) };
    let (x_addr, y_addr) = (net.nodes[x].addr, net.nodes[y].addr);
    // The challenge of `y` for the random packet of `x` is lost.
    net.unreachable.insert(x_addr);
    let start = net.log.len();
    let mut ping = net.ping(x, y);
    let mut challenge = net.log[start..]
        .iter()
        .find(|sent| sent.description.label == "WHOAREYOU")
        .unwrap()
        .bytes
        .clone();
    // `x` answers it later, but its handshake is lost too: it holds a session `y` never got.
    net.unreachable.clear();
    net.unreachable.insert(y_addr);
    net.deliver(y_addr, x_addr, &mut challenge);
    net.run();
    assert!(net.nodes[x].service.sessions.peek(&session_key(&net, y)).is_some());
    // The request that came with that session times out and no longer keeps it in flight.
    net.unreachable.clear();
    net.advance(REQUEST_TIMEOUT);
    assert_eq!(ping.try_recv().unwrap(), Err(RequestError::Timeout));
    // `y` starts a handshake of its own, and `x` takes its session instead of keeping the stale
    // one.
    let pong = net.ping(y, x).try_recv().unwrap().unwrap();
    assert_eq!(pong.recipient, y_addr);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn whoareyou_is_answered_once() {
    let mut net = Net::new(2);
    net.unreachable.insert(net.nodes[1].addr);
    let _ping = net.ping(0, 1);
    let mut random = net.log[0].bytes.clone();
    net.unreachable.clear();
    // Node 1 answers the random packet with a challenge, delivered twice.
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    net.deliver(a, b, &mut random);
    let mut challenge = net.nodes[1].service.outbox().iter().next().unwrap().1.to_vec();
    net.nodes[1].service.clear_outbox();
    net.deliver(b, a, &mut challenge.clone());
    let handshakes = net.nodes[0].service.outbox().len();
    net.deliver(b, a, &mut challenge);
    assert_eq!(net.nodes[0].service.outbox().len(), handshakes);
    assert_eq!(handshakes, 1);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn unexpected_whoareyou_is_ignored() {
    let mut net = Net::new(2);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    let mut packet = Vec::new();
    encode_whoareyou_packet(&mut packet, &HeaderMask::new(&net.nodes[0].id()), &[7; 12], 0);
    net.deliver(b, a, &mut packet);
    assert!(net.nodes[0].service.outbox().is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn whoareyou_is_matched_by_socket_and_nonce() {
    let mut net = Net::new(3);
    let (a, b, c) = (net.nodes[0].addr, net.nodes[1].addr, net.nodes[2].addr);
    net.unreachable.extend([b, c]);
    let mut first = net.ping(0, 1);
    let _second = net.ping(0, 2);
    let mut random = net.log[0].bytes.clone();
    net.unreachable.clear();
    // The packet to node 2 happens to carry the nonce of the packet to node 1.
    let service = &mut net.nodes[0].service;
    let nonce = service
        .requests
        .values()
        .find(|request| request.contact.socket == b)
        .unwrap()
        .nonce
        .unwrap();
    let (&id, request) =
        service.requests.iter_mut().find(|(_, request)| request.contact.socket == c).unwrap();
    request.track_nonce(&mut service.nonces, id, nonce);
    // Node 1 challenges its packet, which node 0 still answers.
    net.deliver(a, b, &mut random);
    net.run();
    assert_eq!(first.try_recv().unwrap().unwrap().recipient, a);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn timeout_fails_without_resending_and_keeps_session() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let b = net.nodes[1].id();
    net.unreachable.insert(net.nodes[1].addr);
    let start = net.log.len();
    let mut ping = net.ping(0, 1);
    net.advance(REQUEST_TIMEOUT - Duration::from_millis(1));
    assert_eq!(ping.try_recv(), Err(TryRecvError::Empty));
    net.advance(Duration::from_millis(1));
    assert_eq!(ping.try_recv().unwrap(), Err(RequestError::Timeout));
    assert_eq!(net.log.len() - start, 1);
    assert!(!net.nodes[0].table_status(b).unwrap().is_connected());
    assert!(net.nodes[0].service.requests.is_empty());
    // The session stays, the next request uses it and the answer marks the node connected again.
    assert!(net.nodes[0].service.sessions.peek(&session_key(&net, 1)).is_some());
    net.unreachable.clear();
    let start = net.log.len();
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(net.log[start].description.label, "PING");
    assert!(net.nodes[0].table_status(b).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn handshake_restarts_the_request_timeout() {
    let mut net = Net::new(2);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    net.unreachable.insert(a);
    let mut ping = net.ping(0, 1);
    let mut challenge = net.log[1].bytes.clone();
    assert_eq!(net.log[1].description.label, "WHOAREYOU");

    // The challenge arrives late and node 0 answers it, but the response does not reach node 0.
    net.advance(Duration::from_millis(600));
    net.unreachable.clear();
    net.deliver(b, a, &mut challenge);
    net.unreachable.insert(a);
    net.run();
    let mut pong =
        net.log.iter().rev().find(|sent| sent.description.label == "PONG").unwrap().bytes.clone();

    // The request started 1.2 s ago, which is more than the timeout, but only 0.6 s since the
    // handshake packet.
    net.advance(Duration::from_millis(600));
    assert_eq!(ping.try_recv(), Err(TryRecvError::Empty));
    net.unreachable.clear();
    net.deliver(b, a, &mut pong);
    net.run();
    let _ = ping.try_recv().unwrap().unwrap();
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn timeout_on_another_socket_keeps_the_member_connected() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    // A record of node 1 with a socket nobody listens on, as a lookup may return it.
    let key = net.nodes[1].key;
    let stale = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(1).build(&key).unwrap();
    let (callback, mut ping) = oneshot::channel();
    net.command(0, Command::Ping { enr: stale, callback: Some(callback) });
    net.advance(REQUEST_TIMEOUT);
    assert_eq!(ping.try_recv().unwrap(), Err(RequestError::Timeout));
    assert!(net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn timeout_marks_a_pending_node_disconnected() {
    let mut net = Net::new(2);
    // Node 1 is the connected pending node of node 0's full far bucket.
    let key = net.nodes[0].far_key();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 30002));
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30002).build(&key).unwrap();
    net.nodes[1] = TestNode::with_enr(key, enr.clone(), addr, false);
    net.nodes[0].fill_far_bucket(None);
    let result = net.nodes[0].insert(enr.clone(), ConnectionState::Connected);
    assert!(matches!(result, InsertResult::Pending { .. }));
    // It does not answer, so the ping times out.
    net.unreachable.insert(addr);
    let (callback, mut ping) = oneshot::channel();
    net.command(0, Command::Ping { enr, callback: Some(callback) });
    net.advance(REQUEST_TIMEOUT);
    assert_eq!(ping.try_recv().unwrap(), Err(RequestError::Timeout));
    let k = kbucket_key(net.nodes[1].id());
    let mut kbuckets = net.nodes[0].service.shared.kbuckets.write();
    let Entry::Pending(_, status) = kbuckets.entry(&k) else { panic!("pending") };
    assert!(!status.is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn lost_request_does_not_fail_answered_sibling() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    let peer = net.nodes[1].id();
    // The first request is lost on the way to node 1.
    net.unreachable.insert(b);
    let mut lost = net.ping(0, 1);
    net.unreachable.clear();
    net.advance(REQUEST_TIMEOUT - Duration::from_millis(100));
    // The second reaches node 1, its PONG is held back until the first timed out.
    net.unreachable.insert(a);
    let start = net.log.len();
    let mut sibling = net.ping(0, 1);
    let mut pong = net.log[start..]
        .iter()
        .find(|sent| sent.description.label == "PONG")
        .unwrap()
        .bytes
        .clone();
    net.unreachable.clear();
    net.advance(Duration::from_millis(100));
    assert_eq!(lost.try_recv().unwrap(), Err(RequestError::Timeout));
    assert!(!net.nodes[0].table_status(peer).unwrap().is_connected());

    let start = net.log.len();
    net.deliver(b, a, &mut pong);
    net.run();
    assert_eq!(sibling.try_recv().unwrap().unwrap().recipient, a);
    // Node 0 decrypted the PONG and sent nothing back.
    assert_eq!(net.log.len(), start + 1);
    assert!(net.nodes[0].table_status(peer).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn whoareyou_for_older_request_resends_handshake_starter() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    // Node 1 restarts with the same key and record: it lost the session.
    let key = net.nodes[1].key;
    let enr = net.nodes[1].enr();
    net.nodes[1] = TestNode::with_enr(key, enr, b, false);
    // The first request goes out on the old session, node 1's challenge for it is lost.
    net.unreachable.insert(a);
    let mut first = net.ping(0, 1);
    net.unreachable.clear();
    // Node 0 loses the session too, e.g. to eviction, so the second request starts a handshake.
    let session = session_key(&net, 1);
    net.nodes[0].service.sessions.remove(&session);
    let start = net.log.len();
    let mut second = net.ping(0, 1);
    // Node 1 resends its pending challenge, which names the first request's packet. The
    // handshake carries the first request, the second follows on the new session. Node 1 pings
    // node 0 to check the incoming session.
    let labels = net.log[start..]
        .iter()
        .map(|sent| (sent.from == a, sent.description.label))
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            (true, "RANDOM"),
            (false, "WHOAREYOU"),
            (true, "HANDSHAKE"),
            (true, "PING"),
            (false, "PONG"),
            (false, "PING"),
            (false, "PONG"),
            (true, "PONG"),
        ]
    );
    assert_eq!(first.try_recv().unwrap().unwrap().recipient, a);
    assert_eq!(second.try_recv().unwrap().unwrap().recipient, a);
    assert!(net.nodes[0].service.requests.is_empty());
    assert!(net.nodes[0].service.handshakes.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn requests_queued_behind_handshake_fail_with_it() {
    let mut net = Net::new(2);
    net.unreachable.insert(net.nodes[1].addr);
    let mut ping = net.ping(0, 1);
    let mut talk = net.talk_req(0, 1, b"hi");
    assert_eq!(net.log.len(), 1);
    net.advance(REQUEST_TIMEOUT);
    assert_eq!(ping.try_recv().unwrap(), Err(RequestError::Timeout));
    assert_eq!(talk.try_recv().unwrap(), Err(RequestError::Timeout));
    assert!(net.nodes[0].service.requests.is_empty());
    assert!(net.nodes[0].service.handshakes.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn unsolicited_nodes_are_ignored() {
    let mut net = Net::new(3);
    net.connect(0, 1);
    let injected = net.nodes[2].enr();
    let key = session_key(&net, 0);
    let records = [injected.clone()];
    let message = Message::Nodes {
        request_id: RequestId::random(),
        total: 1,
        records: Records::Decoded(Cow::Borrowed(&records)),
    };
    net.nodes[1].service.send_message(net.now, key, &message);
    net.run();
    assert_eq!(net.labels(1, 0).last(), Some(&"NODES"));
    assert!(net.nodes[0].table_status(injected.node_id()).is_none());
    assert!(net.labels(0, 2).is_empty());

    // Nor does a response to another node's request count.
    let mut net = Net::new(3);
    net.connect(0, 1);
    net.unreachable.insert(net.nodes[2].addr);
    let _ping = net.ping(0, 2);
    let request_id = *net.nodes[0].service.requests.keys().next().unwrap();
    let message = Message::Pong {
        request_id,
        enr_seq: 1,
        recipient_ip: Ipv4Addr::LOCALHOST.into(),
        recipient_port: 1,
    };
    net.nodes[1].service.send_message(net.now, key, &message);
    net.run();
    assert_eq!(net.nodes[0].service.requests.len(), 1);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn unmatched_nodes_are_dropped_undecoded() {
    let mut net = Net::new(3);
    net.connect(0, 1);
    // A FINDNODE to node 2 and a PING to node 1 stay in flight.
    net.unreachable.extend([net.nodes[0].addr, net.nodes[2].addr]);
    let contact = Contact::from_enr(IpMode::Ip4, net.nodes[2].enr()).unwrap();
    net.nodes[0].service.start_request(
        net.now,
        contact,
        RequestKind::find_node(Distances::new([0]).unwrap(), FindNodePurpose::Refresh),
    );
    let mut ping = net.ping(0, 1);
    net.unreachable.remove(&net.nodes[0].addr);
    let in_flight = net.nodes[0].service.requests.keys().copied().collect::<Vec<_>>();
    assert_eq!(in_flight.len(), 2);

    // Decoding the records would drop the first one for its signature.
    let record = net.nodes[2].enr();
    let list = [tampered(&record), alloy_rlp::encode(&record)].concat();
    let key = session_key(&net, 0);
    // Node 1 answers no request, the request to node 2 and its PING.
    for request_id in iter::once(RequestId::random()).chain(in_flight) {
        let message = Message::Nodes { request_id, total: 1, records: Records::Encoded(&list) };
        net.nodes[1].service.send_message(net.now, key, &message);
        net.run();
        // Node 0 decodes the message with its records left as they arrived.
        let sent = net.log.last().unwrap();
        let plaintext = net.nodes[0].plaintext(sent.from, &sent.bytes);
        assert_eq!(Message::decode(&plaintext).unwrap(), message);
    }

    assert_eq!(ping.try_recv(), Err(TryRecvError::Empty));
    let requests = &net.nodes[0].service.requests;
    assert_eq!(requests.len(), 2);
    assert!(requests.values().all(|request| match &request.kind {
        RequestKind::FindNode { responses, records, .. } => *responses == 0 && records.is_empty(),
        _ => true,
    }));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn solicited_nodes_skip_invalid_records() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    // Hold node 1's own response back.
    net.unreachable.insert(net.nodes[0].addr);
    let contact = Contact::from_enr(IpMode::Ip4, net.nodes[1].enr()).unwrap();
    net.nodes[0].service.start_request(
        net.now,
        contact,
        RequestKind::find_node(Distances::new([256]).unwrap(), FindNodePurpose::Refresh),
    );
    net.run();
    net.unreachable.clear();
    let request_id = *net.nodes[0].service.requests.keys().next().unwrap();

    let [first, bad, second, third] = [30003, 30004, 30005, 30006].map(|port| {
        let key = key_at_distance(net.nodes[1].id(), 256);
        record_at(&key, SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
    });
    let list = [alloy_rlp::encode(&first), tampered(&bad), alloy_rlp::encode(&second)].concat();
    let key = session_key(&net, 0);
    let message = Message::Nodes { request_id, total: 3, records: Records::Encoded(&list) };
    net.nodes[1].service.send_message(net.now, key, &message);
    net.run();
    let accepted = |net: &Net| match &net.nodes[0].service.requests[&request_id].kind {
        RequestKind::FindNode { responses, total, records, .. } => {
            (*responses, *total, records.clone())
        }
        _ => panic!("expected FINDNODE"),
    };
    assert_eq!(accepted(&net), (1, 3, vec![first.clone(), second.clone()]));

    // A record received before is not taken twice.
    let resent = [second.clone(), third.clone()];
    net.nodes[1].service.send_message(net.now, key, &nodes_message(request_id, 3, &resent));
    net.run();
    assert_eq!(accepted(&net), (2, 3, vec![first, second, third]));

    // The last of the three messages completes the request.
    net.nodes[1].service.send_message(net.now, key, &nodes_message(request_id, 3, &[]));
    net.run();
    assert!(net.nodes[0].service.requests.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn nodes_for_a_full_request_are_counted() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    // Hold node 1's own response back.
    net.unreachable.insert(net.nodes[0].addr);
    let contact = Contact::from_enr(IpMode::Ip4, net.nodes[1].enr()).unwrap();
    net.nodes[0].service.start_request(
        net.now,
        contact,
        RequestKind::find_node(Distances::new([256]).unwrap(), FindNodePurpose::Refresh),
    );
    net.run();
    net.unreachable.clear();
    let request_id = *net.nodes[0].service.requests.keys().next().unwrap();

    let records = (0..=QUERY_RESULTS as u16)
        .map(|i| {
            let key = key_at_distance(net.nodes[1].id(), 256);
            record_at(&key, SocketAddr::from((Ipv4Addr::LOCALHOST, 30003 + i)))
        })
        .collect::<Vec<_>>();
    let (wanted, surplus) = records.split_at(QUERY_RESULTS);
    let key = session_key(&net, 0);
    // Two messages fill the request, the third arrives when it is full.
    for chunk in wanted.chunks(QUERY_RESULTS / 2).chain(iter::once(surplus)) {
        net.nodes[1].service.send_message(net.now, key, &nodes_message(request_id, 4, chunk));
        net.run();
    }
    let RequestKind::FindNode { responses, total, records, .. } =
        &net.nodes[0].service.requests[&request_id].kind
    else {
        panic!("expected FINDNODE")
    };
    assert_eq!((*responses, *total), (3, 4));
    assert_eq!(records, wanted);

    // It still counts towards `total`: the fourth message completes the request.
    net.nodes[1].service.send_message(net.now, key, &nodes_message(request_id, 4, &[]));
    net.run();
    assert!(net.nodes[0].service.requests.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn uncontactable_nodes_are_never_contacted() {
    let mut net = Net::new(3);
    net.connect(0, 1);
    let key = SecretKey::new(&mut rand::rng());
    let no_endpoint = Enr::builder().build(&key).unwrap();
    let unspecified = Enr::builder().ip4(Ipv4Addr::UNSPECIFIED).udp4(30303).build(&key).unwrap();
    let zero_port = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(0).build(&key).unwrap();
    for enr in [no_endpoint.clone(), unspecified.clone(), zero_port.clone()] {
        let (callback, mut rx) = oneshot::channel();
        net.command(0, Command::Ping { enr, callback: Some(callback) });
        assert_eq!(rx.try_recv().unwrap(), Err(RequestError::NotContactable));
    }

    // Records without endpoint in a FINDNODE response are dropped.
    for enr in [no_endpoint, unspecified, zero_port] {
        net.nodes[1].insert_connected(enr);
    }
    let found = net.find_node(0, key.public_key().into()).try_recv().unwrap().unwrap();
    assert_eq!(found, [net.nodes[1].enr()]);
    assert!(net.log.iter().all(|sent| net.nodes.iter().any(|node| node.addr == sent.to)));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn incoming_session_without_matching_endpoint_is_not_pinged() {
    // Node 0 advertises no endpoint, node 2 advertises another port than it sends from.
    let key = SecretKey::new(&mut rand::rng());
    let silent = TestNode::with_enr(
        key,
        Enr::builder().build(&key).unwrap(),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 30001)),
        false,
    );
    let key = SecretKey::new(&mut rand::rng());
    let natted = TestNode::with_enr(
        key,
        Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(40000).build(&key).unwrap(),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 30003)),
        false,
    );
    let mut net = Net::with_nodes(vec![silent, TestNode::new(30002), natted]);
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    let _ = net.ping(2, 1).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(1, 0), ["WHOAREYOU", "PONG"]);
    assert_eq!(net.labels(1, 2), ["WHOAREYOU", "PONG"]);
    assert!(net.nodes[1].table_status(net.nodes[0].id()).is_none());
    assert!(net.nodes[1].table_status(net.nodes[2].id()).is_none());
    let events = net.nodes[1].take_events();
    assert!(matches!(&events[0], Event::SessionEstablished(_, socket) if socket.port() == 30001));
    assert!(matches!(&events[1], Event::UnverifiableEnr { socket, .. } if socket.port() == 30003));
    assert_eq!(events.len(), 2);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn incoming_node_with_a_pending_request_is_not_pinged() {
    let mut net = Net::new(2);
    let (a, b) = (net.nodes[0].addr, net.nodes[1].addr);
    // Node 0 has a request to node 1 waiting when node 1 contacts it.
    net.unreachable.insert(b);
    let _ping = net.ping(0, 1);
    let _incoming = net.ping(1, 0);
    let mut challenge =
        net.log.iter().find(|sent| sent.description.label == "WHOAREYOU").unwrap().bytes.clone();
    net.unreachable.remove(&b);
    net.deliver(a, b, &mut challenge);
    net.unreachable.insert(b);
    net.run();

    // The pending request is sent again on the new session and no second PING follows. The
    // challenge shows up twice, dropped and then delivered by hand.
    assert_eq!(net.labels(0, 1), ["RANDOM", "WHOAREYOU", "WHOAREYOU", "PONG", "PING"]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn incoming_node_is_pinged_despite_a_request_to_its_old_socket() {
    let mut net = Net::new(2);
    // Node 0 asks the socket a cached record of node 1 advertises, where nobody listens.
    let old_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 40000));
    let old = record_at(&net.nodes[1].key, old_addr);
    net.command(0, Command::Ping { enr: old, callback: None });

    // Node 1 contacts node 0 from its real socket, which still has to prove itself.
    let _incoming = net.ping(1, 0);
    assert_eq!(net.labels(0, 1), ["WHOAREYOU", "PONG", "PING"]);
    assert!(net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn proof_pings_are_capped() {
    let mut net = Net::new(3);
    fill_proof_pings(&mut net, 0);

    // The pings in flight use up the cap, so the node that contacts us is not pinged.
    let _ = net.ping(1, 0).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(0, 1), ["WHOAREYOU", "PONG"]);
    assert_eq!(net.nodes[0].table_status(net.nodes[1].id()), None);

    // Once they timed out, the next node is pinged and enters the table.
    net.advance(REQUEST_TIMEOUT);
    let _ = net.ping(2, 0).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(0, 2), ["WHOAREYOU", "PONG", "PING"]);
    assert!(net.nodes[0].table_status(net.nodes[2].id()).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn proof_pings_are_limited_per_subnet() {
    let net =
        net_with_unanswered_proof_pings(&[[8, 8, 8, 1], [8, 8, 8, 2], [8, 8, 8, 3], [8, 8, 9, 1]]);

    // The pings go to IPv6 sockets of different subnets, but count for the subnet the nodes
    // contacted us from.
    assert_eq!(
        provoked_proof_pings(&net.nodes[0]),
        [IpAddr::from([8, 8, 8, 1]), IpAddr::from([8, 8, 8, 2]), IpAddr::from([8, 8, 9, 1]),]
    );
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn proof_pings_of_the_local_network_are_not_limited_per_subnet() {
    let net = net_with_unanswered_proof_pings(&[[10, 0, 0, 1], [10, 0, 0, 2], [10, 0, 0, 3]]);
    assert_eq!(
        provoked_proof_pings(&net.nodes[0]),
        [IpAddr::from([10, 0, 0, 1]), IpAddr::from([10, 0, 0, 2]), IpAddr::from([10, 0, 0, 3])]
    );
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_node_is_proven_on_the_socket_requests_go_to() {
    let mut net = Net::with_nodes(vec![TestNode::dual_stack(30001), TestNode::dual_stack(30002)]);
    let id = net.nodes[1].id();
    // Node 1 holds node 0 already, so it does not ping node 0 back and only node 0's own ping to
    // the preferred socket can prove node 1.
    net.nodes[1].insert_connected(net.nodes[0].enr());
    // Node 0 only knows node 1's IPv4 socket, like that of a boot node given as an enode.
    let (callback, mut record) = oneshot::channel();
    let command = Command::RequestEnr {
        node_id: id,
        public_key: net.nodes[1].enr().public_key(),
        socket: net.nodes[1].addr,
        callback,
    };
    net.command(0, command);
    assert_eq!(record.try_recv().unwrap().unwrap(), net.nodes[1].enr());
    // The record prefers its IPv6 socket, where node 1 answered node 0's ping.
    assert!(net.nodes[0].table_status(id).unwrap().is_connected());
    let v6 = net.nodes[1].addr6.unwrap();
    assert!(net.nodes[0].service.sessions.peek(&(id, v6)).is_some());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_node_is_proven_despite_a_full_proof_ping_cap() {
    let mut net = Net::with_nodes(vec![TestNode::dual_stack(30001), TestNode::dual_stack(30002)]);
    let id = net.nodes[1].id();
    let v6 = net.nodes[1].addr6.unwrap();
    // Node 1 holds node 0 already, so it does not ping node 0 back.
    net.nodes[1].insert_connected(net.nodes[0].enr());
    fill_proof_pings(&mut net, 0);
    let (callback, mut record) = oneshot::channel();
    let command = Command::RequestEnr {
        node_id: id,
        public_key: net.nodes[1].enr().public_key(),
        socket: net.nodes[1].addr,
        callback,
    };
    net.command(0, command);
    assert_eq!(record.try_recv().unwrap().unwrap(), net.nodes[1].enr());

    // The application asked for the record, so the ping to the preferred socket is sent whatever
    // the cap.
    assert!(net.nodes[0].table_status(id).unwrap().is_connected());
    assert!(net.nodes[0].service.sessions.peek(&(id, v6)).is_some());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_proof_ping_after_a_proof_ping_is_capped() {
    let (mut net, id, v4, v6) = dual_stack_net_with_unproven_node_and_full_cap();
    assert_eq!(net.nodes[0].table_status(id), None);

    // The proof ping is answered from the other socket with the cap used up.
    let contact =
        Contact::from_enr(net.nodes[0].service.ip_mode, record_at(&net.nodes[1].key, v4)).unwrap();
    net.nodes[0].service.start_request(
        net.now,
        contact,
        RequestKind::Ping {
            callback: None,
            provoked_by: Some(Ipv4Addr::LOCALHOST.into()),
            incoming: true,
        },
    );
    net.run();
    assert_eq!(net.nodes[0].table_status(id), None);
    assert!(net.nodes[0].service.sessions.peek(&(id, v6)).is_none());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_proof_ping_after_a_record_refresh_is_capped() {
    let (mut net, id, v4, v6) = dual_stack_net_with_unproven_node_and_full_cap();
    assert_eq!(net.nodes[0].table_status(id), None);

    // The node asked for the refresh by reporting a newer record, so the ping to the preferred
    // socket is over the cap.
    net.nodes[0].service.refresh_enr(net.now, (id, v4));
    net.run();
    assert_eq!(net.nodes[0].table_status(id), None);
    assert!(net.nodes[0].service.sessions.peek(&(id, v6)).is_none());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_member_answering_on_its_table_socket_is_connected_again() {
    let (mut net, id, old, _, v6) = dual_stack_net_with_outdated_member();
    // The IPv4 session now holds the newer record of node 1, but the ping to the IPv6 socket it
    // prefers is lost.
    net.unreachable.insert(v6);
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    net.advance(REQUEST_TIMEOUT);
    fill_proof_pings(&mut net, 0);
    let _ = net.nodes[0].service.shared.kbuckets.write().update_node_status(
        &kbucket_key(id),
        ConnectionState::Disconnected,
        None,
    );

    // Node 1 answers where the table sends its requests, so it is connected again without the
    // proof ping to the socket its newer record prefers, which the full cap drops.
    net.unreachable.remove(&v6);
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    assert!(net.nodes[0].table_status(id).unwrap().is_connected());
    assert_eq!(net.nodes[0].table_record(id), Some(old));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_node_answering_our_request_on_its_other_socket_is_outgoing() {
    let (mut net, id, v4, v6) = dual_stack_net_with_unproven_node();
    assert_eq!(net.nodes[0].table_status(id), None);

    // Node 0 pings the IPv4 socket of an older record of node 1 on the session it initiated.
    let (callback, mut pong) = oneshot::channel();
    let enr = record_at(&net.nodes[1].key, v4);
    net.command(0, Command::Ping { enr, callback: Some(callback) });
    let _ = pong.try_recv().unwrap().unwrap();

    // Node 1 answered the ping to its preferred socket too. It never contacted node 0, so it is
    // not an incoming node.
    let status = net.nodes[0].table_status(id).unwrap();
    assert!(status.is_connected() && !status.is_incoming());
    assert!(net.nodes[0].service.sessions.peek(&(id, v6)).is_some());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_proof_ping_after_a_proof_ping_keeps_the_node_incoming() {
    let (mut net, id, v4, _) = dual_stack_net_with_unproven_node();

    // A proof ping to a node that contacted node 0 is answered from the other socket, on a
    // session node 0 initiated.
    let contact =
        Contact::from_enr(net.nodes[0].service.ip_mode, record_at(&net.nodes[1].key, v4)).unwrap();
    net.nodes[0].service.start_request(
        net.now,
        contact,
        RequestKind::Ping {
            callback: None,
            provoked_by: Some(Ipv4Addr::LOCALHOST.into()),
            incoming: true,
        },
    );
    net.run();
    let status = net.nodes[0].table_status(id).unwrap();
    assert!(status.is_connected() && status.is_incoming());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_incoming_node_is_pinged_on_the_socket_requests_go_to() {
    let mut net = Net::with_nodes(vec![TestNode::dual_stack(30001), TestNode::dual_stack(30002)]);
    let id = net.nodes[0].id();
    // Node 0 contacts node 1 on its IPv4 socket, the only one of its record node 0 knows.
    let key = net.nodes[1].key;
    let v4_only = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30002).build(&key).unwrap();
    let (callback, mut pong) = oneshot::channel();
    net.command(0, Command::Ping { enr: v4_only, callback: Some(callback) });
    assert_eq!(pong.try_recv().unwrap().unwrap().recipient, net.nodes[0].addr);
    // Node 1 learned node 0's record from the handshake and pings its preferred IPv6 socket.
    // It is an incoming node although node 1 initiated the session on that socket.
    let status = net.nodes[1].table_status(id).unwrap();
    assert!(status.is_connected() && status.is_incoming());
    let v6 = net.nodes[0].addr6.unwrap();
    assert!(net.nodes[1].service.sessions.peek(&(id, v6)).is_some());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_incoming_node_stays_incoming_after_a_record_request() {
    let mut net = Net::with_nodes(vec![TestNode::dual_stack(30001), TestNode::dual_stack(30002)]);
    let id = net.nodes[0].id();
    let (v4, v6) = (net.nodes[0].addr, net.nodes[0].addr6.unwrap());
    // Node 0 contacts node 1 on IPv4, and node 1's proof ping to its preferred socket is lost.
    net.unreachable.insert(v6);
    let key = net.nodes[1].key;
    let v4_only = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30002).build(&key).unwrap();
    let (callback, mut pong) = oneshot::channel();
    net.command(0, Command::Ping { enr: v4_only, callback: Some(callback) });
    let _ = pong.try_recv().unwrap().unwrap();
    net.advance(REQUEST_TIMEOUT);
    net.unreachable.remove(&v6);
    assert_eq!(net.nodes[1].table_status(id), None);

    // The application of node 1 asks for node 0's record on the session node 0 initiated. The
    // ping that follows proves node 0, which is still an incoming node.
    let (callback, mut record) = oneshot::channel();
    let command = Command::RequestEnr {
        node_id: id,
        public_key: net.nodes[0].enr().public_key(),
        socket: v4,
        callback,
    };
    net.command(1, command);
    assert_eq!(record.try_recv().unwrap().unwrap(), net.nodes[0].enr());
    let status = net.nodes[1].table_status(id).unwrap();
    assert!(status.is_connected() && status.is_incoming());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_member_moves_to_the_socket_its_newer_record_prefers() {
    let (mut net, id, _, _, v6) = dual_stack_net_with_outdated_member();

    // Node 1 answers on IPv4 and reports its newer record. Node 0 fetches it and pings the IPv6
    // socket it prefers, where node 1 answers too.
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    assert_eq!(net.nodes[0].table_record(id), Some(net.nodes[1].enr()));
    let status = net.nodes[0].table_status(id).unwrap();
    assert!(status.is_connected() && !status.is_incoming());
    assert!(net.nodes[0].service.sessions.peek(&(id, v6)).is_some());

    // Requests of the table go to the new socket now.
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    assert_eq!(net.log.last().unwrap().from, v6);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_disconnected_member_moves_after_answering_on_its_table_socket() {
    let (mut net, id, old, _, v6) = dual_stack_net_with_outdated_member();

    // The IPv4 session now holds the newer record, but the ping to the socket it prefers is lost.
    net.unreachable.insert(v6);
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    net.advance(REQUEST_TIMEOUT);
    assert_eq!(net.nodes[0].table_record(id), Some(old));

    // The member is disconnected, and answers on the socket the table contacts it on again.
    let _ = net.nodes[0].service.shared.kbuckets.write().update_node_status(
        &kbucket_key(id),
        ConnectionState::Disconnected,
        None,
    );
    net.unreachable.remove(&v6);
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    assert!(net.nodes[0].table_status(id).unwrap().is_connected());
    assert_eq!(net.nodes[0].table_record(id), Some(net.nodes[1].enr()));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_member_keeps_its_record_while_its_preferred_socket_is_silent() {
    let (mut net, id, old, _, v6) = dual_stack_net_with_outdated_member();
    net.unreachable.insert(v6);

    // Each answered request costs one ping to the silent socket, and the lost ping neither
    // disconnects the member nor changes its record.
    for pings in 1..=2 {
        net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
        net.run();
        assert_eq!(net.log.iter().filter(|sent| sent.to == v6).count(), pings);
        net.advance(REQUEST_TIMEOUT);
        assert_eq!(net.log.iter().filter(|sent| sent.to == v6).count(), pings);
        assert!(net.nodes[0].table_status(id).unwrap().is_connected());
        assert_eq!(net.nodes[0].table_record(id), Some(old.clone()));
    }
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_older_record_does_not_replace_the_table_record() {
    let (mut net, id, old, v4, v6) = dual_stack_net_with_outdated_member();
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    let current = net.nodes[1].enr();
    assert_eq!(net.nodes[0].table_record(id), Some(current.clone()));

    // Node 0 loses its IPv4 session and pings the older record, as it would after a lookup
    // returned it. Nothing else can move the member now.
    net.nodes[0].service.sessions.remove(&(id, v4));
    net.unreachable.insert(v6);
    let (callback, mut pong) = oneshot::channel();
    net.command(0, Command::Ping { enr: old, callback: Some(callback) });
    let _ = pong.try_recv().unwrap().unwrap();
    assert_eq!(net.nodes[0].table_record(id), Some(current));
    assert!(net.nodes[0].table_status(id).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn dual_stack_member_with_a_record_of_the_same_seq_is_not_pinged_on_its_other_socket() {
    let (mut net, id, _, v6) = dual_stack_net_with_unproven_node();
    // The IPv4 session of node 0 holds node 1's full record, which has the same seq.
    let old = record_at(&net.nodes[1].key, net.nodes[1].addr);
    assert_eq!(old.seq(), net.nodes[1].enr().seq());
    assert_eq!(
        net.nodes[0].insert(old.clone(), ConnectionState::Disconnected),
        InsertResult::Inserted
    );
    let before = net.log.iter().filter(|sent| sent.to == v6).count();

    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    assert!(net.nodes[0].table_status(id).unwrap().is_connected());
    assert_eq!(net.nodes[0].table_record(id), Some(old));
    assert_eq!(net.log.iter().filter(|sent| sent.to == v6).count(), before);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn banned_nodes_and_ips_get_no_answer() {
    let mut net = Net::new(2);
    let a = net.nodes[0].id();
    net.nodes[1].service.shared.bans.write().ban_node(a, net.now, None);
    let mut ping = net.ping(0, 1);
    assert_eq!(net.labels(1, 0), Vec::<&str>::new());
    net.advance(REQUEST_TIMEOUT);
    assert_eq!(ping.try_recv().unwrap(), Err(RequestError::Timeout));

    let mut net = Net::new(2);
    let ip = net.nodes[0].addr.ip();
    net.nodes[1].service.shared.bans.write().ban_ip(ip, net.now, Some(Duration::from_secs(10)));
    let _ping = net.ping(0, 1);
    assert!(net.labels(1, 0).is_empty());
    // Bans expire.
    net.advance(Duration::from_secs(10));
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();

    // Requests to banned nodes fail without sending.
    let mut net = Net::new(2);
    net.nodes[0].service.shared.bans.write().ban_node(net.nodes[1].id(), net.now, None);
    assert_eq!(net.ping(0, 1).try_recv().unwrap(), Err(RequestError::Banned));
    assert!(net.log.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn node_reenters_table_after_temporary_ban() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let peer = net.nodes[1].id();
    // What `Discv5::ban_with` does for a node, the session survives it.
    net.nodes[0].service.shared.bans.write().ban_node(peer, net.now, Some(Duration::from_secs(10)));
    net.nodes[0].service.shared.kbuckets.write().remove(&kbucket_key(peer));
    assert_eq!(net.ping(0, 1).try_recv().unwrap(), Err(RequestError::Banned));

    net.advance(Duration::from_secs(10));
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(0, 1).last(), Some(&"PING"));
    assert!(net.nodes[0].table_status(peer).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn node_banned_while_its_response_is_on_the_way_is_not_inserted() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let peer = net.nodes[1].id();
    let key = session_key(&net, 1);
    let remove =
        |net: &Net| net.nodes[0].service.shared.kbuckets.write().remove(&kbucket_key(peer));

    // Without a ban a proven node enters the table.
    remove(&net);
    net.nodes[0].service.on_proven(net.now, key, Origin::Own);
    assert!(net.nodes[0].table_status(peer).unwrap().is_connected());

    // The ban is recorded before it clears the table, so a response past the ingress check
    // finds the ban when it takes the table lock.
    remove(&net);
    net.nodes[0].service.shared.bans.write().ban_ip(key.1.ip(), net.now, None);
    net.nodes[0].service.on_proven(net.now, key, Origin::Own);
    assert_eq!(net.nodes[0].table_status(peer), None);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn newer_bans_never_lift_an_active_ban() {
    let now = Instant::now();
    let hour = Some(Duration::from_secs(3600));
    let node_id = |i: u32| {
        let mut raw = [0u8; 32];
        raw[..4].copy_from_slice(&i.to_be_bytes());
        NodeId::new(&raw)
    };
    let mut bans = Bans::default();
    for i in 0..20_000u32 {
        bans.ban_ip(IpAddr::from(Ipv4Addr::from(i)), now, hour);
        bans.ban_node(node_id(i), now, hour);
    }

    assert!((0..20_000u32).all(|i| bans.is_ip_banned(IpAddr::from(Ipv4Addr::from(i)), now)));
    assert!((0..20_000u32).all(|i| bans.is_node_banned(&node_id(i), now)));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn expired_bans_are_dropped_when_the_map_is_full() {
    let now = Instant::now();
    let second = Some(Duration::from_secs(1));
    let mut bans = Bans::default();
    let permanent = IpAddr::from(Ipv4Addr::from(0));
    bans.ban_ip(permanent, now, None);
    let mut next = 1u32;
    while next <= 100 || bans.ips.len() < bans.ips.capacity() {
        bans.ban_ip(IpAddr::from(Ipv4Addr::from(next)), now, second);
        next += 1;
    }

    let later = now + Duration::from_secs(1);
    let newest = IpAddr::from(Ipv4Addr::from(next));
    bans.ban_ip(newest, later, None);

    assert_eq!(bans.ips.len(), 2);
    assert!(bans.is_ip_banned(permanent, later));
    assert!(bans.is_ip_banned(newest, later));
    assert!(!bans.is_ip_banned(IpAddr::from(Ipv4Addr::from(1)), later));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn higher_enr_seq_triggers_refresh() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let a = net.nodes[0].id();
    let key = net.nodes[0].key;
    net.nodes[0].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();
    let new_enr = net.nodes[0].enr();
    assert_eq!(new_enr.seq(), 2);

    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(1, 0).last(), Some(&"FINDNODE"));
    assert_eq!(net.nodes[1].table_record(a), Some(new_enr));

    // A PONG with a higher sequence number triggers a refresh too.
    let b = net.nodes[1].id();
    let key = net.nodes[1].key;
    net.nodes[1].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(0, 1).last(), Some(&"FINDNODE"));
    assert_eq!(net.nodes[0].table_record(b), Some(net.nodes[1].enr()));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn record_refresh_is_requested_once_per_node() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let key = net.nodes[0].key;
    net.nodes[0].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();
    // Node 0 announces its newer record with every PING but receives nothing.
    net.unreachable.insert(net.nodes[0].addr);
    let refreshes =
        |net: &Net| net.labels(1, 0).iter().filter(|label| **label == "FINDNODE").count();
    for _ in 0..3 {
        drop(net.ping(0, 1));
    }
    assert_eq!(refreshes(&net), 1);

    // The request that timed out makes room for the next one.
    net.advance(REQUEST_TIMEOUT);
    assert!(net.nodes[1].service.refreshing.is_empty());
    drop(net.ping(0, 1));
    assert_eq!(refreshes(&net), 2);

    // So does the answered one.
    net.unreachable.clear();
    net.advance(REQUEST_TIMEOUT);
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(refreshes(&net), 3);
    assert_eq!(net.nodes[1].table_record(net.nodes[0].id()), Some(net.nodes[0].enr()));
    assert!(net.nodes[1].service.refreshing.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn member_record_from_a_handshake_replaces_the_table_record() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let b = net.nodes[1].id();
    let old = net.nodes[1].enr();
    let key = net.nodes[1].key;
    net.nodes[1].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();

    // Node 1 lost its session. Node 0 challenges its ping with the old seq, so the handshake
    // carries the newer record, which reaches the session of node 0 only.
    let session = session_key(&net, 0);
    net.nodes[1].service.sessions.remove(&session);
    let _ = net.ping(1, 0).try_recv().unwrap().unwrap();
    assert!(!net.labels(0, 1).contains(&"FINDNODE"));
    assert_eq!(net.nodes[0].table_record(b), Some(old));

    // The next request node 1 answers on that session replaces the table's record.
    net.nodes[0].service.ping_member(net.now, &kbucket_key(b));
    net.run();
    assert!(net.nodes[0].table_status(b).unwrap().is_connected());
    assert_eq!(net.nodes[0].table_record(b), Some(net.nodes[1].enr()));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn pong_of_a_node_outside_the_table_triggers_no_refresh() {
    // Node 1 can only become pending in the full bucket, never a member.
    let mut net = Net::new(1);
    net.nodes[0].fill_far_bucket(None);
    let key = net.nodes[0].far_key();
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30002).build(&key).unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 30002));
    net.nodes.push(TestNode::with_enr(key, enr, addr, false));
    let old = net.nodes[1].enr();
    net.nodes[1].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();

    // The PONG reports a newer record than the one node 0 knows.
    let (callback, mut ping) = oneshot::channel();
    net.command(0, Command::Ping { enr: old, callback: Some(callback) });
    assert_eq!(ping.try_recv().unwrap().unwrap().enr_seq, 2);
    assert!(net.nodes[0].table_status(net.nodes[1].id()).is_none());
    assert_eq!(net.labels(0, 1), ["RANDOM", "HANDSHAKE", "PONG"]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn request_id_is_echoed_byte_for_byte() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let key = session_key(&net, 0);
    for bytes in [&[][..], &[0, 0, 1][..], &[0xff; 8][..], &[0; 8][..]] {
        let request_id = RequestId::new(bytes).unwrap();
        let message = Message::Ping { request_id, enr_seq: 1 };
        net.nodes[1].service.send_message(net.now, key, &message);
        net.run();
        let pong = net.log.last().unwrap();
        assert_eq!(pong.description.label, "PONG");
        // Node 1 has no such request, so the PONG is logged and dropped.
        assert_eq!(pong.description.request_id.as_ref().unwrap().as_bytes(), bytes);
    }
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn table_nodes_are_pinged_periodically() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let start = net.labels(0, 1).len();
    net.advance(PING_INTERVAL);
    assert_eq!(net.labels(0, 1)[start..], ["PING", "PONG"]);
    // A node that stops answering is marked disconnected.
    net.unreachable.insert(net.nodes[1].addr);
    net.advance_by_steps(PING_INTERVAL + REQUEST_TIMEOUT, REQUEST_TIMEOUT);
    assert!(!net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn disconnected_members_keep_being_pinged() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    let b = net.nodes[1].id();
    // One lost ping marks node 1 disconnected.
    net.unreachable.insert(net.nodes[1].addr);
    net.advance(PING_INTERVAL);
    net.advance(REQUEST_TIMEOUT);
    assert!(!net.nodes[0].table_status(b).unwrap().is_connected());
    // It is pinged again at the next interval, and its answer connects it.
    net.unreachable.clear();
    net.advance(PING_INTERVAL);
    assert!(net.nodes[0].table_status(b).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn pending_node_of_full_bucket_is_left_alone() {
    let mut net = Net::new(1);
    net.nodes[0].fill_far_bucket(None);
    let key = net.nodes[0].far_key();
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30002).build(&key).unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 30002));
    net.nodes.push(TestNode::with_enr(key, enr, addr, false));
    let node_id = net.nodes[1].id();

    // The first answer makes the node pending, the second offers it again, which the table
    // refuses while the bucket is full. Neither touches the session.
    for _ in 0..2 {
        let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
        assert!(net.nodes[0].table_status(node_id).is_none());
        assert!(net.nodes[0].service.sessions.peek(&session_key(&net, 1)).is_some());
    }
    assert!(net.nodes[0].take_events().iter().all(|e| !matches!(e, Event::NodeInserted { .. })));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn disconnected_member_is_pinged_when_a_node_becomes_pending() {
    // Node 1 is the least recently connected member of node 0's full bucket, node 2 wants in.
    let mut net = Net::new(1);
    for port in [30002, 30003] {
        let key = net.nodes[0].far_key();
        let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(port).build(&key).unwrap();
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        net.nodes.push(TestNode::with_enr(key, enr, addr, false));
    }
    net.nodes[0].fill_far_bucket(Some(net.nodes[1].enr()));
    let member = net.nodes[1].id();

    let _ = net.ping(0, 2).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(net.nodes[2].id()).is_none());
    // The member is asked whether it is alive, and is connected again once it answers.
    assert_eq!(net.labels(0, 1)[..2], ["RANDOM", "HANDSHAKE"]);
    assert!(net.nodes[0].table_status(member).unwrap().is_connected());
    assert!(net.log.iter().all(|sent| sent.to.port() != 1));

    // Its answer dropped the pending node: the pending timeout inserts nothing.
    net.nodes[0].take_events();
    net.advance(KBUCKET_PENDING_TIMEOUT);
    assert!(net.nodes[0].service.pending_deadlines.is_empty());
    assert!(net.nodes[0].take_events().iter().all(|e| !matches!(e, Event::NodeInserted { .. })));
    assert!(net.nodes[0].table_status(net.nodes[2].id()).is_none());
    assert!(net.nodes[0].table_status(member).unwrap().is_connected());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn pending_node_replaces_silent_member_at_the_pending_timeout() {
    // Node 1 is the least recently connected member of node 0's full bucket and never answers,
    // node 2 wants in.
    let mut net = Net::with_far_nodes(2);
    let (member, node_id) = (net.nodes[1].id(), net.nodes[2].id());
    let far = kbucket_key(member);
    net.unreachable.insert(net.nodes[1].addr);

    let deadline = net.now + KBUCKET_PENDING_TIMEOUT;
    let _ = net.ping(0, 2).try_recv().unwrap().unwrap();
    assert_eq!(net.nodes[0].service.pending_deadlines, [deadline]);

    net.advance(KBUCKET_PENDING_TIMEOUT - Duration::from_millis(1));
    assert_eq!(net.nodes[0].service.next_timeout(), Some(deadline));
    assert!(net.nodes[0].take_events().iter().all(|e| !matches!(e, Event::NodeInserted { .. })));
    assert!(net.nodes[0].table_status(node_id).is_none());
    // The failed ping moved node 1 to the most recent end of the disconnected members, so the
    // bucket's head is now a member that was never asked.
    let head = net.nodes[0]
        .service
        .shared
        .kbuckets
        .read()
        .get_bucket(&far)
        .unwrap()
        .iter()
        .next()
        .map(|node| *node.key.preimage())
        .unwrap();
    assert_ne!(head, member);

    net.advance(Duration::from_millis(1));
    let events = net.nodes[0].take_events();
    assert!(matches!(
        &events[..],
        [Event::NodeInserted { node_id: inserted, replaced: Some(replaced) }]
            if *inserted == node_id && *replaced == head
    ));
    assert!(net.nodes[0].table_status(node_id).unwrap().is_connected());
    assert!(net.nodes[0].table_status(head).is_none());
    assert!(net.nodes[0].service.scheduled_pings.contains(&node_id));
    assert!(net.nodes[0].service.pending_deadlines.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn equal_pending_deadlines_share_an_entry() {
    // Node 2 becomes pending and is dropped once member node 1 answers, then node 3 becomes
    // pending at the same time.
    let mut net = Net::with_far_nodes(3);
    let deadline = net.now + KBUCKET_PENDING_TIMEOUT;
    let _ = net.ping(0, 2).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
    let _ = net.ping(0, 3).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(net.nodes[3].id()).is_none());
    assert_eq!(net.nodes[0].service.pending_deadlines, [deadline]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn full_pending_deadline_queue_moves_its_latest_entry() {
    let mut net = Net::with_far_nodes(2);
    let now = net.now;
    net.nodes[0].service.pending_deadlines.extend([now; MAX_PENDING_DEADLINES]);
    let _ = net.ping(0, 2).try_recv().unwrap().unwrap();
    let deadlines = &net.nodes[0].service.pending_deadlines;
    assert_eq!(deadlines.len(), MAX_PENDING_DEADLINES);
    assert_eq!(deadlines.front(), Some(&now));
    assert_eq!(deadlines.back(), Some(&(now + KBUCKET_PENDING_TIMEOUT)));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn table_pings_are_scheduled_once_per_node() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    // The node flaps: it stops answering, is marked disconnected and comes back.
    for _ in 0..3 {
        net.unreachable.insert(net.nodes[1].addr);
        let mut ping = net.ping(0, 1);
        net.advance(REQUEST_TIMEOUT);
        assert_eq!(ping.try_recv().unwrap(), Err(RequestError::Timeout));
        net.unreachable.clear();
        net.connect(0, 1);
    }
    assert_eq!(net.nodes[0].service.pings.len(), 1);
    assert_eq!(net.nodes[0].service.scheduled_pings.len(), 1);

    let sent = net.log.len();
    net.advance_by_steps(2 * PING_INTERVAL, Duration::from_secs(10));
    let pings = net.log[sent..]
        .iter()
        .filter(|sent| sent.from == net.nodes[0].addr && sent.description.label == "PING")
        .count();
    assert_eq!(pings, 2);
    assert_eq!(net.nodes[0].service.pings.len(), 1);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn query_seeds_include_disconnected_members() {
    // As right after `add_node`: the node is in the table but has not answered yet.
    let mut net = Net::new(2);
    let _ = net.nodes[0].insert(net.nodes[1].enr(), ConnectionState::Disconnected);
    let found = net.find_node(0, NodeId::random()).try_recv().unwrap().unwrap();
    assert_eq!(found, [net.nodes[1].enr()]);
    assert_eq!(net.labels(0, 1)[..2], ["RANDOM", "HANDSHAKE"]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn nodes_response_of_six_packets_is_consumed_in_full() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    for _ in 0..64 {
        net.nodes[1].insert_connected(padded_record(&SecretKey::new(&mut rand::rng()), 30303));
    }
    // Hold node 1's responses back.
    net.unreachable.insert(net.nodes[0].addr);
    let distances = Distances::new((241..=256).rev()).unwrap();
    let contact = Contact::from_enr(IpMode::Ip4, net.nodes[1].enr()).unwrap();
    net.nodes[0].service.start_request(
        net.now,
        contact,
        RequestKind::find_node(distances, FindNodePurpose::Refresh),
    );
    net.run();
    net.unreachable.clear();
    let responses = net
        .log
        .iter()
        .filter(|sent| sent.description.label == "NODES")
        .map(|sent| sent.bytes.clone())
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), usize::from(MAX_NODES_PACKETS));

    let records = |net: &Net| {
        net.nodes[0].service.requests.values().find_map(|request| match &request.kind {
            RequestKind::FindNode { records, .. } => Some(records.len()),
            _ => None,
        })
    };
    let (from, to) = (net.nodes[1].addr, net.nodes[0].addr);
    let (last, first) = responses.split_last().unwrap();
    for response in first {
        net.deliver(from, to, &mut response.clone());
    }
    // Five packets are not the whole response.
    assert!(records(&net).unwrap() < QUERY_RESULTS);
    net.deliver(from, to, &mut last.clone());
    assert!(net.nodes[0].service.requests.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn lookup_converges() {
    let mut net = Net::new(32);
    // Everyone knows node 0, node 0 knows everyone.
    for i in 1..32 {
        let _ = net.ping(i, 0).try_recv().unwrap().unwrap();
    }
    // Look up a node in node 0's table, which may not hold all of them.
    let target = (6..32)
        .map(|i| net.nodes[i].id())
        .find(|id| net.nodes[0].table_status(*id).is_some_and(|s| s.is_connected()))
        .unwrap();
    let found = net.find_node(5, target).try_recv().unwrap().unwrap();
    assert!(found.len() <= QUERY_RESULTS);
    assert_eq!(found[0].node_id(), target);
    // Closest first.
    let distances = found
        .iter()
        .map(|enr| kbucket_key(enr.node_id()).distance(&kbucket_key(target)))
        .collect::<Vec<_>>();
    assert!(distances.is_sorted());
    assert!(net.nodes[5].service.queries.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn query_without_seeds_returns_nothing() {
    let mut net = Net::new(1);
    let found = net.find_node(0, NodeId::random()).try_recv().unwrap().unwrap();
    assert!(found.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn query_times_out() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    net.unreachable.insert(net.nodes[1].addr);
    let mut found = net.find_node(0, NodeId::random());
    net.advance(REQUEST_TIMEOUT);
    // Its only candidate failed.
    assert_eq!(found.try_recv().unwrap(), Ok(Vec::new()));
    assert!(net.nodes[0].service.queries.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn lookup_asks_unreachable_candidates_once_in_one_wave() {
    let mut net = Net::new(2);
    // Node 1 holds 16 unreachable nodes at distance 256, the first distance node 0 asks it for.
    for _ in 0..MAX_NODES_PER_BUCKET {
        let key = net.nodes[1].far_key();
        let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(1).build(&key).unwrap();
        assert_eq!(net.nodes[1].insert(enr, ConnectionState::Connected), InsertResult::Inserted);
    }
    net.nodes[0].insert_connected(net.nodes[1].enr());
    let target = NodeId::from(net.nodes[1].far_key().public_key());
    let mut found = net.find_node(0, target);
    let unreachable = |net: &Net| {
        let from = net.nodes[0].addr;
        net.log.iter().filter(|sent| sent.from == from && sent.to.port() == 1).count()
    };
    // Node 1 answers at once, then all its records are asked in parallel, one packet each.
    assert_eq!(net.labels(0, 1)[..2], ["RANDOM", "HANDSHAKE"]);
    assert_eq!(unreachable(&net), MAX_NODES_PER_BUCKET);
    net.advance(REQUEST_TIMEOUT - Duration::from_millis(1));
    assert_eq!(found.try_recv(), Err(TryRecvError::Empty));
    net.advance(Duration::from_millis(1));
    assert_eq!(found.try_recv().unwrap(), Ok(vec![net.nodes[1].enr()]));
    assert_eq!(unreachable(&net), MAX_NODES_PER_BUCKET);
    assert!(net.nodes[0].service.requests.is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn ip_votes_update_the_record_and_revoke_it_if_unreachable() {
    // Node 0 advertises port 40000 but receives on 30001.
    let key = SecretKey::new(&mut rand::rng());
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(40000).build(&key).unwrap();
    let mut nodes =
        vec![TestNode::with_enr(key, enr, SocketAddr::from((Ipv4Addr::LOCALHOST, 30001)), true)];
    nodes.extend((0..ip_vote::MIN_VOTES).map(|i| TestNode::new(30002 + i as u16)));
    let mut net = Net::with_nodes(nodes);
    for i in 1..net.nodes.len() {
        let _ = net.ping(0, i).try_recv().unwrap().unwrap();
    }
    let enr = net.nodes[0].enr();
    assert_eq!(enr.udp4_socket().map(SocketAddr::V4), Some(net.nodes[0].addr));
    let events = net.nodes[0].take_events();
    assert!(events.iter().any(|e| matches!(e, Event::SocketUpdated(s) if *s == net.nodes[0].addr)));

    // Nobody starts a session with node 0 while it listens for one, so the socket is revoked.
    net.advance(DEFAULT_AUTO_NAT_LISTEN_DURATION);
    assert_eq!(net.nodes[0].enr().udp4_socket(), None);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn ip_vote_update_is_kept_when_reachable() {
    let key = SecretKey::new(&mut rand::rng());
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(40000).build(&key).unwrap();
    let mut nodes =
        vec![TestNode::with_enr(key, enr, SocketAddr::from((Ipv4Addr::LOCALHOST, 30001)), true)];
    let voters = ip_vote::MIN_VOTES + usize::from(ip_vote::INCOMING_SESSIONS_REQUIRED);
    nodes.extend((0..voters).map(|i| TestNode::new(30002 + i as u16)));
    let mut net = Net::with_nodes(nodes);
    for i in 1..=ip_vote::MIN_VOTES {
        let _ = net.ping(0, i).try_recv().unwrap().unwrap();
    }
    for i in ip_vote::MIN_VOTES + 1..net.nodes.len() {
        let _ = net.ping(i, 0).try_recv().unwrap().unwrap();
    }
    net.advance(DEFAULT_AUTO_NAT_LISTEN_DURATION);
    assert_eq!(net.nodes[0].enr().udp4_socket().map(SocketAddr::V4), Some(net.nodes[0].addr));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn nodes_that_contacted_us_do_not_vote() {
    // Node 0 advertises port 40000 but receives on 30001.
    let key = SecretKey::new(&mut rand::rng());
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(40000).build(&key).unwrap();
    let mut nodes =
        vec![TestNode::with_enr(key, enr, SocketAddr::from((Ipv4Addr::LOCALHOST, 30001)), true)];
    nodes.extend((0..ip_vote::MIN_VOTES).map(|i| TestNode::new(30002 + i as u16)));
    let mut net = Net::with_nodes(nodes);
    // The other nodes reach node 0 on the socket it receives on, not the one its record advertises.
    let reachable = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30001).build(&key).unwrap();
    for i in 1..net.nodes.len() {
        let (callback, mut pong) = oneshot::channel();
        net.command(i, Command::Ping { enr: reachable.clone(), callback: Some(callback) });
        let _ = pong.try_recv().unwrap().unwrap();
        // Node 0 pinged the node on its session and holds it as a connected member.
        let status = net.nodes[0].table_status(net.nodes[i].id()).unwrap();
        assert!(status.is_connected() && status.is_incoming());
    }
    assert_eq!(net.nodes[0].enr().udp4_socket().map(|socket| socket.port()), Some(40000));
    let events = net.nodes[0].take_events();
    assert!(!events.iter().any(|event| matches!(event, Event::SocketUpdated(_))));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn nodes_that_contacted_us_do_not_vote_on_a_session_we_initiated() {
    // Node 0 advertises port 40000 but receives on 30001.
    let key = SecretKey::new(&mut rand::rng());
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(40000).build(&key).unwrap();
    let mut nodes =
        vec![TestNode::with_enr(key, enr, SocketAddr::from((Ipv4Addr::LOCALHOST, 30001)), true)];
    nodes.extend((0..ip_vote::MIN_VOTES).map(|i| TestNode::new(30002 + i as u16)));
    let mut net = Net::with_nodes(nodes);
    // The other nodes reach node 0 on the socket it receives on, not the one its record advertises.
    let reachable = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30001).build(&key).unwrap();
    for i in 1..net.nodes.len() {
        let (callback, mut pong) = oneshot::channel();
        net.command(i, Command::Ping { enr: reachable.clone(), callback: Some(callback) });
        let _ = pong.try_recv().unwrap().unwrap();
        let status = net.nodes[0].table_status(net.nodes[i].id()).unwrap();
        assert!(status.is_connected() && status.is_incoming());

        // The node forgets its session, so it answers the next ping with a WHOAREYOU and node 0
        // initiates a new one.
        let (local, peer) = (session_key(&net, 0), kbucket_key(net.nodes[i].id()));
        net.nodes[i].service.sessions.remove(&local);
        net.nodes[0].service.ping_member(net.now, &peer);
        net.run();
        let session = net.nodes[0].service.sessions.peek(&session_key(&net, i)).unwrap();
        assert_eq!(session.direction, ConnectionDirection::Outgoing);
    }
    assert_eq!(net.nodes[0].enr().udp4_socket().map(|socket| socket.port()), Some(40000));
    let events = net.nodes[0].take_events();
    assert!(!events.iter().any(|event| matches!(event, Event::SocketUpdated(_))));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn incoming_member_stays_incoming_when_proven_on_a_session_we_initiated() {
    let mut net = Net::new(2);
    let id = net.nodes[1].id();
    let _ = net.ping(1, 0).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(id).unwrap().is_incoming());

    // Node 1 stops answering and node 0 marks it disconnected.
    net.unreachable.insert(net.nodes[1].addr);
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    net.advance(REQUEST_TIMEOUT);
    assert!(!net.nodes[0].table_status(id).unwrap().is_connected());

    // It answers again, but forgot the session, so node 0 initiates a new one.
    net.unreachable.clear();
    let local = session_key(&net, 0);
    net.nodes[1].service.sessions.remove(&local);
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    let status = net.nodes[0].table_status(id).unwrap();
    assert!(status.is_connected() && status.is_incoming());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn sessions_expire() {
    let mut net = Net::new(2);
    net.connect(0, 1);
    net.now += SESSION_TIMEOUT;
    // Finding the session expired removes it from the count.
    let message = Message::Ping { request_id: RequestId::random(), enr_seq: 1 };
    let (now, key) = (net.now, session_key(&net, 1));
    net.nodes[0].service.send_message(now, key, &message);
    assert_eq!(net.nodes[0].service.shared.active_sessions.load(Ordering::Relaxed), 0);
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    let start = net.labels(0, 1).len() - 2;
    assert_eq!(net.labels(0, 1)[start..], ["RANDOM", "HANDSHAKE"]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn challenges_and_sessions_are_bounded() {
    let mut node = TestNode::new(30001);
    let now = Instant::now();
    let mask = HeaderMask::new(&node.id());
    for i in 0..MAX_CHALLENGES + 10 {
        let mut packet = Vec::new();
        encode_random_packet(&mut packet, &mask, &NodeId::random());
        let src = SocketAddr::from((Ipv4Addr::new(10, 0, (i >> 8) as u8, i as u8), 30303));
        node.service.on_datagram(now, src, &mut packet);
        // Every unauthenticated packet gets exactly one minimal WHOAREYOU.
        assert_eq!(node.service.outbox().len(), 1);
        assert_eq!(node.service.outbox().iter().next().unwrap().1.len(), MIN_PACKET_SIZE);
        node.service.clear_outbox();
    }
    assert_eq!(node.service.challenges.len(), MAX_CHALLENGES as usize);
    assert!(node.service.sessions.is_empty());
    assert!(node.take_events().is_empty());
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn challenges_are_limited_per_subnet() {
    let mut node = TestNode::new(30001);
    let now = Instant::now();
    let mask = HeaderMask::new(&node.id());
    // Sends a random packet from `src` and returns the number of packets node answers with.
    let mut contact = |src: SocketAddr, now: Instant| {
        let mut packet = Vec::new();
        encode_random_packet(&mut packet, &mask, &NodeId::random());
        node.service.on_datagram(now, src, &mut packet);
        let answers = node.service.outbox().len();
        node.service.clear_outbox();
        answers
    };
    for i in 0..MAX_CHALLENGES_PER_SUBNET as u8 {
        assert_eq!(contact(v4([8, 8, 8, i]), now), 1);
    }
    assert_eq!(contact(v4([8, 8, 8, 200]), now), 0);
    assert_eq!(contact(v4([8, 8, 9, 1]), now), 1);
    // The next window starts over.
    assert_eq!(contact(v4([8, 8, 8, 200]), now + REQUEST_TIMEOUT), 1);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn session_table_is_bounded() {
    let mut net = Net::new(1);
    net.nodes[0].service.sessions = LruMap::new(4);
    for i in 0..6u16 {
        net.nodes.push(TestNode::new(30002 + i));
        let peer = net.nodes.len() - 1;
        let _ = net.ping(peer, 0).try_recv().unwrap().unwrap();
    }
    assert_eq!(net.nodes[0].service.sessions.len(), 4);
    assert_eq!(net.nodes[0].service.shared.active_sessions.load(Ordering::Relaxed), 4);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn unrecognized_datagrams_are_surfaced() {
    let mut node = TestNode::new(30001);
    let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
    node.service.on_datagram(Instant::now(), src, &mut [1; 100]);
    assert!(node.service.outbox().is_empty());
    let events = node.take_events();
    assert!(matches!(
        &events[..],
        [Event::UnrecognizedFrame { src_address, packet }] if *src_address == src && *packet == [1; 100]
    ));
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn subnet_limits_members_per_bucket() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    for ip in [[8, 8, 8, 1], [8, 8, 8, 2], [8, 8, 8, 3], [8, 8, 9, 1]] {
        net.nodes.push(node_at(local, 256, v4(ip)));
    }
    // The third node of 8.8.8.0/24 in the bucket keeps its session but stays out of the table.
    for (peer, inserted) in [(1, true), (2, true), (3, false), (4, true)] {
        let _ = net.ping(0, peer).try_recv().unwrap().unwrap();
        let (enr, addr, id) = (net.nodes[peer].enr(), net.nodes[peer].addr, net.nodes[peer].id());
        let events = net.nodes[0].take_events();
        if inserted {
            assert!(matches!(
                &events[..],
                [
                    Event::SessionEstablished(e, socket),
                    Event::NodeInserted { node_id, replaced: None },
                ] if *e == enr && *socket == addr && *node_id == id
            ));
            assert!(net.nodes[0].table_status(id).unwrap().is_connected());
        } else {
            assert!(matches!(
                &events[..],
                [Event::SessionEstablished(e, socket)] if *e == enr && *socket == addr
            ));
            assert!(net.nodes[0].table_status(id).is_none());
            assert!(net.nodes[0].service.sessions.peek(&session_key(&net, peer)).is_some());
        }
    }
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn subnet_limits_members_per_table() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    // Two members of 8.8.8.0/24 in each of the five farthest buckets.
    let buckets = (MAX_NODES_PER_SUBNET_TABLE / MAX_NODES_PER_SUBNET_BUCKET) as u64;
    for i in 0..MAX_NODES_PER_SUBNET_TABLE {
        let distance = 256 - (i / MAX_NODES_PER_SUBNET_BUCKET) as u64;
        let enr = record_at(&key_at_distance(local, distance), v4([8, 8, 8, 10 + i as u8]));
        assert_eq!(net.nodes[0].insert(enr, ConnectionState::Connected), InsertResult::Inserted);
    }
    // The next bucket holds none of them, yet the table is full.
    net.nodes.push(node_at(local, 256 - buckets, v4([8, 8, 8, 1])));
    net.nodes.push(node_at(local, 256 - buckets, v4([8, 8, 9, 1])));
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(net.nodes[1].id()).is_none());
    let _ = net.ping(0, 2).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(net.nodes[2].id()).unwrap().is_connected());
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn seq_bump_in_full_subnet_keeps_the_member() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    net.nodes.push(node_at(local, 256, v4([8, 8, 8, 1])));
    net.connect(0, 1);
    let other = record_at(&key_at_distance(local, 256), v4([8, 8, 8, 2]));
    assert_eq!(net.nodes[0].insert(other, ConnectionState::Connected), InsertResult::Inserted);

    // Node 1 bumps its record without moving: its own entry does not count against it, so it is
    // updated in place rather than removed and inserted again.
    net.nodes[0].take_events();
    let key = net.nodes[1].key;
    net.nodes[1].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();
    let _ = net.ping(1, 0).try_recv().unwrap().unwrap();
    assert_eq!(net.labels(0, 1).last(), Some(&"FINDNODE"));
    assert!(net.nodes[0].take_events().is_empty());
    assert_eq!(net.nodes[0].table_record(net.nodes[1].id()), Some(net.nodes[1].enr()));
    assert!(net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn member_moving_into_full_subnet_is_removed() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    net.nodes.push(node_at(local, 256, v4([8, 8, 9, 1])));
    net.connect(0, 1);
    for ip in [[8, 8, 8, 2], [8, 8, 8, 3]] {
        let enr = record_at(&key_at_distance(local, 256), v4(ip));
        assert_eq!(net.nodes[0].insert(enr, ConnectionState::Connected), InsertResult::Inserted);
    }

    // Node 1 moves into the subnet that fills its bucket and sends its record from there while
    // it is still a connected member.
    net.nodes[1].move_to(v4([8, 8, 8, 1]));
    let enr = net.request_enr(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(enr, net.nodes[1].enr());
    assert!(net.nodes[0].table_status(net.nodes[1].id()).is_none());
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn member_moving_into_subnet_with_room_is_updated() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    net.nodes.push(node_at(local, 256, v4([8, 8, 9, 1])));
    net.connect(0, 1);
    let other = record_at(&key_at_distance(local, 256), v4([8, 8, 8, 2]));
    assert_eq!(net.nodes[0].insert(other, ConnectionState::Connected), InsertResult::Inserted);

    net.nodes[1].move_to(v4([8, 8, 8, 1]));
    let enr = net.request_enr(0, 1).try_recv().unwrap().unwrap();
    assert_eq!(net.nodes[0].table_record(net.nodes[1].id()), Some(enr));
    assert!(net.nodes[0].table_status(net.nodes[1].id()).unwrap().is_connected());
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn member_cannot_shed_its_subnet_share() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    net.nodes.push(node_at(local, 256, v4([8, 8, 8, 1])));
    net.nodes.push(node_at(local, 256, v4([8, 8, 8, 3])));
    net.connect(0, 1);
    let other = record_at(&key_at_distance(local, 256), v4([8, 8, 8, 2]));
    assert_eq!(net.nodes[0].insert(other, ConnectionState::Connected), InsertResult::Inserted);
    let (member, proven) = (net.nodes[1].id(), net.nodes[1].enr());
    let key = net.nodes[1].key;

    // Node 1 keeps answering from 8.8.8.1 while its newer record claims another subnet, then no
    // UDP socket at all. Node 0 fetches each record but keeps the one node 1 proved.
    for unset in [false, true] {
        let mut enr = net.nodes[1].service.shared.local_enr.write();
        if unset {
            enr.remove_udp_socket(&key).unwrap();
        } else {
            enr.set_ip(Ipv4Addr::new(8, 8, 9, 1).into(), &key).unwrap();
        }
        drop(enr);
        let _ = net.ping(1, 0).try_recv().unwrap().unwrap();
        assert_eq!(net.labels(0, 1).last(), Some(&"FINDNODE"));
        assert_eq!(net.nodes[0].table_record(member), Some(proven.clone()));
        assert!(net.nodes[0].table_status(member).unwrap().is_connected());
        // The bucket's share of 8.8.8.0/24 is still taken.
        let _ = net.ping(0, 2).try_recv().unwrap().unwrap();
        assert!(net.nodes[0].table_status(net.nodes[2].id()).is_none());
        assert_subnet_limits(&net.nodes[0]);
    }
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn disconnected_member_proven_in_full_subnet_is_removed() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    net.nodes.push(node_at(local, 256, v4([8, 8, 9, 1])));
    net.connect(0, 1);
    for ip in [[8, 8, 8, 2], [8, 8, 8, 3]] {
        let enr = record_at(&key_at_distance(local, 256), v4(ip));
        assert_eq!(net.nodes[0].insert(enr, ConnectionState::Connected), InsertResult::Inserted);
    }
    let member = net.nodes[1].id();
    let _ = net.nodes[0].service.shared.kbuckets.write().update_node_status(
        &kbucket_key(member),
        ConnectionState::Disconnected,
        None,
    );
    assert!(!net.nodes[0].table_status(member).unwrap().is_connected());

    // Node 1 answers from its new socket in the full subnet with its newer record.
    net.nodes[1].move_to(v4([8, 8, 8, 1]));
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(member).is_none());
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn member_moving_to_its_preferred_socket_in_a_full_subnet_is_removed() {
    let mut net = Net::with_nodes(vec![TestNode::dual_stack(30001)]);
    let local = net.nodes[0].id();
    let key = key_at_distance(local, 256);
    let (ip4, ip6) = (Ipv4Addr::new(8, 8, 9, 1), Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 1));
    let enr = Enr::builder().ip4(ip4).udp4(30303).ip6(ip6).udp6(30303).build(&key).unwrap();
    let listen_config =
        ListenConfig::DualStack { ipv4: ip4, ipv4_port: 30303, ipv6: ip6, ipv6_port: 30303 };
    let (socket4, socket6) = (SocketAddr::from((ip4, 30303)), SocketAddr::from((ip6, 30303)));
    net.nodes.push(TestNode::build(key, enr, socket4, Some(socket6), listen_config, false));
    let id = net.nodes[1].id();
    // Node 1 holds node 0 already, so it does not ping node 0 back.
    net.nodes[1].insert_connected(net.nodes[0].enr());
    let old = record_at(&key, socket4);
    net.nodes[1].service.shared.local_enr.write().insert("x", &[1u8], &key).unwrap();
    assert!(old.seq() < net.nodes[1].enr().seq());

    // Node 0's table holds the older record, and the bucket's share of node 1's IPv6 subnet is
    // taken by two other members.
    assert_eq!(net.nodes[0].insert(old, ConnectionState::Connected), InsertResult::Inserted);
    for ip in ["2001:db8:1::2", "2001:db8:1::3"] {
        let enr = record_at(&key_at_distance(local, 256), v6(ip));
        assert_eq!(net.nodes[0].insert(enr, ConnectionState::Connected), InsertResult::Inserted);
    }

    // Node 1 proved the socket its newer record prefers, but the bucket's share of that subnet is
    // taken, so it is removed like any member whose new record moved it into a full subnet.
    net.nodes[0].service.ping_member(net.now, &kbucket_key(id));
    net.run();
    assert!(net.nodes[0].table_status(id).is_none());
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn pending_node_of_a_filled_subnet_is_dropped() {
    let mut net = Net::new(1);
    net.nodes[0].fill_far_bucket(None);
    let local = net.nodes[0].id();
    net.nodes.push(node_at(local, 256, v4([8, 8, 8, 1])));
    let node_id = net.nodes[1].id();
    let _ = net.ping(0, 1).try_recv().unwrap().unwrap();
    assert!(net.nodes[0].table_status(node_id).is_none());
    assert_eq!(net.nodes[0].service.pending_deadlines.len(), 1);

    // While node 1 waits, other buckets fill the table's share of its subnet.
    for i in 0..MAX_NODES_PER_SUBNET_TABLE {
        let distance = 255 - (i / MAX_NODES_PER_SUBNET_BUCKET) as u64;
        let enr = record_at(&key_at_distance(local, distance), v4([8, 8, 8, 10 + i as u8]));
        assert_eq!(net.nodes[0].insert(enr, ConnectionState::Connected), InsertResult::Inserted);
    }
    net.nodes[0].take_events();
    net.advance(KBUCKET_PENDING_TIMEOUT);
    assert!(net.nodes[0].take_events().is_empty());
    assert!(net.nodes[0].table_status(node_id).is_none());
    assert!(!net.nodes[0].service.scheduled_pings.contains(&node_id));
    assert!(net.nodes[0].service.pending_deadlines.is_empty());
    // The member it replaced stays evicted.
    let far = kbucket_key(node_id);
    let members =
        net.nodes[0].service.shared.kbuckets.read().get_bucket(&far).unwrap().num_entries();
    assert_eq!(members, MAX_NODES_PER_BUCKET - 1);
    assert_subnet_limits(&net.nodes[0]);
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn local_network_addresses_are_exempt_from_subnet_limits() {
    let mut net = Net::new(1);
    let local = net.nodes[0].id();
    for port in 30002..30005 {
        net.nodes.push(node_at(local, 256, SocketAddr::from((Ipv4Addr::LOCALHOST, port))));
    }
    for ip in [[10, 0, 0, 1], [10, 0, 0, 2], [10, 0, 0, 3]] {
        net.nodes.push(node_at(local, 256, v4(ip)));
    }
    for ip in [[192, 168, 1, 1], [192, 168, 1, 2], [192, 168, 1, 3]] {
        net.nodes.push(node_at(local, 256, v4(ip)));
    }
    for ip in [[169, 254, 0, 1], [169, 254, 0, 2], [169, 254, 0, 3]] {
        net.nodes.push(node_at(local, 256, v4(ip)));
    }
    for peer in 1..net.nodes.len() {
        let _ = net.ping(0, peer).try_recv().unwrap().unwrap();
        assert!(net.nodes[0].table_status(net.nodes[peer].id()).unwrap().is_connected());
    }

    let key = SecretKey::new(&mut rand::rng());
    let addr = SocketAddr::from((Ipv6Addr::LOCALHOST, 30001));
    let mut net =
        Net::with_nodes(vec![TestNode::with_enr(key, record_at(&key, addr), addr, false)]);
    let local = net.nodes[0].id();
    for port in 30002..30005 {
        net.nodes.push(node_at(local, 256, SocketAddr::from((Ipv6Addr::LOCALHOST, port))));
    }
    for ip in ["fd00::1", "fd00::2", "fd00::3", "fe80::1", "fe80::2", "fe80::3"] {
        net.nodes.push(node_at(local, 256, v6(ip)));
    }
    for peer in 1..net.nodes.len() {
        let _ = net.ping(0, peer).try_recv().unwrap().unwrap();
        assert!(net.nodes[0].table_status(net.nodes[peer].id()).unwrap().is_connected());
    }
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn subnet_has_room_compares_subnets_of_other_nodes() {
    let local = NodeId::random();
    let far_key = || key_at_distance(local, 256);
    let far = |socket| record_at(&far_key(), socket);
    let table = |members: &[&Enr<SecretKey>]| {
        let mut table =
            KBucketsTable::new(kbucket_key(local), KBUCKET_PENDING_TIMEOUT, MAX_NODES_PER_BUCKET);
        let status = NodeStatus {
            direction: ConnectionDirection::Outgoing,
            state: ConnectionState::Connected,
        };
        for enr in members {
            let key = kbucket_key(enr.node_id());
            let result = table.insert_or_update(&key, (*enr).clone(), status, Instant::now());
            assert_eq!(result, InsertResult::Inserted);
        }
        table
    };
    // Asks for room at the address `ip_mode` contacts `enr` at.
    let room =
        |table: &KBucketsTable<NodeId, Enr<SecretKey>>, ip_mode: IpMode, enr: &Enr<SecretKey>| {
            let ip = ip_mode.get_contactable_addr(enr).unwrap().ip();
            subnet_has_room(table, ip_mode, &kbucket_key(enr.node_id()), ip)
        };

    // IPv4 /24 boundary.
    let member_key = far_key();
    let member = record_at(&member_key, v4([8, 8, 1, 255]));
    let full = table(&[&far(v4([8, 8, 1, 254])), &member]);
    assert!(room(&full, IpMode::Ip4, &far(v4([8, 8, 2, 0]))));
    assert!(!room(&full, IpMode::Ip4, &far(v4([8, 8, 1, 0]))));
    // A member's own entry does not count, whatever its record.
    assert!(room(&full, IpMode::Ip4, &record_at(&member_key, v4([8, 8, 1, 0]))));

    // IPv6 /48 boundary: different /64s of one /48 share it.
    let full = table(&[&far(v6("2001:db8:1:1::1")), &far(v6("2001:db8:1:2::1"))]);
    assert!(!room(&full, IpMode::Ip6, &far(v6("2001:db8:1:3::1"))));
    assert!(room(&full, IpMode::Ip6, &far(v6("2001:db8:2::1"))));

    // Families never share a subnet, even with equal leading bytes.
    let candidate = far(v4([8, 8, 8, 1]));
    let v6_members = table(&[&far(v6("808:800::1")), &far(v6("808:801::1"))]);
    assert!(room(&v6_members, IpMode::DualStack, &candidate));
    let v4_members = table(&[&far(v4([8, 8, 8, 2])), &far(v4([8, 8, 8, 3]))]);
    assert!(!room(&v4_members, IpMode::DualStack, &candidate));

    // Members count with the address `ip_mode` contacts them at: dual-stack records with their
    // IPv6 address under dual stack and with their IPv4 address under IPv4.
    let dual = |host: u8| {
        Enr::builder()
            .ip4(Ipv4Addr::new(9, 9, 9, host))
            .udp4(30303)
            .ip6(format!("2001:db8:1::{host}").parse().unwrap())
            .udp6(30303)
            .build(&far_key())
            .unwrap()
    };
    let full = table(&[&dual(1), &dual(2)]);
    assert!(!room(&full, IpMode::DualStack, &far(v6("2001:db8:1::3"))));
    assert!(room(&full, IpMode::DualStack, &far(v4([9, 9, 9, 3]))));
    assert!(!room(&full, IpMode::Ip4, &far(v4([9, 9, 9, 3]))));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Arbitrary datagrams never panic and get at most one minimal WHOAREYOU.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn arbitrary_datagrams_get_at_most_one_challenge(
        datagrams in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..1400), 1..8),
    ) {
        let mut node = TestNode::new(30001);
        let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
        for mut datagram in datagrams {
            node.service.on_datagram(Instant::now(), src, &mut datagram);
            prop_assert!(node.service.outbox().len() <= 1);
            if let Some((_, packet)) = node.service.outbox().iter().next() {
                prop_assert_eq!(packet.len(), MIN_PACKET_SIZE);
            }
            node.service.clear_outbox();
        }
    }

    /// Mutated packets of a real exchange never panic, and an unauthenticated one gets at most
    /// one minimal WHOAREYOU.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn mutated_packets_get_at_most_one_challenge(
        mutations in proptest::collection::vec((any::<prop::sample::Index>(), 1..=255u8), 1..4),
        packet in any::<prop::sample::Index>(),
    ) {
        let mut net = Net::new(2);
        net.connect(0, 1);
        drop(net.talk_req(0, 1, b"hi"));
        let sent = packet.get(&net.log).clone();
        let mut bytes = sent.bytes.clone();
        for (index, xor) in mutations {
            *index.get_mut(&mut bytes) ^= xor;
        }
        // Mutations of the same byte can cancel out.
        prop_assume!(bytes != sent.bytes);
        let receiver = net.nodes.iter_mut().find(|node| node.addr == sent.to).unwrap();
        receiver.service.on_datagram(net.now, sent.from, &mut bytes);
        let outbox = receiver.service.outbox();
        prop_assert!(outbox.len() <= 1);
        if let Some((_, packet)) = outbox.iter().next() {
            prop_assert_eq!(packet.len(), MIN_PACKET_SIZE);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Proven nodes, record updates and applied pending nodes never exceed the subnet limits.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn subnet_limits_hold(
        ops in proptest::collection::vec((0..4u8, 0..8u8, 0..2u8), 1..24),
    ) {
        let mut net = Net::new(1);
        let local = net.nodes[0].id();
        // Eight members of 8.8.8.0/24 in lower buckets leave room for two more in the table.
        for i in 0..8u8 {
            let key = key_at_distance(local, 254 - u64::from(i) / 2);
            let enr = record_at(&key, v4([8, 8, 8, 100 + i]));
            let result = net.nodes[0].insert(enr, ConnectionState::Connected);
            prop_assert_eq!(result, InsertResult::Inserted);
        }
        // The farthest bucket has room for two nodes before the next becomes pending.
        for _ in 0..MAX_NODES_PER_BUCKET - 2 {
            let socket = SocketAddr::from((Ipv4Addr::LOCALHOST, 1));
            let enr = record_at(&net.nodes[0].far_key(), socket);
            let result = net.nodes[0].insert(enr, ConnectionState::Disconnected);
            prop_assert_eq!(result, InsertResult::Inserted);
        }
        // Six nodes in the farthest bucket and two in the next, alternating between two subnets.
        for i in 0..8u8 {
            let distance = if i < 6 { 256 } else { 255 };
            net.nodes.push(node_at(local, distance, v4([8, 8, 8 + i % 2, i + 1])));
        }
        for (op, node, subnet) in ops {
            let peer = usize::from(node) + 1;
            let ip = [8, 8, 8 + subnet, node + 1];
            match op {
                0 => drop(net.ping(0, peer)),
                // The node moves, or stays put with a newer record, and node 0 fetches it there.
                1 => {
                    net.nodes[peer].move_to(v4(ip));
                    drop(net.request_enr(0, peer));
                }
                // The node's newer record claims an address it does not answer from.
                2 => {
                    let key = net.nodes[peer].key;
                    let mut enr = net.nodes[peer].service.shared.local_enr.write();
                    enr.set_ip(Ipv4Addr::from(ip).into(), &key).unwrap();
                    drop(enr);
                    drop(net.ping(peer, 0));
                }
                _ => net.advance(KBUCKET_PENDING_TIMEOUT),
            }
            assert_subnet_limits(&net.nodes[0]);
        }
    }
}
