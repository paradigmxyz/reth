//! The sans-IO discv5 node.
//!
//! [`Service`] owns all protocol state: sessions, pending handshake challenges, our requests and
//! queries, the liveness ping schedule and external address votes. It does no IO and reads no
//! clock: [`Service::on_datagram`], [`Service::on_command`] and [`Service::on_timeout`] take the
//! current time, outgoing packets are appended to an [`Outbox`] and events go to a bounded
//! channel. The driver task in [`crate::Discv5::start`] connects it to the UDP sockets.
//!
//! Handshake rules, in short: a request to a node without a session is sent as a random packet
//! that provokes a WHOAREYOU, which is answered with a handshake packet carrying the request.
//! Requests to a node with a handshake in flight wait for it. An undecryptable message packet is
//! answered with a WHOAREYOU, or with the identical bytes of the pending one. Sessions are keyed
//! by node id and socket, so a session never answers another socket. Nodes enter the routing table
//! only after answering one of our requests from the socket their record advertises, and a newer
//! record replaces a member's only if it advertises the socket it arrived from. At most 2
//! members of a bucket and 10 members of the table share an IPv4 /24 or IPv6 /48, local network
//! addresses exempt, so that one host cannot fill the buckets that seed lookups.

use crate::{
    config::{Config, IpMode},
    error::RequestError,
    metrics::ServiceMetrics,
    wire::{
        decode_packet, encode_handshake_packet, encode_message_packet, encode_random_packet,
        encode_whoareyou_packet, ChallengeData, Distances, HeaderMask, Message, MessageNonce,
        PacketError, PacketKind, Records, RequestId, Session, MAX_MESSAGE_SIZE, MIN_PACKET_SIZE,
    },
};
use enr::{Enr, NodeId};
use ip_vote::IpVotes;
use query::{Query, QueryId};
use reth_concurrency::sync::{parking_lot::RwLock, time::Instant};
use reth_lru::LruMap;
use reth_net_kbucket::{
    ConnectionDirection, ConnectionState, Entry, InsertResult, KBucket, KBucketsTable, Key, Node,
    NodeStatus, MAX_NODES_PER_BUCKET,
};
use secp256k1::{PublicKey, SecretKey};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    hash::Hash,
    iter,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    ops::Range,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, trace};

mod ip_vote;
mod query;

#[cfg(test)]
pub(crate) mod tests;

/// How long we wait for the response to a request before it fails, counted again from the
/// handshake packet if the request started a handshake. A request that timed out is not sent
/// again.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

/// Lifetime of a session.
pub(crate) const SESSION_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Maximum number of sessions, the least recently used one is dropped beyond it.
pub(crate) const MAX_SESSIONS: u32 = 1000;

/// Maximum number of pending WHOAREYOU challenges, the least recently used one is dropped
/// beyond it.
pub(crate) const MAX_CHALLENGES: u32 = 1000;

/// Maximum number of WHOAREYOU challenges sent to one subnet, see [`subnet`], per
/// [`REQUEST_TIMEOUT`], the lifetime of a challenge, so that one host cannot fill the challenge
/// table and evict the challenges of other nodes. Local network addresses are not limited, see
/// [`is_local_network`].
///
/// The nodes of a subnet share the limit: while one of them uses it up, the others cannot start a
/// session with the local node. Their established sessions and the sessions the local node starts
/// need no challenge and keep working. A limit per address would not hold back a host with many
/// addresses, e.g. an IPv6 prefix.
pub(crate) const MAX_CHALLENGES_PER_SUBNET: usize = 16;

/// Maximum number of handshake packets that fail to answer one WHOAREYOU challenge before it is
/// dropped. A handshake packet costs two signature checks, so without a limit a flood of forged
/// packets for one challenge would keep the service busy for the whole challenge lifetime. A few
/// tries still keep a single forged packet from costing the node its challenge.
pub(crate) const MAX_HANDSHAKE_FAILURES: u8 = 3;

/// Maximum number of our requests in flight, including requests waiting for a handshake.
pub(crate) const MAX_ACTIVE_REQUESTS: usize = 1024;

/// Maximum number of provoked proof pings in flight. A proof ping lets a node prove the socket
/// requests to it go to, so that it can enter the table or, as a member with a newer record, move
/// to that socket. It is provoked if the node made us send it, by contacting us or by answering
/// from its other socket. Nodes beyond the cap are not pinged, so that a flood of handshakes
/// leaves the request slots to lookups and table pings.
pub(crate) const MAX_PROOF_PINGS: usize = 64;

/// Maximum number of provoked proof pings in flight for nodes of one subnet, see [`subnet`],
/// so that one host with many node ids cannot use up [`MAX_PROOF_PINGS`]. The subnet is that of
/// the address the node made us send the ping from, not of the socket the ping goes to, which in
/// dual-stack mode is whatever its record claims. Local network addresses are not limited, see
/// [`is_local_network`].
pub(crate) const MAX_PROOF_PINGS_PER_SUBNET: usize = 2;

/// Maximum number of requests waiting for the handshake with one node.
pub(crate) const MAX_QUEUED_REQUESTS: usize = 16;

/// Maximum number of running queries.
pub(crate) const MAX_QUERIES: usize = 64;

/// Number of query candidates asked in parallel. A large share of advertised nodes is
/// unreachable and each of them holds a slot for [`REQUEST_TIMEOUT`], so a narrow query stalls.
pub(crate) const QUERY_PARALLELISM: usize = 16;

/// Number of closest nodes a query looks for, and the maximum number of records in a FINDNODE
/// response, sent or received.
pub(crate) const QUERY_RESULTS: usize = 16;

/// How long a query may run.
pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum number of NODES messages for one FINDNODE request, sent or accepted regardless of the
/// `total` a responder claims. [`QUERY_RESULTS`] records of at most 300 bytes each need at most 6
/// packets, since 3 records always fit one.
pub(crate) const MAX_NODES_PACKETS: u8 = 6;

/// Interval at which table nodes are pinged.
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(300);

/// Maximum number of scheduled pings, one per table node.
pub(crate) const MAX_SCHEDULED_PINGS: usize = 256 * MAX_NODES_PER_BUCKET;

/// How long a node offered to a full bucket waits before it may replace a disconnected member.
pub(crate) const KBUCKET_PENDING_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum number of pending node deadlines. Each bucket has at most one pending node, but
/// deadlines of pending nodes dropped meanwhile keep their entries until they expire.
pub(crate) const MAX_PENDING_DEADLINES: usize = 256;

/// Maximum number of routing table members in one subnet, see [`subnet_has_room`].
pub(crate) const MAX_NODES_PER_SUBNET_TABLE: usize = 10;

/// Maximum number of members of one bucket in one subnet, see [`subnet_has_room`].
pub(crate) const MAX_NODES_PER_SUBNET_BUCKET: usize = 2;

/// Length in bytes of the prefix that makes up an IPv4 subnet, a /24.
pub(crate) const IPV4_SUBNET_PREFIX_BYTES: usize = 3;

/// Length in bytes of the prefix that makes up an IPv6 subnet, a /48.
pub(crate) const IPV6_SUBNET_PREFIX_BYTES: usize = 6;

/// A node identified by node id and the socket we talk to it on.
pub(crate) type PeerKey = (NodeId, SocketAddr);

/// The sans-IO discv5 node, see the [module docs](self).
#[derive(Debug)]
pub struct Service {
    /// Local node id.
    local_id: NodeId,
    /// Header mask of packets addressed to us.
    local_mask: HeaderMask,
    /// Address families we can send to.
    ip_mode: IpMode,
    /// State shared with the [`Discv5`](crate::Discv5) handle.
    shared: Arc<Shared>,
    /// Established sessions.
    sessions: LruMap<PeerKey, Peer>,
    /// WHOAREYOU challenges we sent, waiting for a handshake packet.
    challenges: LruMap<PeerKey, Challenge>,
    /// End of the current window of each subnet and the number of challenges sent to it in that
    /// window, see [`MAX_CHALLENGES_PER_SUBNET`].
    challenge_windows: LruMap<IpAddr, (Instant, usize)>,
    /// Our requests in flight.
    requests: HashMap<RequestId, Request>,
    /// Request of the last packet sent for it, by destination socket and nonce, to match WHOAREYOU
    /// challenges. The socket is part of the key because nonces of different sessions can collide.
    nonces: HashMap<(SocketAddr, MessageNonce), RequestId>,
    /// Handshakes we initiated with a random packet, and the requests waiting for them.
    handshakes: HashMap<PeerKey, Handshake>,
    /// Request deadlines in order. Entries of answered or resent requests are stale.
    request_timeouts: VecDeque<(Instant, RequestId)>,
    /// Nodes whose newer record is being requested. Each has at most one such request in flight,
    /// however many of its sessions and messages announce the record.
    refreshing: HashSet<NodeId>,
    /// Running queries.
    queries: HashMap<QueryId, Query>,
    /// Query deadlines in order. Entries of finished queries are stale.
    query_timeouts: VecDeque<(Instant, QueryId)>,
    /// Id of the next query.
    next_query_id: QueryId,
    /// Next liveness ping of table nodes, in order.
    pings: VecDeque<(Instant, NodeId)>,
    /// Nodes with an entry in `pings`, so that each table node has at most one.
    scheduled_pings: HashSet<NodeId>,
    /// Times at which a pending table node may replace a disconnected member, in order. A deadline
    /// whose node was dropped or already applied costs one call that applies nothing.
    pending_deadlines: VecDeque<Instant>,
    /// External address votes, `None` if they may not update the local ENR.
    votes: Option<IpVotes>,
    /// Packets to send.
    outbox: Outbox,
    /// Receiver of events.
    events: mpsc::Sender<Event>,
    /// Command channel of the driver, handed to [`TalkRequest`]s to send the response.
    commands: mpsc::WeakSender<Command>,
    metrics: ServiceMetrics,
}

impl Service {
    /// Creates a service for the node with `secret_key` and record `local_enr`.
    ///
    /// Takes the IP mode, `enr_update` and `auto_nat_listen_duration` from `config`. Events are
    /// sent to `events` without waiting: they are dropped if the channel is full. `commands` is
    /// the sender of the channel the caller feeds into [`Self::on_command`]; dropped
    /// [`TalkRequest`]s send their empty response through it.
    pub fn new(
        secret_key: SecretKey,
        local_enr: Enr<SecretKey>,
        config: &Config,
        events: mpsc::Sender<Event>,
        commands: mpsc::WeakSender<Command>,
    ) -> Self {
        let local_id = local_enr.node_id();
        let ip_mode = config.listen_config().ip_mode();
        let shared = Arc::new(Shared {
            secret_key,
            local_enr: RwLock::new(local_enr),
            kbuckets: RwLock::new(KBucketsTable::new(
                kbucket_key(local_id),
                KBUCKET_PENDING_TIMEOUT,
                MAX_NODES_PER_BUCKET,
            )),
            bans: RwLock::new(Bans::default()),
            ip_mode,
            active_sessions: AtomicUsize::new(0),
        });
        Self {
            local_id,
            local_mask: HeaderMask::new(&local_id),
            ip_mode,
            shared,
            sessions: LruMap::new(MAX_SESSIONS),
            challenges: LruMap::new(MAX_CHALLENGES),
            challenge_windows: LruMap::new(MAX_CHALLENGES),
            requests: HashMap::new(),
            nonces: HashMap::new(),
            handshakes: HashMap::new(),
            request_timeouts: VecDeque::new(),
            refreshing: HashSet::new(),
            queries: HashMap::new(),
            query_timeouts: VecDeque::new(),
            next_query_id: 0,
            pings: VecDeque::new(),
            scheduled_pings: HashSet::new(),
            pending_deadlines: VecDeque::new(),
            votes: config.enr_update().then(|| IpVotes::new(config.auto_nat_listen_duration())),
            outbox: Outbox::default(),
            events,
            commands,
            metrics: ServiceMetrics::default(),
        }
    }

    /// Returns the local node record.
    pub fn local_enr(&self) -> Enr<SecretKey> {
        self.shared.local_enr.read().clone()
    }

    /// Returns the packets to send, in order. Clear them with [`Self::clear_outbox`] once sent.
    pub const fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// Removes all packets from the outbox, keeping its memory.
    pub fn clear_outbox(&mut self) {
        self.outbox.clear();
    }

    /// Returns the earliest time [`Self::on_timeout`] has work to do.
    pub fn next_timeout(&self) -> Option<Instant> {
        [
            self.request_timeouts.front().map(|(deadline, _)| *deadline),
            self.query_timeouts.front().map(|(deadline, _)| *deadline),
            self.pings.front().map(|(deadline, _)| *deadline),
            self.pending_deadlines.front().copied(),
            self.votes.as_ref().and_then(IpVotes::next_deadline),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Handles a datagram received from `src`.
    ///
    /// Decodes it in place. A datagram that is not a discv5 packet is surfaced unchanged as
    /// [`Event::UnrecognizedFrame`]. Responds with at most one WHOAREYOU to anything that is not
    /// authenticated.
    pub fn on_datagram(&mut self, now: Instant, src: SocketAddr, datagram: &mut [u8]) {
        let src = canonical(src);
        if self.shared.bans.read().is_ip_banned(src.ip(), now) {
            trace!(target: "net::discv5", %src, "dropping datagram from banned ip");
            return
        }
        let packet = match decode_packet(&self.local_mask, datagram) {
            Ok(packet) => packet,
            Err(PacketError::Unrecognized) => {
                self.emit(Event::UnrecognizedFrame { src_address: src, packet: datagram.to_vec() });
                return
            }
            Err(err) => {
                trace!(target: "net::discv5", %src, %err, "dropping invalid packet");
                return
            }
        };
        match packet.kind {
            PacketKind::Message { src_id } => self.on_message_packet(
                now,
                (src_id, src),
                &packet.nonce,
                packet.authenticated_data,
                packet.ciphertext,
            ),
            PacketKind::WhoAreYou { enr_seq, challenge_data, .. } => {
                self.on_whoareyou(now, src, &packet.nonce, enr_seq, &challenge_data)
            }
            PacketKind::Handshake { src_id, id_signature, ephemeral_pubkey, record } => self
                .on_handshake(
                    now,
                    (src_id, src),
                    HandshakePacket {
                        nonce: &packet.nonce,
                        authenticated_data: packet.authenticated_data,
                        ciphertext: packet.ciphertext,
                        id_signature,
                        ephemeral_pubkey,
                        record,
                    },
                ),
        }
    }

    /// Handles a command of the [`Discv5`](crate::Discv5) handle.
    pub fn on_command(&mut self, now: Instant, command: Command) {
        match command {
            Command::Ping { enr, callback } => match Contact::from_enr(self.ip_mode, enr) {
                Some(contact) => {
                    self.start_request(
                        now,
                        contact,
                        RequestKind::Ping { callback, provoked_by: None, incoming: false },
                    );
                }
                None => respond(callback, Err(RequestError::NotContactable)),
            },
            Command::FindNode { target, callback } => self.start_query(now, target, callback),
            Command::RequestEnr { node_id, public_key, socket, callback } => {
                let socket = canonical(socket);
                if socket.port() == 0 || socket.ip().is_unspecified() {
                    respond(Some(callback), Err(RequestError::NotContactable));
                    return
                }
                let contact = Contact { node_id, public_key, socket, enr: None };
                let kind = RequestKind::find_node(
                    Distances::new([0]).unwrap_or_default(),
                    FindNodePurpose::RequestEnr(callback),
                );
                self.start_request(now, contact, kind);
            }
            Command::TalkReq { enr, protocol, request, callback } => {
                let message = Message::TalkReq {
                    request_id: RequestId::default(),
                    protocol: &protocol,
                    request: &request,
                };
                if message.encoded_len() + RequestId::MAX_SIZE > MAX_MESSAGE_SIZE {
                    respond(Some(callback), Err(RequestError::MessageTooLarge));
                    return
                }
                match Contact::from_enr(self.ip_mode, enr) {
                    Some(contact) => self.start_request(
                        now,
                        contact,
                        RequestKind::TalkReq { protocol, request, callback },
                    ),
                    None => respond(Some(callback), Err(RequestError::NotContactable)),
                }
            }
            Command::TalkResp { node_id, socket, request_id, response } => {
                let message = Message::TalkResp { request_id, response: &response };
                self.send_message(now, (node_id, socket), &message);
            }
        }
    }

    /// Handles expired request, query, ping, pending node and address check deadlines.
    pub fn on_timeout(&mut self, now: Instant) {
        while let Some(&(deadline, id)) = self.request_timeouts.front() &&
            deadline <= now
        {
            self.request_timeouts.pop_front();
            if self.requests.get(&id).is_some_and(|request| request.deadline == Some(deadline)) {
                self.on_request_timeout(now, id);
            }
        }
        while let Some(&(deadline, id)) = self.query_timeouts.front() &&
            deadline <= now
        {
            self.query_timeouts.pop_front();
            if let Some(query) = self.queries.remove(&id) {
                trace!(target: "net::discv5", id, "query timed out");
                query.finish();
            }
        }
        while let Some(&(deadline, node_id)) = self.pings.front() &&
            deadline <= now
        {
            self.pings.pop_front();
            self.scheduled_pings.remove(&node_id);
            self.ping_table_node(now, node_id);
        }
        let mut pending_due = false;
        while self.pending_deadlines.front().is_some_and(|deadline| *deadline <= now) {
            self.pending_deadlines.pop_front();
            pending_due = true;
        }
        if pending_due {
            let mut kbuckets = self.shared.kbuckets.write();
            let mut applied = kbuckets.apply_pending(now);
            // Inserts and record updates since a node became pending may have filled its subnet.
            // The member it evicted stays evicted: it was disconnected and has not answered since,
            // so its slot is better left free than held by a silent node.
            applied.retain(|applied| {
                let key = &applied.inserted;
                let has_room = kbuckets
                    .get_bucket(key)
                    .and_then(|bucket| bucket.get(key))
                    .and_then(|node| self.ip_mode.get_contactable_addr(&node.value))
                    .is_none_or(|socket| {
                        subnet_has_room(&kbuckets, self.ip_mode, key, socket.ip())
                    });
                if !has_room {
                    kbuckets.remove(key);
                    trace!(target: "net::discv5",
                        node_id = %key.preimage(),
                        "dropped pending node of a full subnet"
                    );
                }
                has_room
            });
            drop(kbuckets);
            for applied in applied {
                let node_id = *applied.inserted.preimage();
                let replaced = applied.evicted.map(|node| *node.key.preimage());
                self.emit(Event::NodeInserted { node_id, replaced });
                self.schedule_ping(now, node_id);
            }
        }
        if let Some(votes) = &mut self.votes {
            let (ipv4, ipv6) = votes.on_timeout(now);
            if ipv4 || ipv6 {
                self.revoke_enr_socket(ipv4, ipv6);
            }
        }
    }

    /// Returns the state shared with the handle.
    pub(crate) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    fn on_message_packet(
        &mut self,
        now: Instant,
        key: PeerKey,
        nonce: &MessageNonce,
        authenticated_data: &[u8],
        ciphertext: &mut [u8],
    ) {
        if self.is_node_banned(&key.0, now) {
            return
        }
        if let Some(peer) = live_peer(&mut self.sessions, &self.shared.active_sessions, &key, now) &&
            let Ok(plaintext) =
                peer.session.decrypt_in_place(nonce, authenticated_data, ciphertext)
        {
            let message = match Message::decode(plaintext) {
                Ok(message) => message,
                Err(err) => {
                    trace!(target: "net::discv5", src = %key.1, %err, "dropping invalid message");
                    return
                }
            };
            if !peer.established {
                // The first message on a session we initiated: announce it before the message
                // can insert the node.
                peer.established = true;
                self.on_established(now, key);
            }
            self.handle_message(now, key, message);
            return
        }
        self.send_challenge(now, key, nonce);
    }

    fn on_whoareyou(
        &mut self,
        now: Instant,
        src: SocketAddr,
        nonce: &MessageNonce,
        enr_seq: u64,
        challenge: &ChallengeData,
    ) {
        let Some(&id) = self.nonces.get(&(src, *nonce)) else {
            trace!(target: "net::discv5", %src, "ignoring WHOAREYOU for unknown packet");
            return
        };
        let Some(request) = self.requests.get_mut(&id) else { return };
        if request.challenged {
            trace!(target: "net::discv5", %src, "ignoring unexpected WHOAREYOU");
            return
        }
        request.challenged = true;
        let contact = &request.contact;
        let key = contact.key();
        // A challenge for a packet sent on a session means the peer lost it.
        if self.sessions.remove(&key).is_some() {
            self.shared.active_sessions.store(self.sessions.len(), Ordering::Relaxed);
        }
        let (mut session, proof) = Session::initiator(
            &self.shared.secret_key,
            &self.local_id,
            &contact.node_id,
            &contact.public_key,
            challenge,
        );
        let mask = HeaderMask::new(&contact.node_id);
        let local_enr = self.shared.local_enr.read();
        let message = request.kind.message(id, local_enr.seq());
        let record = (enr_seq < local_enr.seq()).then_some(&*local_enr);
        let result = self.outbox.push(src, |buf| {
            encode_handshake_packet(
                buf,
                &mask,
                &self.local_id,
                &mut session,
                &proof,
                record,
                &message,
            )
        });
        drop(local_enr);
        let new_nonce = match result {
            Ok(nonce) => nonce,
            Err(err) => {
                debug!(target: "net::discv5", %src, %err, "failed to encode handshake packet");
                self.fail_request(now, id, RequestError::MessageTooLarge);
                return
            }
        };
        let enr = contact.enr.clone();
        request.track_nonce(&mut self.nonces, id, new_nonce);
        // The handshake is another round trip, so the response gets the full timeout from here.
        let deadline = now + REQUEST_TIMEOUT;
        request.deadline = Some(deadline);
        self.request_timeouts.push_back((deadline, id));
        trace!(target: "net::discv5", node_id = %key.0, %src, "sent handshake");
        let peer = Peer::new(session, mask, enr, ConnectionDirection::Outgoing, now);
        self.insert_session(key, peer);
        // The node cannot read what was sent on a session it lost, so every other request to it
        // goes out again on the new one: those waiting for this handshake first, in order. The
        // challenge may name an older packet than the one that started the handshake, e.g. a
        // resent pending challenge, and that starter is still waiting then.
        let waiting = self
            .handshakes
            .remove(&key)
            .map(|handshake| {
                iter::once(handshake.request).chain(handshake.queued).collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let sent = self
            .requests
            .iter()
            .filter(|(other, request)| request.contact.key() == key && !waiting.contains(other))
            .map(|(other, _)| *other)
            .collect::<Vec<_>>();
        for other in waiting.into_iter().chain(sent) {
            if other != id {
                self.send_request(now, other);
            }
        }
    }

    fn on_handshake(&mut self, now: Instant, key: PeerKey, packet: HandshakePacket<'_>) {
        if self.is_node_banned(&key.0, now) {
            return
        }
        // A forged packet from the node's socket must not cost the node its challenge, so it is
        // removed once a packet proved to answer it, or after [`MAX_HANDSHAKE_FAILURES`] packets
        // that did not.
        let Some(challenge) = self.challenges.peek(&key).filter(|c| c.expires > now) else {
            trace!(target: "net::discv5", src = %key.1, "dropping handshake without challenge");
            return
        };
        let record = match packet.record.map(alloy_rlp::decode_exact::<Enr<SecretKey>>) {
            None => None,
            Some(Ok(enr)) if enr.node_id() == key.0 => Some(enr),
            Some(_) => {
                trace!(target: "net::discv5", src = %key.1, "dropping handshake with invalid record");
                return self.on_failed_handshake(key)
            }
        };
        let enr = match (record, &challenge.enr) {
            (Some(record), Some(known)) if known.seq() > record.seq() => known.clone(),
            (record, known) => match record.or_else(|| known.clone()) {
                Some(enr) => enr,
                None => {
                    trace!(target: "net::discv5", src = %key.1, "dropping handshake without record");
                    return self.on_failed_handshake(key)
                }
            },
        };
        let session = match Session::recipient(
            &self.shared.secret_key,
            &self.local_id,
            &key.0,
            &enr.public_key(),
            &challenge.data,
            packet.id_signature,
            packet.ephemeral_pubkey,
        ) {
            Ok(session) => session,
            Err(err) => {
                trace!(target: "net::discv5", src = %key.1, %err, "handshake failed");
                return self.on_failed_handshake(key)
            }
        };
        let Ok(plaintext) =
            session.decrypt_in_place(packet.nonce, packet.authenticated_data, packet.ciphertext)
        else {
            trace!(target: "net::discv5", src = %key.1, "failed to decrypt handshake message");
            return self.on_failed_handshake(key)
        };
        let message = match Message::decode(plaintext) {
            Ok(message) => message,
            Err(err) => {
                trace!(target: "net::discv5", src = %key.1, %err, "invalid handshake message");
                return self.on_failed_handshake(key)
            }
        };
        self.challenges.remove(&key);
        // Both nodes answered the other's challenge before the other's handshake packet arrived.
        // Each holds the session it initiated, and each taking the other's would leave them with
        // different keys again, so both keep the session of the node with the lower id. Ours is
        // in flight for as long as the request sent with it is pending.
        if self.local_id.raw() < key.0.raw() &&
            self.sessions.peek(&key).is_some_and(|peer| {
                peer.direction == ConnectionDirection::Outgoing && !peer.established
            }) &&
            self.requests
                .values()
                .any(|request| request.challenged && request.contact.key() == key)
        {
            trace!(target: "net::discv5", node_id = %key.0, src = %key.1, "kept our session over a crossed handshake");
            self.handle_message(now, key, message);
            return
        }
        trace!(target: "net::discv5", node_id = %key.0, src = %key.1, "incoming session");
        let mut peer = Peer::new(
            session,
            HeaderMask::new(&key.0),
            Some(enr),
            ConnectionDirection::Incoming,
            now,
        );
        peer.established = true;
        self.insert_session(key, peer);
        self.handle_message(now, key, message);
        // Our own handshake with the node crossed this one, use the new session instead.
        if let Some(handshake) = self.handshakes.remove(&key) {
            self.send_request(now, handshake.request);
            for queued in handshake.queued {
                self.send_request(now, queued);
            }
        }
        self.on_established(now, key);
    }

    /// Handles a decrypted message from a node with a session.
    fn handle_message(&mut self, now: Instant, key: PeerKey, message: Message<'_>) {
        match message {
            Message::Ping { request_id, enr_seq } => {
                let local_seq = self.shared.local_enr.read().seq();
                if let Some(peer) = self.sessions.peek_mut(&key) {
                    let pong = Message::Pong {
                        request_id,
                        enr_seq: local_seq,
                        recipient_ip: key.1.ip(),
                        recipient_port: key.1.port(),
                    };
                    if let Err(err) = self.outbox.push(key.1, |buf| {
                        encode_message_packet(
                            buf,
                            &peer.mask,
                            &self.local_id,
                            &mut peer.session,
                            &pong,
                        )
                    }) {
                        debug!(target: "net::discv5", %err, "failed to encode PONG");
                    }
                    let outdated = peer.enr.as_ref().is_some_and(|e| e.seq() < enr_seq);
                    if outdated && self.table_status(key.0).is_some() {
                        self.refresh_enr(now, key);
                    }
                }
            }
            Message::FindNode { request_id, distances } => {
                self.serve_findnode(now, key, request_id, &distances)
            }
            Message::TalkReq { request_id, protocol, request } => {
                self.emit(Event::TalkRequest(TalkRequest {
                    node_id: key.0,
                    socket: key.1,
                    request_id,
                    protocol: protocol.to_vec(),
                    body: request.to_vec(),
                    responder: Some(self.commands.clone()),
                }))
            }
            response => self.on_response(now, key, response),
        }
    }

    /// Handles a response, which must answer a request we sent to that node id and socket.
    fn on_response(&mut self, now: Instant, key: PeerKey, message: Message<'_>) {
        let id = message.request_id();
        let Some(request) =
            self.requests.get_mut(&id).filter(|request| request.contact.key() == key)
        else {
            trace!(target: "net::discv5", src = %key.1, ?id, "ignoring unsolicited response");
            return
        };
        match (&mut request.kind, message) {
            (
                RequestKind::Ping { .. },
                Message::Pong { enr_seq, recipient_ip, recipient_port, .. },
            ) => {
                let Some(request) = self.take_request(now, id, true) else { return };
                let recipient = canonical(SocketAddr::new(recipient_ip, recipient_port));
                if let RequestKind::Ping { callback, incoming, .. } = request.kind {
                    respond(callback, Ok(Pong { enr_seq, recipient }));
                    let origin = if incoming { Origin::Incoming } else { Origin::Own };
                    self.on_proven(now, key, origin);
                }
                self.on_vote(now, key, recipient);
                let outdated = self
                    .sessions
                    .peek(&key)
                    .and_then(|peer| peer.enr.as_ref())
                    .is_some_and(|enr| enr.seq() < enr_seq);
                // Only members are refreshed, so refresh requests are bounded by what the table
                // admits.
                if outdated && self.table_status(key.0).is_some() {
                    self.refresh_enr(now, key);
                }
            }
            (
                RequestKind::FindNode { distances, responses, total, records, .. },
                Message::Nodes { total: claimed, records: received, .. },
            ) => {
                *responses += 1;
                if *responses == 1 {
                    *total = claimed.clamp(1, MAX_NODES_PACKETS);
                }
                // Only a message that answers our FINDNODE gets here, so that no other NODES
                // message costs the signature checks of decoding its records, and neither does
                // one that arrives when the request is full.
                if records.len() < QUERY_RESULTS {
                    let received = received.into_decoded();
                    let bans = self.shared.bans.read();
                    for record in received.iter() {
                        if records.len() < QUERY_RESULTS &&
                            is_valid_record(
                                &self.local_id,
                                self.ip_mode,
                                &bans,
                                now,
                                &key.0,
                                distances,
                                record,
                            ) &&
                            !records.iter().any(|known| known.node_id() == record.node_id())
                        {
                            records.push(record.clone());
                        }
                    }
                }
                if *responses >= *total {
                    self.complete_findnode(now, id);
                }
            }
            (RequestKind::TalkReq { .. }, Message::TalkResp { response, .. }) => {
                if let Some(Request { kind: RequestKind::TalkReq { callback, .. }, .. }) =
                    self.take_request(now, id, true)
                {
                    respond(Some(callback), Ok(response.to_vec()));
                }
                self.on_proven(now, key, Origin::Own);
            }
            (_, message) => {
                trace!(target: "net::discv5", src = %key.1, ?message, "ignoring mismatched response");
            }
        }
    }

    /// Completes a FINDNODE request that received all or, on timeout, some of its responses.
    fn complete_findnode(&mut self, now: Instant, id: RequestId) {
        let Some(Request { contact, kind: RequestKind::FindNode { purpose, records, .. }, .. }) =
            self.take_request(now, id, true)
        else {
            return
        };
        let key = contact.key();
        let origin = if matches!(purpose, FindNodePurpose::RequestEnr(_)) {
            Origin::RecordRequest
        } else {
            Origin::Own
        };
        match purpose {
            FindNodePurpose::Query(query_id) => {
                if let Some(query) = self.queries.get_mut(&query_id) {
                    query.on_success(contact.node_id, &records);
                    self.advance_query(now, query_id);
                }
            }
            FindNodePurpose::Refresh => {
                self.refreshing.remove(&contact.node_id);
                if let Some(enr) = records.into_iter().find(|r| r.node_id() == contact.node_id) {
                    self.update_peer_enr(now, key, enr);
                }
            }
            FindNodePurpose::RequestEnr(callback) => {
                match records.into_iter().find(|r| r.node_id() == contact.node_id) {
                    Some(enr) => {
                        self.update_peer_enr(now, key, enr.clone());
                        respond(Some(callback), Ok(enr));
                    }
                    None => respond(Some(callback), Err(RequestError::InvalidResponse)),
                }
            }
        }
        self.on_proven(now, key, origin);
    }

    /// Answers FINDNODE with up to [`QUERY_RESULTS`] records in at most [`MAX_NODES_PACKETS`]
    /// NODES messages.
    fn serve_findnode(
        &mut self,
        now: Instant,
        key: PeerKey,
        request_id: RequestId,
        distances: &Distances,
    ) {
        let mut records = Vec::new();
        let mut log2_distances = [0u64; Distances::MAX_LEN];
        let mut len = 0;
        for &distance in distances.as_slice() {
            if distance == 0 {
                records.push(self.shared.local_enr.read().clone());
            } else if let Some(slot) = log2_distances.get_mut(len) {
                *slot = u64::from(distance);
                len += 1;
            }
        }
        if len > 0 {
            let kbuckets = self.shared.kbuckets.read();
            let nodes = kbuckets.nodes_by_distances(
                log2_distances.get(..len).unwrap_or_default(),
                QUERY_RESULTS + 1,
            );
            records.extend(
                nodes
                    .into_iter()
                    .filter(|entry| *entry.node.key.preimage() != key.0)
                    .map(|entry| entry.node.value.clone()),
            );
        }
        records.truncate(QUERY_RESULTS);

        // Pack greedily: every message holds as many records as fit, at least one.
        let mut ranges: [Range<usize>; MAX_NODES_PACKETS as usize] = std::array::from_fn(|_| 0..0);
        let mut packets = 0;
        let mut start = 0;
        while packets < ranges.len() && (start < records.len() || packets == 0) {
            let mut end = start;
            while end < records.len() &&
                records.get(start..=end).is_some_and(|chunk| {
                    nodes_message(request_id, 1, chunk).encoded_len() <= MAX_MESSAGE_SIZE
                })
            {
                end += 1;
            }
            if end == start && start < records.len() {
                // A single record never exceeds the message size, skip it if it would.
                start += 1;
                continue
            }
            if let Some(range) = ranges.get_mut(packets) {
                *range = start..end;
            }
            packets += 1;
            start = end;
        }
        let total = u8::try_from(packets).unwrap_or(u8::MAX);
        let Some(peer) = live_peer(&mut self.sessions, &self.shared.active_sessions, &key, now)
        else {
            return
        };
        for range in ranges.into_iter().take(packets) {
            let message = nodes_message(request_id, total, records.get(range).unwrap_or_default());
            if let Err(err) = self.outbox.push(key.1, |buf| {
                encode_message_packet(buf, &peer.mask, &self.local_id, &mut peer.session, &message)
            }) {
                debug!(target: "net::discv5", %err, "failed to encode NODES");
            }
        }
    }

    /// Runs after a session became established: emits its event, counts incoming sessions for the
    /// address check and pings incoming nodes that can enter the table, unless a request to the
    /// node is pending or too many such pings are in flight.
    fn on_established(&mut self, now: Instant, key: PeerKey) {
        let Some(peer) = self.sessions.peek(&key) else { return };
        let direction = peer.direction;
        let unproven = (direction == ConnectionDirection::Incoming)
            .then(|| peer.enr.clone())
            .flatten()
            .filter(|enr| self.ip_mode.advertises(enr, key.1));
        if direction == ConnectionDirection::Incoming &&
            let Some(votes) = &mut self.votes
        {
            votes.on_incoming_session(key.1.is_ipv4());
        }
        self.announce(key);
        if let Some(enr) = unproven &&
            !self.table_status(key.0).is_some_and(|status| status.is_connected()) &&
            let Some(contact) = Contact::from_enr(self.ip_mode, enr)
        {
            // A node that keeps handshaking gets one ping, not one per handshake.
            self.start_proof_ping(now, contact, Some(key.1.ip()), true);
        }
    }

    /// Emits the session event of a session whose record is known, once.
    fn announce(&mut self, key: PeerKey) {
        let Some(peer) = self.sessions.peek_mut(&key) else { return };
        let Some(enr) = peer.enr.as_ref().filter(|_| !peer.announced) else { return };
        peer.announced = true;
        let enr = enr.clone();
        let advertised = match key.1 {
            SocketAddr::V4(_) => enr.udp4_socket().map(SocketAddr::V4),
            SocketAddr::V6(_) => enr.udp6_socket().map(SocketAddr::V6),
        };
        if advertised.is_none_or(|advertised| canonical(advertised) == key.1) {
            self.emit(Event::SessionEstablished(enr, key.1));
        } else {
            self.emit(Event::UnverifiableEnr { enr, socket: key.1 });
        }
    }

    /// Inserts or marks connected a node that answered our request, if its record advertises
    /// the socket it answered from and requests go to that socket. A node that answered from
    /// another socket its record advertises is pinged on the socket requests go to instead. A
    /// member the table contacts on the socket it answered from is marked connected, and pinged
    /// on the other socket only if the session holds a newer record of it than the table. Nothing
    /// to do for a connected member whose table record is as new as the session's: only a newer
    /// record replaces the table's, once the member answered from the socket requests to that
    /// record go to. `origin` is why the answered request was sent.
    fn on_proven(&mut self, now: Instant, key: PeerKey, origin: Origin) {
        let Some(peer) = self.sessions.peek(&key) else { return };
        let Some(enr) = peer.enr.as_ref().filter(|enr| self.ip_mode.advertises(enr, key.1)) else {
            return
        };
        let k = kbucket_key(key.0);
        // Whether the node is a connected member, and whether the table holds an older record of
        // it than this session, e.g. because the newer one prefers another socket than the one it
        // arrived on.
        let (connected, outdated) = self
            .shared
            .kbuckets
            .read()
            .get_bucket(&k)
            .and_then(|bucket| bucket.get(&k))
            .map_or((false, false), |node| {
                (node.status.is_connected(), node.value.seq() < enr.seq())
            });
        if connected && !outdated {
            return
        }
        if self.ip_mode.get_contactable_addr(enr) != Some(key.1) {
            // A member the table contacts on this socket is alive, whatever socket a newer record
            // of it prefers.
            let in_table = self.set_table_state(key, ConnectionState::Connected);
            // Any other node answered from its other advertised socket. The table holds a node
            // only once it answered from the socket requests go to, so it enters when it answers
            // there, and a member with a newer record moves there. It stays an incoming node if
            // it contacted us, on this session or before the ping it answered.
            if (!in_table || outdated) &&
                let Some(contact) = Contact::from_enr(self.ip_mode, enr.clone())
            {
                self.start_proof_ping(
                    now,
                    contact,
                    (origin != Origin::RecordRequest).then_some(key.1.ip()),
                    origin == Origin::Incoming || peer.direction == ConnectionDirection::Incoming,
                );
            }
            if in_table {
                self.schedule_ping(now, key.0);
            }
            return
        }
        let enr = enr.clone();
        // A node that contacted us before we sent the ping it answered is incoming, whatever
        // session that ping ended up on.
        let mut direction =
            if origin == Origin::Incoming { ConnectionDirection::Incoming } else { peer.direction };
        let mut kbuckets = self.shared.kbuckets.write();
        // A ban is recorded before it clears the table, so a node banned while its response was on
        // the way is either refused here or removed by the ban.
        {
            let bans = self.shared.bans.read();
            if bans.is_node_banned(&key.0, now) || bans.is_ip_banned(key.1.ip(), now) {
                return
            }
        }
        // The record advertises the session's socket, see above.
        if !subnet_has_room(&kbuckets, self.ip_mode, &k, key.1.ip()) {
            // Only a member whose new record moved it into a full subnet is removed.
            let removed = kbuckets.remove(&k);
            trace!(target: "net::discv5",
                node_id = %key.0,
                removed,
                "subnet of proven node is full"
            );
            return
        }
        // A member or pending node keeps its direction: answering a later request on a session we
        // initiated does not turn a node that contacted us into one we found.
        if let Entry::Present(_, status) | Entry::Pending(_, status) = kbuckets.entry(&k) {
            direction = status.direction;
        }
        let status = NodeStatus { direction, state: ConnectionState::Connected };
        let result = kbuckets.insert_or_update(&k, enr, status, now);
        drop(kbuckets);
        trace!(target: "net::discv5", node_id = %key.0, ?result, "node proved its endpoint");
        match result {
            InsertResult::Inserted => {
                self.emit(Event::NodeInserted { node_id: key.0, replaced: None });
                self.schedule_ping(now, key.0);
            }
            InsertResult::StatusUpdated { promoted_to_connected: true } |
            InsertResult::Updated { promoted_to_connected: true } => {
                self.schedule_ping(now, key.0);
            }
            // A full bucket made the node its pending node: the member it would replace keeps its
            // slot if it answers. A refused node, including one that is pending already, is left
            // untouched. Either way the node is not a member yet, so its next response offers it
            // again.
            InsertResult::Pending { disconnected } => {
                // Deadlines arrive in order, so equal ones share an entry. A full queue moves its
                // latest entry to this deadline, delaying that entry's node until then: one
                // `apply_pending` call applies every due node.
                let deadline = now + KBUCKET_PENDING_TIMEOUT;
                if self.pending_deadlines.back() != Some(&deadline) {
                    if self.pending_deadlines.len() < MAX_PENDING_DEADLINES {
                        self.pending_deadlines.push_back(deadline);
                    } else if let Some(back) = self.pending_deadlines.back_mut() {
                        *back = deadline;
                    }
                }
                self.ping_member(now, &disconnected);
            }
            _ => {}
        }
    }

    /// Records the external address a PONG reports and updates the local ENR if it wins.
    fn on_vote(&mut self, now: Instant, key: PeerKey, recipient: SocketAddr) {
        // Only a connected member we found ourselves votes. A node that contacted us chose its own
        // identity and socket, and answering the proof ping does not change that. The table says
        // which it is, not the session: a node makes us initiate a new one by answering a request
        // with a WHOAREYOU.
        let trusted = self
            .table_status(key.0)
            .is_some_and(|status| status.is_connected() && !status.is_incoming());
        let Some(votes) = &mut self.votes else { return };
        let Some(winner) =
            votes.insert(now, key.0, recipient, trusted, self.ip_mode == IpMode::DualStack)
        else {
            return
        };
        let advertised = {
            let enr = self.shared.local_enr.read();
            match winner {
                SocketAddr::V4(_) => enr.udp4_socket().map(SocketAddr::V4),
                SocketAddr::V6(_) => enr.udp6_socket().map(SocketAddr::V6),
            }
        };
        if advertised == Some(winner) {
            return
        }
        let result = self.shared.local_enr.write().set_udp_socket(winner, &self.shared.secret_key);
        match result {
            Ok(()) => {
                debug!(target: "net::discv5", %winner, "updated local enr socket from peer votes");
                votes.on_enr_updated(now, winner.is_ipv4());
                self.emit(Event::SocketUpdated(winner));
            }
            Err(err) => debug!(target: "net::discv5", %err, "failed to update local enr socket"),
        }
    }

    /// Removes the advertised UDP sockets of families that turned out unreachable.
    fn revoke_enr_socket(&self, ipv4: bool, ipv6: bool) {
        let key = &self.shared.secret_key;
        let mut enr = self.shared.local_enr.write();
        if ipv4 {
            match enr.remove_udp_socket(key) {
                Ok(()) => debug!(target: "net::discv5", "removed unreachable ipv4 enr socket"),
                Err(err) => {
                    debug!(target: "net::discv5", %err, "failed to remove unreachable ipv4 enr socket")
                }
            }
        }
        if ipv6 {
            match enr.remove_udp6_socket(key) {
                Ok(()) => debug!(target: "net::discv5", "removed unreachable ipv6 enr socket"),
                Err(err) => {
                    debug!(target: "net::discv5", %err, "failed to remove unreachable ipv6 enr socket")
                }
            }
        }
    }

    /// Requests the record of a node with a newer one than ours, unless that request is in flight
    /// already.
    fn refresh_enr(&mut self, now: Instant, key: PeerKey) {
        let Some(enr) = self.sessions.peek(&key).and_then(|peer| peer.enr.clone()) else { return };
        if !self.refreshing.insert(key.0) {
            return
        }
        let contact =
            Contact { node_id: key.0, public_key: enr.public_key(), socket: key.1, enr: Some(enr) };
        let kind = RequestKind::find_node(
            Distances::new([0]).unwrap_or_default(),
            FindNodePurpose::Refresh,
        );
        self.start_request(now, contact, kind);
    }

    /// Stores a record the node sent about itself, if newer than the known one.
    ///
    /// The table record of a member is replaced only by a record that advertises the socket of the
    /// session it arrived on, so a member cannot move to an address it did not answer from, e.g. to
    /// leave a full subnet. Any other record leaves the member and its proven record untouched
    /// until the member answers from the socket requests to that record go to, see
    /// [`Self::on_proven`].
    fn update_peer_enr(&mut self, now: Instant, key: PeerKey, enr: Enr<SecretKey>) {
        if let Some(peer) = live_peer(&mut self.sessions, &self.shared.active_sessions, &key, now) &&
            peer.enr.as_ref().is_none_or(|known| known.seq() < enr.seq())
        {
            peer.enr = Some(enr.clone());
        }
        let k = kbucket_key(key.0);
        let mut kbuckets = self.shared.kbuckets.write();
        let outdated = kbuckets
            .get_bucket(&k)
            .and_then(|bucket| bucket.get(&k))
            .is_some_and(|node| node.value.seq() < enr.seq());
        if outdated && self.ip_mode.get_contactable_addr(&enr) == Some(key.1) {
            if subnet_has_room(&kbuckets, self.ip_mode, &k, key.1.ip()) {
                let result = kbuckets.update_node(&k, enr, None);
                trace!(target: "net::discv5", node_id = %key.0, ?result, "updated table record");
            } else {
                kbuckets.remove(&k);
                trace!(target: "net::discv5",
                    node_id = %key.0,
                    "removed node that moved into a full subnet"
                );
            }
        }
        drop(kbuckets);
        self.announce(key);
    }

    /// Counts a handshake packet that failed to answer the challenge of `key`, and drops the
    /// challenge after [`MAX_HANDSHAKE_FAILURES`] of them.
    fn on_failed_handshake(&mut self, key: PeerKey) {
        let Some(challenge) = self.challenges.peek_mut(&key) else { return };
        challenge.failures += 1;
        if challenge.failures >= MAX_HANDSHAKE_FAILURES {
            trace!(target: "net::discv5", src = %key.1, "too many failed handshakes, dropping challenge");
            self.challenges.remove(&key);
        }
    }

    /// Answers an undecryptable message packet with a WHOAREYOU, resending the pending one, unless
    /// its subnet was sent [`MAX_CHALLENGES_PER_SUBNET`] in the current window.
    fn send_challenge(&mut self, now: Instant, key: PeerKey, nonce: &MessageNonce) {
        if let Some(challenge) = self.challenges.peek(&key).filter(|c| c.expires > now) {
            let packet = challenge.packet;
            self.outbox.push(key.1, |buf| buf.extend_from_slice(&packet));
            trace!(target: "net::discv5", src = %key.1, "resent WHOAREYOU");
            return
        }
        let ip = key.1.ip();
        if !is_local_network(ip) &&
            let Some((window_end, sent)) =
                self.challenge_windows.get_or_insert(subnet(ip), || (now + REQUEST_TIMEOUT, 0))
        {
            if *window_end <= now {
                (*window_end, *sent) = (now + REQUEST_TIMEOUT, 0);
            }
            if *sent == MAX_CHALLENGES_PER_SUBNET {
                trace!(target: "net::discv5", src = %key.1, "too many challenges for the subnet");
                return
            }
            *sent += 1;
        }
        let enr = self.sessions.peek(&key).and_then(|peer| peer.enr.clone()).or_else(|| {
            let k = kbucket_key(key.0);
            self.shared
                .kbuckets
                .read()
                .get_bucket(&k)
                .and_then(|bucket| bucket.get(&k))
                .map(|node| node.value.clone())
        });
        let mask = HeaderMask::new(&key.0);
        let enr_seq = enr.as_ref().map_or(0, Enr::seq);
        let (data, packet) = self.outbox.push(key.1, |buf| {
            let start = buf.len();
            let data = encode_whoareyou_packet(buf, &mask, nonce, enr_seq);
            let mut packet = [0; MIN_PACKET_SIZE];
            if let Some(written) = buf.get(start..) {
                packet.copy_from_slice(written);
            }
            (data, packet)
        });
        trace!(target: "net::discv5", src = %key.1, "sent WHOAREYOU");
        self.challenges.insert(
            key,
            Challenge { packet, data, enr, expires: now + REQUEST_TIMEOUT, failures: 0 },
        );
    }

    /// Sends a message on an established session, dropping it if there is none.
    fn send_message(&mut self, now: Instant, key: PeerKey, message: &Message<'_>) {
        let Some(peer) = live_peer(&mut self.sessions, &self.shared.active_sessions, &key, now)
        else {
            trace!(target: "net::discv5", src = %key.1, "no session to send response");
            return
        };
        if let Err(err) = self.outbox.push(key.1, |buf| {
            encode_message_packet(buf, &peer.mask, &self.local_id, &mut peer.session, message)
        }) {
            debug!(target: "net::discv5", %err, "failed to encode message");
        }
    }

    /// Registers a request and sends it.
    fn start_request(&mut self, now: Instant, contact: Contact, kind: RequestKind) {
        let error = if contact.node_id == self.local_id {
            Some(RequestError::SelfRequest)
        } else if self.is_contact_banned(&contact, now) {
            Some(RequestError::Banned)
        } else if self.requests.len() >= MAX_ACTIVE_REQUESTS {
            Some(RequestError::TooManyRequests)
        } else {
            None
        };
        if let Some(error) = error {
            self.on_request_failed(now, contact.node_id, kind, error);
            return
        }
        let mut id = RequestId::random();
        while self.requests.contains_key(&id) {
            id = RequestId::random();
        }
        self.requests
            .insert(id, Request { contact, kind, deadline: None, challenged: false, nonce: None });
        self.send_request(now, id);
    }

    /// Sends a registered request: on the session, behind a handshake in flight, or as a random
    /// packet that starts a handshake.
    fn send_request(&mut self, now: Instant, id: RequestId) {
        let Some(request) = self.requests.get_mut(&id) else { return };
        let key = request.contact.key();
        let nonce = if let Some(peer) =
            live_peer(&mut self.sessions, &self.shared.active_sessions, &key, now)
        {
            let local_seq = self.shared.local_enr.read().seq();
            let message = request.kind.message(id, local_seq);
            match self.outbox.push(key.1, |buf| {
                encode_message_packet(buf, &peer.mask, &self.local_id, &mut peer.session, &message)
            }) {
                Ok(nonce) => nonce,
                Err(err) => {
                    debug!(target: "net::discv5", %err, "failed to encode request");
                    self.fail_request(now, id, RequestError::MessageTooLarge);
                    return
                }
            }
        } else {
            match self.handshakes.get_mut(&key) {
                Some(handshake) if handshake.request != id => {
                    if handshake.queued.len() < MAX_QUEUED_REQUESTS {
                        handshake.queued.push_back(id);
                    } else {
                        self.fail_request(now, id, RequestError::TooManyRequests);
                    }
                    return
                }
                Some(_) => {}
                None => {
                    self.handshakes.insert(key, Handshake { request: id, queued: VecDeque::new() });
                }
            }
            let mask = HeaderMask::new(&key.0);
            self.outbox.push(key.1, |buf| encode_random_packet(buf, &mask, &self.local_id))
        };
        request.track_nonce(&mut self.nonces, id, nonce);
        let deadline = now + REQUEST_TIMEOUT;
        request.deadline = Some(deadline);
        self.request_timeouts.push_back((deadline, id));
        if self.request_timeouts.len() > 4 * MAX_ACTIVE_REQUESTS {
            let requests = &self.requests;
            self.request_timeouts.retain(|(deadline, id)| {
                requests.get(id).is_some_and(|r| r.deadline == Some(*deadline))
            });
        }
    }

    fn on_request_timeout(&mut self, now: Instant, id: RequestId) {
        let Some(request) = self.requests.get_mut(&id) else { return };
        if let RequestKind::FindNode { responses, .. } = request.kind &&
            responses > 0
        {
            self.complete_findnode(now, id);
            return
        }
        let key = request.contact.key();
        trace!(target: "net::discv5", node_id = %key.0, src = %key.1, "request timed out");
        self.fail_request(now, id, RequestError::Timeout);
        // The session stays: a lost packet does not mean the node lost the session, and if it
        // did, it answers our next message with a WHOAREYOU.
        self.set_table_state(key, ConnectionState::Disconnected);
    }

    /// Removes a request. If it started a handshake, the requests waiting for it are sent again
    /// when `requeue` is set, or failed otherwise.
    fn take_request(&mut self, now: Instant, id: RequestId, requeue: bool) -> Option<Request> {
        let request = self.requests.remove(&id)?;
        if let Some(nonce) = &request.nonce {
            self.nonces.remove(&(request.contact.socket, *nonce));
        }
        let key = request.contact.key();
        if self.handshakes.get(&key).is_some_and(|handshake| handshake.request == id) &&
            let Some(handshake) = self.handshakes.remove(&key)
        {
            for queued in handshake.queued {
                if requeue {
                    self.send_request(now, queued);
                } else {
                    self.fail_request(now, queued, RequestError::Timeout);
                }
            }
        }
        Some(request)
    }

    fn fail_request(&mut self, now: Instant, id: RequestId, error: RequestError) {
        if let Some(request) = self.take_request(now, id, error != RequestError::Timeout) {
            self.on_request_failed(now, request.contact.node_id, request.kind, error);
        }
    }

    /// Reports a failed request to whoever waits for it.
    fn on_request_failed(
        &mut self,
        now: Instant,
        node_id: NodeId,
        kind: RequestKind,
        error: RequestError,
    ) {
        match kind {
            RequestKind::Ping { callback, .. } => respond(callback, Err(error)),
            RequestKind::TalkReq { callback, .. } => respond(Some(callback), Err(error)),
            RequestKind::FindNode { purpose, .. } => match purpose {
                FindNodePurpose::Query(query_id) => {
                    if let Some(query) = self.queries.get_mut(&query_id) {
                        query.on_failure(node_id);
                        self.advance_query(now, query_id);
                    }
                }
                FindNodePurpose::Refresh => {
                    self.refreshing.remove(&node_id);
                }
                FindNodePurpose::RequestEnr(callback) => respond(Some(callback), Err(error)),
            },
        }
    }

    fn start_query(
        &mut self,
        now: Instant,
        target: NodeId,
        callback: oneshot::Sender<Result<Vec<Enr<SecretKey>>, RequestError>>,
    ) {
        if self.queries.len() >= MAX_QUERIES {
            respond(Some(callback), Err(RequestError::TooManyRequests));
            return
        }
        // Seeds are all members, whatever their connection state.
        let seeds = self
            .shared
            .kbuckets
            .read()
            .closest_values(&kbucket_key(target))
            .take(QUERY_RESULTS)
            .map(|closest| closest.value)
            .collect::<Vec<_>>();
        if seeds.is_empty() {
            respond(Some(callback), Ok(Vec::new()));
            return
        }
        let id = self.next_query_id;
        self.next_query_id += 1;
        self.queries.insert(id, Query::new(target, seeds, callback));
        self.query_timeouts.push_back((now + QUERY_TIMEOUT, id));
        if self.query_timeouts.len() > 4 * MAX_QUERIES {
            let queries = &self.queries;
            self.query_timeouts.retain(|(_, id)| queries.contains_key(id));
        }
        trace!(target: "net::discv5", id, %target, "started query");
        self.advance_query(now, id);
    }

    /// Asks the next candidates of a query, or finishes it.
    fn advance_query(&mut self, now: Instant, id: QueryId) {
        let Some(query) = self.queries.get_mut(&id) else { return };
        let Some(peers) = query.poll() else {
            if let Some(query) = self.queries.remove(&id) {
                trace!(target: "net::discv5", id, "query finished");
                query.finish();
            }
            return
        };
        for enr in peers {
            let node_id = enr.node_id();
            let Some(query) = self.queries.get_mut(&id) else { return };
            let distances = query.distances(node_id);
            match Contact::from_enr(self.ip_mode, enr) {
                Some(contact) => self.start_request(
                    now,
                    contact,
                    RequestKind::find_node(distances, FindNodePurpose::Query(id)),
                ),
                None => {
                    query.on_failure(node_id);
                    self.advance_query(now, id);
                }
            }
        }
    }

    /// Pings a table member and schedules its next ping.
    ///
    /// A member is pinged whatever its connection state, because one lost datagram marks it
    /// disconnected and its answer to a later ping connects it again.
    fn ping_table_node(&mut self, now: Instant, node_id: NodeId) {
        if self.table_status(node_id).is_some() {
            self.ping_member(now, &kbucket_key(node_id));
            self.schedule_ping(now, node_id);
        }
    }

    /// Pings a table member, whatever its connection state. Answering marks it connected.
    fn ping_member(&mut self, now: Instant, key: &Key<NodeId>) {
        let enr = self
            .shared
            .kbuckets
            .read()
            .get_bucket(key)
            .and_then(|bucket| bucket.get(key))
            .map(|node| node.value.clone());
        if let Some(contact) = enr.and_then(|enr| Contact::from_enr(self.ip_mode, enr)) {
            self.start_request(
                now,
                contact,
                RequestKind::Ping { callback: None, provoked_by: None, incoming: false },
            );
        }
    }

    /// Pings a node so that it can prove the socket requests to it go to: a node that is not a
    /// connected member, or a member whose newer record prefers another socket than the one the
    /// table contacts it on. Skipped if a request to that socket is pending, since its answer
    /// proves the node as well. `provoked_by` is the address of the node if it made us send the
    /// ping: such a ping is also skipped if [`MAX_PROOF_PINGS`] of them are in flight, or
    /// [`MAX_PROOF_PINGS_PER_SUBNET`] for nodes of its subnet. Only the ping to a node whose
    /// record the application asked for is not provoked, because nothing asks for that record
    /// again. `incoming` is whether the node contacted us, see [`RequestKind::Ping`].
    fn start_proof_ping(
        &mut self,
        now: Instant,
        contact: Contact,
        provoked_by: Option<IpAddr>,
        incoming: bool,
    ) {
        let mut asked = false;
        let mut provoked = 0;
        let mut in_subnet = 0;
        for request in self.requests.values() {
            asked |= request.contact.key() == contact.key();
            if let RequestKind::Ping { provoked_by: Some(other), .. } = request.kind {
                provoked += 1;
                in_subnet += usize::from(provoked_by.is_some_and(|ip| subnet(ip) == subnet(other)));
            }
        }
        let has_room = provoked_by.is_none_or(|ip| {
            provoked < MAX_PROOF_PINGS &&
                (in_subnet < MAX_PROOF_PINGS_PER_SUBNET || is_local_network(ip))
        });
        if !asked && has_room {
            self.start_request(
                now,
                contact,
                RequestKind::Ping { callback: None, provoked_by, incoming },
            );
        }
    }

    /// Schedules the next liveness ping of a table node, unless one is scheduled already.
    fn schedule_ping(&mut self, now: Instant, node_id: NodeId) {
        if self.pings.len() < MAX_SCHEDULED_PINGS && self.scheduled_pings.insert(node_id) {
            self.pings.push_back((now + PING_INTERVAL, node_id));
        }
    }

    fn is_node_banned(&self, node_id: &NodeId, now: Instant) -> bool {
        self.shared.bans.read().is_node_banned(node_id, now)
    }

    /// Returns the routing table status of `node_id`, `None` if it is not a member.
    fn table_status(&self, node_id: NodeId) -> Option<NodeStatus> {
        let k = kbucket_key(node_id);
        self.shared
            .kbuckets
            .read()
            .get_bucket(&k)
            .and_then(|bucket| bucket.get(&k))
            .map(|n| n.status)
    }

    /// Sets the connection state of the member or pending node `key.0` if the table contacts it on
    /// `key.1`, and returns whether it does. A request to another socket than the one the table
    /// holds, e.g. the socket of a stale record a lookup returned, says nothing about the member
    /// or pending node.
    fn set_table_state(&self, key: PeerKey, state: ConnectionState) -> bool {
        let k = kbucket_key(key.0);
        let mut kbuckets = self.shared.kbuckets.write();
        let socket = match kbuckets.entry(&k) {
            Entry::Present(entry, _) => self.ip_mode.get_contactable_addr(entry.value()),
            Entry::Pending(entry, _) => self.ip_mode.get_contactable_addr(entry.value()),
            _ => None,
        };
        if socket != Some(key.1) {
            return false
        }
        let result = kbuckets.update_node_status(&k, state, None);
        trace!(target: "net::discv5", node_id = %key.0, ?state, ?result, "updated node state");
        true
    }

    fn is_contact_banned(&self, contact: &Contact, now: Instant) -> bool {
        let bans = self.shared.bans.read();
        bans.is_node_banned(&contact.node_id, now) || bans.is_ip_banned(contact.socket.ip(), now)
    }

    fn insert_session(&mut self, key: PeerKey, peer: Peer) {
        self.sessions.insert(key, peer);
        self.update_active_sessions();
    }

    fn update_active_sessions(&self) {
        self.shared.active_sessions.store(self.sessions.len(), Ordering::Relaxed);
    }

    fn emit(&self, event: Event) {
        if let Err(err) = self.events.try_send(event) {
            self.metrics.dropped_events.increment(1);
            trace!(target: "net::discv5", %err, "dropped event");
        }
    }
}

/// State shared between the [`Service`] and the [`Discv5`](crate::Discv5) handle.
#[derive(Debug)]
pub(crate) struct Shared {
    /// Local secret key, signs the local ENR.
    pub(crate) secret_key: SecretKey,
    /// Local node record.
    pub(crate) local_enr: RwLock<Enr<SecretKey>>,
    /// Routing table. Members are nodes that proved their endpoint or were added by the handle.
    pub(crate) kbuckets: RwLock<KBucketsTable<NodeId, Enr<SecretKey>>>,
    /// Banned node ids and IPs.
    pub(crate) bans: RwLock<Bans>,
    /// Address families the service can send to.
    pub(crate) ip_mode: IpMode,
    /// Number of sessions.
    pub(crate) active_sessions: AtomicUsize,
}

/// Banned node ids and IPs, each with an optional expiry. The maps are not capped, since making
/// room would lift an active ban. Expired bans are dropped whenever a map is full, before it
/// grows.
#[derive(Debug, Default)]
pub(crate) struct Bans {
    nodes: HashMap<NodeId, Option<Instant>>,
    ips: HashMap<IpAddr, Option<Instant>>,
}

impl Bans {
    /// Bans a node id for `duration` from `now`, or indefinitely if `None`.
    pub(crate) fn ban_node(&mut self, node_id: NodeId, now: Instant, duration: Option<Duration>) {
        insert_ban(&mut self.nodes, node_id, now, duration)
    }

    /// Bans an IP for `duration` from `now`, or indefinitely if `None`.
    pub(crate) fn ban_ip(&mut self, ip: IpAddr, now: Instant, duration: Option<Duration>) {
        insert_ban(&mut self.ips, ip.to_canonical(), now, duration)
    }

    /// Returns `true` if the node id is banned at `now`.
    pub(crate) fn is_node_banned(&self, node_id: &NodeId, now: Instant) -> bool {
        self.nodes.get(node_id).is_some_and(|until| until.is_none_or(|until| now < until))
    }

    /// Returns `true` if the IP is banned at `now`.
    pub(crate) fn is_ip_banned(&self, ip: IpAddr, now: Instant) -> bool {
        !self.ips.is_empty() &&
            self.ips
                .get(&ip.to_canonical())
                .is_some_and(|until| until.is_none_or(|until| now < until))
    }
}

/// Inserts a ban of `duration` from `now`, an indefinite one if `None`, after dropping the
/// expired bans of a full map.
fn insert_ban<K: Eq + Hash>(
    bans: &mut HashMap<K, Option<Instant>>,
    key: K,
    now: Instant,
    duration: Option<Duration>,
) {
    if bans.len() == bans.capacity() {
        bans.retain(|_, until| until.is_none_or(|until| now < until));
    }
    bans.insert(key, duration.and_then(|duration| now.checked_add(duration)));
}

/// Packets queued for sending: one buffer holding all packets back to back.
#[derive(Debug, Default)]
pub struct Outbox {
    /// Encoded packets.
    buf: Vec<u8>,
    /// Destination and byte range of each packet in `buf`.
    packets: Vec<(SocketAddr, Range<usize>)>,
}

impl Outbox {
    /// Returns the packets in the order they were queued.
    pub fn iter(&self) -> impl Iterator<Item = (SocketAddr, &[u8])> {
        self.packets.iter().filter_map(|(addr, range)| Some((*addr, self.buf.get(range.clone())?)))
    }

    /// Returns the number of packets.
    pub const fn len(&self) -> usize {
        self.packets.len()
    }

    /// Returns `true` if there are no packets.
    pub const fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Removes all packets, keeping the memory.
    pub fn clear(&mut self) {
        self.buf.clear();
        self.packets.clear();
    }

    /// Appends the packet `encode` writes to the buffer. Writing nothing queues nothing.
    fn push<T>(&mut self, to: SocketAddr, encode: impl FnOnce(&mut Vec<u8>) -> T) -> T {
        let start = self.buf.len();
        let result = encode(&mut self.buf);
        if self.buf.len() > start {
            self.packets.push((to, start..self.buf.len()));
        }
        result
    }
}

/// A command from the [`Discv5`](crate::Discv5) handle.
#[derive(Debug)]
pub enum Command {
    /// Pings a node. A node that answers from the socket its record advertises enters the
    /// routing table, with or without a callback.
    Ping {
        /// The node.
        enr: Enr<SecretKey>,
        /// Receives the PONG.
        callback: Option<oneshot::Sender<Result<Pong, RequestError>>>,
    },
    /// Looks up the nodes closest to `target`.
    FindNode {
        /// The lookup target.
        target: NodeId,
        /// Receives up to 16 records of the closest nodes that answered, closest first.
        callback: oneshot::Sender<Result<Vec<Enr<SecretKey>>, RequestError>>,
    },
    /// Requests the record of a node known only by its public key and socket.
    RequestEnr {
        /// Node id of the node.
        node_id: NodeId,
        /// Public key of the node.
        public_key: PublicKey,
        /// UDP socket of the node.
        socket: SocketAddr,
        /// Receives the node's record.
        callback: oneshot::Sender<Result<Enr<SecretKey>, RequestError>>,
    },
    /// Sends a TALKREQ.
    TalkReq {
        /// The node.
        enr: Enr<SecretKey>,
        /// Application protocol.
        protocol: Vec<u8>,
        /// Request payload.
        request: Vec<u8>,
        /// Receives the TALKRESP payload.
        callback: oneshot::Sender<Result<Vec<u8>, RequestError>>,
    },
    /// Answers a TALKREQ, sent by [`TalkRequest`].
    TalkResp {
        /// Node id of the requester.
        node_id: NodeId,
        /// Socket of the requester.
        socket: SocketAddr,
        /// Request id of the TALKREQ.
        request_id: RequestId,
        /// Response payload.
        response: Vec<u8>,
    },
}

/// A PONG response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pong {
    /// ENR sequence number of the responder.
    pub enr_seq: u64,
    /// Our socket as observed by the responder.
    pub recipient: SocketAddr,
}

/// Events of the discv5 node.
#[derive(Debug)]
pub enum Event {
    /// A session was established with a node whose record is consistent with the observed
    /// socket: it advertises no UDP socket of that address family, or exactly this one.
    SessionEstablished(Enr<SecretKey>, SocketAddr),
    /// A session was established with a node whose record advertises another UDP socket than the
    /// observed one, e.g. a node behind NAT.
    UnverifiableEnr {
        /// Record of the node.
        enr: Enr<SecretKey>,
        /// Observed socket of the node.
        socket: SocketAddr,
    },
    /// A node entered the routing table, possibly replacing a disconnected one.
    NodeInserted {
        /// The inserted node.
        node_id: NodeId,
        /// The evicted node.
        replaced: Option<NodeId>,
    },
    /// Peer votes changed the advertised UDP socket of the local node.
    SocketUpdated(SocketAddr),
    /// A node sent a TALKREQ. Dropping the request answers it with an empty TALKRESP.
    TalkRequest(TalkRequest),
    /// A datagram that is not a discv5 packet, e.g. discv4 traffic on a shared socket.
    UnrecognizedFrame {
        /// Sender of the datagram.
        src_address: SocketAddr,
        /// The datagram, unmodified.
        packet: Vec<u8>,
    },
}

/// A TALKREQ received from a node.
///
/// Answer it with [`TalkRequest::respond`]. Dropping it answers with an empty response, as
/// expected for unknown protocols.
#[derive(Debug)]
pub struct TalkRequest {
    node_id: NodeId,
    socket: SocketAddr,
    request_id: RequestId,
    protocol: Vec<u8>,
    body: Vec<u8>,
    /// Command channel of the service, `None` once answered.
    responder: Option<mpsc::WeakSender<Command>>,
}

impl TalkRequest {
    /// Returns the node id of the requester.
    pub const fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    /// Returns the socket the request came from.
    pub const fn socket(&self) -> SocketAddr {
        self.socket
    }

    /// Returns the application protocol.
    pub fn protocol(&self) -> &[u8] {
        &self.protocol
    }

    /// Returns the request payload.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Sends `response` to the requester. Best effort: the response is dropped if the service
    /// stopped or its command channel is full.
    pub fn respond(mut self, response: Vec<u8>) {
        self.send(response);
    }

    fn send(&mut self, response: Vec<u8>) {
        let Some(commands) = self.responder.take().and_then(|weak| weak.upgrade()) else { return };
        let command = Command::TalkResp {
            node_id: self.node_id,
            socket: self.socket,
            request_id: self.request_id,
            response,
        };
        if let Err(err) = commands.try_send(command) {
            trace!(target: "net::discv5", %err, "dropped TALKRESP");
        }
    }
}

impl Drop for TalkRequest {
    fn drop(&mut self) {
        self.send(Vec::new());
    }
}

/// A session with a node.
#[derive(Debug)]
struct Peer {
    session: Session,
    /// Header mask of packets sent to the node.
    mask: HeaderMask,
    /// Record of the node, `None` until known.
    enr: Option<Enr<SecretKey>>,
    /// Who initiated the session.
    direction: ConnectionDirection,
    /// Whether the node proved it holds the session keys. Sessions we initiated are not
    /// established until the node sent a packet we could decrypt.
    established: bool,
    /// Whether the session event was emitted.
    announced: bool,
    /// When the session expires.
    expires: Instant,
}

impl Peer {
    fn new(
        session: Session,
        mask: HeaderMask,
        enr: Option<Enr<SecretKey>>,
        direction: ConnectionDirection,
        now: Instant,
    ) -> Self {
        Self {
            session,
            mask,
            enr,
            direction,
            established: false,
            announced: false,
            expires: now + SESSION_TIMEOUT,
        }
    }
}

/// A WHOAREYOU challenge we sent.
#[derive(Debug)]
struct Challenge {
    /// The encoded WHOAREYOU packet, resent byte for byte.
    packet: [u8; MIN_PACKET_SIZE],
    /// Challenge data, input of the handshake.
    data: ChallengeData,
    /// Record of the node we already knew.
    enr: Option<Enr<SecretKey>>,
    /// When the challenge expires.
    expires: Instant,
    /// Number of handshake packets that failed to answer it.
    failures: u8,
}

/// The fields of a received handshake packet.
struct HandshakePacket<'a> {
    nonce: &'a MessageNonce,
    authenticated_data: &'a [u8],
    ciphertext: &'a mut [u8],
    id_signature: &'a [u8],
    ephemeral_pubkey: &'a [u8],
    record: Option<&'a [u8]>,
}

/// A handshake we initiated.
#[derive(Debug)]
struct Handshake {
    /// The request whose random packet started the handshake.
    request: RequestId,
    /// Requests waiting for the session, at most [`MAX_QUEUED_REQUESTS`].
    queued: VecDeque<RequestId>,
}

/// A node we send a request to.
#[derive(Debug)]
struct Contact {
    node_id: NodeId,
    public_key: PublicKey,
    socket: SocketAddr,
    /// Record of the node, `None` if only its public key and socket are known.
    enr: Option<Enr<SecretKey>>,
}

impl Contact {
    /// Returns the contact for a record, `None` if it is not contactable.
    fn from_enr(ip_mode: IpMode, enr: Enr<SecretKey>) -> Option<Self> {
        let socket = ip_mode.get_contactable_addr(&enr)?;
        Some(Self { node_id: enr.node_id(), public_key: enr.public_key(), socket, enr: Some(enr) })
    }

    const fn key(&self) -> PeerKey {
        (self.node_id, self.socket)
    }
}

/// One of our requests.
#[derive(Debug)]
struct Request {
    contact: Contact,
    kind: RequestKind,
    /// Deadline of the request, `None` while it waits for a handshake.
    deadline: Option<Instant>,
    /// Whether the request was answered with a WHOAREYOU already.
    challenged: bool,
    /// Nonce of the last packet sent for the request. A WHOAREYOU to an earlier packet is stale:
    /// that packet was followed by our handshake, or resent on a session that crossed our
    /// handshake.
    nonce: Option<MessageNonce>,
}

impl Request {
    /// Records the nonce of a packet sent for request `id`, forgetting the previous one.
    fn track_nonce(
        &mut self,
        nonces: &mut HashMap<(SocketAddr, MessageNonce), RequestId>,
        id: RequestId,
        nonce: MessageNonce,
    ) {
        if let Some(previous) = self.nonce.replace(nonce) {
            nonces.remove(&(self.contact.socket, previous));
        }
        nonces.insert((self.contact.socket, nonce), id);
    }
}

/// What a request asks and who waits for the answer.
#[derive(Debug)]
enum RequestKind {
    Ping {
        callback: Option<oneshot::Sender<Result<Pong, RequestError>>>,
        /// Address of the node if it made us send the ping, by contacting us or by answering from
        /// its other socket. Such a ping counts against [`MAX_PROOF_PINGS`] and
        /// [`MAX_PROOF_PINGS_PER_SUBNET`].
        provoked_by: Option<IpAddr>,
        /// Whether the node contacted us before we sent the ping. A node the ping proves then
        /// enters the table as an incoming node, whatever session the ping ends up on.
        incoming: bool,
    },
    FindNode {
        distances: Distances,
        purpose: FindNodePurpose,
        /// Number of NODES messages received.
        responses: u8,
        /// Number of NODES messages expected, set by the first one.
        total: u8,
        /// Accepted records, at most [`QUERY_RESULTS`].
        records: Vec<Enr<SecretKey>>,
    },
    TalkReq {
        protocol: Vec<u8>,
        request: Vec<u8>,
        callback: oneshot::Sender<Result<Vec<u8>, RequestError>>,
    },
}

impl RequestKind {
    const fn find_node(distances: Distances, purpose: FindNodePurpose) -> Self {
        Self::FindNode { distances, purpose, responses: 0, total: 1, records: Vec::new() }
    }

    fn message(&self, request_id: RequestId, local_seq: u64) -> Message<'_> {
        match self {
            Self::Ping { .. } => Message::Ping { request_id, enr_seq: local_seq },
            Self::FindNode { distances, .. } => {
                Message::FindNode { request_id, distances: *distances }
            }
            Self::TalkReq { protocol, request, .. } => {
                Message::TalkReq { request_id, protocol, request }
            }
        }
    }
}

/// Why we sent a FINDNODE.
#[derive(Debug)]
enum FindNodePurpose {
    /// A query step.
    Query(QueryId),
    /// The node announced a newer record.
    Refresh,
    /// The caller asked for the node's record.
    RequestEnr(oneshot::Sender<Result<Enr<SecretKey>, RequestError>>),
}

/// Why a request was sent, which decides how the node that answers it is trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// A proof ping to a node that contacted us. A node it proves enters the table as an incoming
    /// node.
    Incoming,
    /// The application asked for the node's record. A proof ping that follows is sent whatever
    /// the caps, because nothing asks for that record again.
    RecordRequest,
    /// Any other request: a lookup step, a record refresh, a table ping, a proof ping to a node
    /// that did not contact us, or a ping or TALKREQ of the application.
    Own,
}

/// Returns the routing table key of a node id.
pub(crate) const fn kbucket_key(node_id: NodeId) -> Key<NodeId> {
    Key::new_raw(node_id, node_id.raw())
}

/// Returns the socket with an IPv4-mapped IPv6 address turned into IPv4.
pub(crate) const fn canonical(socket: SocketAddr) -> SocketAddr {
    SocketAddr::new(socket.ip().to_canonical(), socket.port())
}

/// Returns `true` if the node of `key` may be a table member at `ip`, the address the local node
/// contacts it at, without exceeding the subnet limits: fewer than
/// [`MAX_NODES_PER_SUBNET_BUCKET`] other members of its bucket and fewer than
/// [`MAX_NODES_PER_SUBNET_TABLE`] other members of the table share its subnet.
///
/// Subnets are those of [`subnet`]. Members count with the address the local node contacts
/// their record at, see [`IpMode::get_contactable_addr`], and are told apart by node id, so the
/// node's own entry, whatever its record, never counts against it. Addresses of the local network,
/// see [`is_local_network`], are not restricted.
///
/// Reads no clock and takes no lock: callers hold the table lock across the check and the
/// mutation it guards.
pub(crate) fn subnet_has_room(
    kbuckets: &KBucketsTable<NodeId, Enr<SecretKey>>,
    ip_mode: IpMode,
    key: &Key<NodeId>,
    ip: IpAddr,
) -> bool {
    if is_local_network(ip) {
        return true
    }
    let in_subnet = |node: &&Node<NodeId, Enr<SecretKey>>| {
        node.key != *key &&
            ip_mode
                .get_contactable_addr(&node.value)
                .is_some_and(|other| subnet(other.ip()) == subnet(ip))
    };
    kbuckets.get_bucket(key).is_none_or(|bucket| {
        bucket.iter().filter(in_subnet).take(MAX_NODES_PER_SUBNET_BUCKET).count() <
            MAX_NODES_PER_SUBNET_BUCKET
    }) && kbuckets
        .buckets_iter()
        .flat_map(KBucket::iter)
        .filter(in_subnet)
        .take(MAX_NODES_PER_SUBNET_TABLE)
        .count() <
        MAX_NODES_PER_SUBNET_TABLE
}

/// Returns `true` for an address of the local network, which the subnet limits do not restrict: a
/// loopback, private or link-local IPv4 address or a loopback, unique local or link-local IPv6
/// address. Only a node on the local network can use such an address, and local devnets put all
/// their nodes in one subnet.
const fn is_local_network(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// Returns the subnet of an address, its IPv4 /24 or IPv6 /48, as the address with the other bits
/// zeroed.
const fn subnet(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(ip) => {
            let host_bits = u32::BITS - 8 * IPV4_SUBNET_PREFIX_BYTES as u32;
            IpAddr::V4(Ipv4Addr::from_bits(ip.to_bits() >> host_bits << host_bits))
        }
        IpAddr::V6(ip) => {
            let host_bits = u128::BITS - 8 * IPV6_SUBNET_PREFIX_BYTES as u32;
            IpAddr::V6(Ipv6Addr::from_bits(ip.to_bits() >> host_bits << host_bits))
        }
    }
}

/// Returns the unexpired session for `key`, removing an expired one and updating the
/// `active_sessions` count.
fn live_peer<'a>(
    sessions: &'a mut LruMap<PeerKey, Peer>,
    active_sessions: &AtomicUsize,
    key: &PeerKey,
    now: Instant,
) -> Option<&'a mut Peer> {
    if sessions.peek(key).is_some_and(|peer| peer.expires <= now) {
        sessions.remove(key);
        active_sessions.store(sessions.len(), Ordering::Relaxed);
        return None
    }
    sessions.get(key)
}

/// Returns `true` if a NODES record is acceptable: not us, at a requested distance from the
/// responder, contactable unless it is the responder's own record, and not banned.
fn is_valid_record(
    local_id: &NodeId,
    ip_mode: IpMode,
    bans: &Bans,
    now: Instant,
    responder: &NodeId,
    distances: &Distances,
    record: &Enr<SecretKey>,
) -> bool {
    let node_id = record.node_id();
    if node_id == *local_id || bans.is_node_banned(&node_id, now) {
        return false
    }
    let distance = kbucket_key(node_id).log2_distance(&kbucket_key(*responder)).unwrap_or(0);
    if !distances.as_slice().iter().any(|&d| u64::from(d) == distance) {
        return false
    }
    distance == 0 || ip_mode.get_contactable_addr(record).is_some()
}

/// Returns a NODES message.
const fn nodes_message(
    request_id: RequestId,
    total: u8,
    records: &[Enr<SecretKey>],
) -> Message<'_> {
    Message::Nodes { request_id, total, records: Records::Decoded(Cow::Borrowed(records)) }
}

/// Sends a result to a waiting caller, if any is still waiting.
fn respond<T>(callback: Option<oneshot::Sender<T>>, result: T) {
    if let Some(callback) = callback &&
        callback.send(result).is_err()
    {
        trace!(target: "net::discv5", "request result dropped by caller");
    }
}
