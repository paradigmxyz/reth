//! Iterative Kademlia lookup of the nodes closest to a target.

use super::{kbucket_key, QUERY_PARALLELISM, QUERY_RESULTS};
use crate::{error::RequestError, wire::Distances};
use enr::{Enr, NodeId};
use reth_net_kbucket::{Distance, Key};
use secp256k1::SecretKey;
use tokio::sync::oneshot;
use tracing::trace;

/// Maximum number of candidates a query tracks. Farther candidates are dropped, unless they are
/// being asked. It is several times the number of candidates a query asks, so the free slots
/// always find one.
pub(crate) const MAX_QUERY_PEERS: usize = 256;

/// Number of distances asked from each peer, around its distance to the target.
const QUERY_DISTANCES: usize = 3;

/// Largest log2 distance between two node ids.
const MAX_LOG2_DISTANCE: u64 = 256;

/// Identifies a query of the service.
pub(crate) type QueryId = u64;

/// A lookup of the nodes closest to a target.
///
/// Candidates are kept sorted by distance to the target. The query asks up to
/// [`QUERY_PARALLELISM`] candidates at a time, closest first. While a candidate closer than the
/// [`QUERY_RESULTS`]-th answer is still unanswered, it keeps asking farther candidates with the
/// free slots. It finishes once the [`QUERY_RESULTS`] closest candidates that did not fail have
/// all answered, or no candidate is left to ask. Requests still in flight then complete on their
/// own: their answers no longer reach the query, but the sessions they establish are reported.
#[derive(Debug)]
pub(crate) struct Query {
    /// The lookup target.
    target: Key<NodeId>,
    /// Candidates by increasing distance to the target, at most [`MAX_QUERY_PEERS`] unless more
    /// are being asked.
    peers: Vec<QueryPeer>,
    /// Receives the result.
    callback: oneshot::Sender<Result<Vec<Enr<SecretKey>>, RequestError>>,
}

impl Query {
    /// Creates a query seeded with `seeds`.
    pub(crate) fn new(
        target: NodeId,
        seeds: impl IntoIterator<Item = Enr<SecretKey>>,
        callback: oneshot::Sender<Result<Vec<Enr<SecretKey>>, RequestError>>,
    ) -> Self {
        let mut query = Self { target: kbucket_key(target), peers: Vec::new(), callback };
        query.add_peers(seeds);
        query
    }

    /// Returns the distances to ask `node_id` for: its log2 distance to the target first, then
    /// the neighbouring distances, alternating above and below.
    pub(crate) fn distances(&self, node_id: NodeId) -> Distances {
        let Some(distance) = kbucket_key(node_id).log2_distance(&self.target) else {
            // The peer is the target: its closest nodes are at the smallest distances.
            return distances_from(1..=QUERY_DISTANCES as u64)
        };
        let mut out = [distance; QUERY_DISTANCES];
        let mut len = 1;
        let mut step = 1;
        while len < QUERY_DISTANCES && step < MAX_LOG2_DISTANCE {
            for candidate in [distance.checked_add(step), distance.checked_sub(step)] {
                if let Some(candidate) = candidate.filter(|d| (1..=MAX_LOG2_DISTANCE).contains(d)) &&
                    len < QUERY_DISTANCES
                {
                    out[len] = candidate;
                    len += 1;
                }
            }
            step += 1;
        }
        distances_from(out.into_iter().take(len))
    }

    /// Records the answer of `node_id` and adds the returned records as candidates.
    pub(crate) fn on_success(&mut self, node_id: NodeId, records: &[Enr<SecretKey>]) {
        self.set_state(node_id, PeerState::Succeeded);
        self.add_peers(records.iter().cloned());
    }

    /// Records that `node_id` did not answer.
    pub(crate) fn on_failure(&mut self, node_id: NodeId) {
        self.set_state(node_id, PeerState::Failed);
    }

    /// Advances the query: returns the candidates to ask now, or `None` if the query is finished.
    pub(crate) fn poll(&mut self) -> Option<Vec<Enr<SecretKey>>> {
        let mut in_flight =
            self.peers.iter().filter(|peer| peer.state == PeerState::Waiting).count();
        let mut succeeded = 0;
        let mut pending = false;
        let mut contact = Vec::new();
        for peer in &mut self.peers {
            match peer.state {
                PeerState::Succeeded => {
                    succeeded += 1;
                    if succeeded == QUERY_RESULTS && !pending {
                        break
                    }
                }
                PeerState::Failed => {}
                PeerState::Waiting => pending = true,
                PeerState::NotContacted => {
                    pending = true;
                    if in_flight < QUERY_PARALLELISM {
                        peer.state = PeerState::Waiting;
                        in_flight += 1;
                        contact.push(peer.enr.clone());
                    }
                }
            }
        }
        pending.then_some(contact)
    }

    /// Sends the records of the closest candidates that answered to the caller.
    pub(crate) fn finish(self) {
        let result = self
            .peers
            .into_iter()
            .filter(|peer| peer.state == PeerState::Succeeded)
            .take(QUERY_RESULTS)
            .map(|peer| peer.enr)
            .collect();
        // The caller may have stopped waiting.
        if self.callback.send(Ok(result)).is_err() {
            trace!(target: "net::discv5", "query result dropped by caller");
        }
    }

    /// Inserts new candidates in distance order, keeping the closest [`MAX_QUERY_PEERS`] and the
    /// candidates being asked.
    fn add_peers(&mut self, records: impl IntoIterator<Item = Enr<SecretKey>>) {
        for enr in records {
            let distance = kbucket_key(enr.node_id()).distance(&self.target);
            if let Err(pos) = self.peers.binary_search_by(|peer| peer.distance.cmp(&distance)) &&
                pos < MAX_QUERY_PEERS
            {
                self.peers.insert(pos, QueryPeer { distance, enr, state: PeerState::NotContacted });
                // A candidate that is being asked stays, so that its request keeps counting
                // against the parallelism: the farthest other candidate makes room.
                if self.peers.len() > MAX_QUERY_PEERS &&
                    let Some(farthest) =
                        self.peers.iter().rposition(|peer| peer.state != PeerState::Waiting)
                {
                    self.peers.remove(farthest);
                }
            }
        }
    }

    fn set_state(&mut self, node_id: NodeId, state: PeerState) {
        let distance = kbucket_key(node_id).distance(&self.target);
        if let Ok(pos) = self.peers.binary_search_by(|peer| peer.distance.cmp(&distance)) &&
            let Some(peer) = self.peers.get_mut(pos) &&
            peer.state == PeerState::Waiting
        {
            peer.state = state;
        }
    }
}

/// A candidate of a query.
#[derive(Debug)]
struct QueryPeer {
    /// Distance of the candidate to the target, which identifies it within the query.
    distance: Distance,
    /// The candidate's record.
    enr: Enr<SecretKey>,
    /// Progress of asking the candidate.
    state: PeerState,
}

/// Progress of asking a query candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerState {
    /// Not asked yet.
    NotContacted,
    /// Asked, no answer yet.
    Waiting,
    /// Answered.
    Succeeded,
    /// Did not answer or could not be asked.
    Failed,
}

/// Builds FINDNODE distances from values that are known to be in `1..=256`.
fn distances_from(distances: impl IntoIterator<Item = u64>) -> Distances {
    // Every value is a valid distance, so `Distances::new` cannot fail.
    Distances::new(distances.into_iter().filter_map(|d| u16::try_from(d).ok())).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::sync::oneshot::error::TryRecvError;

    fn id_at_distance(target: NodeId, distance: u64) -> NodeId {
        let mut raw = target.raw();
        let bit = 256 - distance as usize;
        raw[bit / 8] ^= 0x80 >> (bit % 8);
        NodeId::new(&raw)
    }

    /// Returns a query seeded with `count` random candidates, and the candidates closest first.
    fn query_with_candidates(
        count: usize,
        callback: oneshot::Sender<Result<Vec<Enr<SecretKey>>, RequestError>>,
    ) -> (Query, Vec<Enr<SecretKey>>) {
        let seeds = (0..count).map(|_| {
            let key = SecretKey::new(&mut rand::rng());
            Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30303).build(&key).unwrap()
        });
        let query = Query::new(NodeId::random(), seeds, callback);
        let candidates = query.peers.iter().map(|peer| peer.enr.clone()).collect();
        (query, candidates)
    }

    #[test]
    fn first_poll_asks_parallelism_candidates() {
        let (tx, _rx) = oneshot::channel();
        let (mut query, candidates) = query_with_candidates(20, tx);
        assert_eq!(query.poll().unwrap(), candidates[..QUERY_PARALLELISM]);
        assert_eq!(query.poll().unwrap(), []);
    }

    #[test]
    fn unanswered_closer_candidate_keeps_query_asking_farther_ones() {
        let (tx, mut rx) = oneshot::channel();
        let (mut query, candidates) = query_with_candidates(40, tx);
        assert_eq!(query.poll().unwrap(), candidates[..16]);
        for enr in &candidates[1..16] {
            query.on_success(enr.node_id(), &[]);
        }
        assert_eq!(query.poll().unwrap(), candidates[16..31]);
        // 16 candidates answered, but the closest one has not: the free slot goes to the next.
        query.on_success(candidates[16].node_id(), &[]);
        assert_eq!(query.poll().unwrap(), candidates[31..32]);
        // Once it answers, the 16 closest candidates are complete although farther ones wait.
        query.on_success(candidates[0].node_id(), &[]);
        assert_eq!(query.poll(), None);
        assert_eq!(query.peers[17].state, PeerState::Waiting);
        query.finish();
        assert_eq!(rx.try_recv().unwrap().unwrap(), candidates[..16]);
    }

    #[test]
    fn failed_candidates_free_their_slot_and_are_not_results() {
        let (tx, mut rx) = oneshot::channel();
        let (mut query, candidates) = query_with_candidates(20, tx);
        assert_eq!(query.poll().unwrap(), candidates[..16]);
        for enr in &candidates[..4] {
            query.on_failure(enr.node_id());
        }
        assert_eq!(query.poll().unwrap(), candidates[16..20]);
        for enr in &candidates[4..19] {
            query.on_success(enr.node_id(), &[]);
        }
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        assert_eq!(query.poll().unwrap(), []);
        query.on_success(candidates[19].node_id(), &[]);
        assert_eq!(query.poll(), None);
        query.finish();
        assert_eq!(rx.try_recv().unwrap().unwrap(), candidates[4..20]);
    }

    #[test]
    fn farthest_candidates_are_dropped_beyond_the_cap() {
        let (tx, _rx) = oneshot::channel();
        let (mut query, mut expected) = query_with_candidates(MAX_QUERY_PEERS, tx);
        let (tx, _rx) = oneshot::channel();
        let (_, extra) = query_with_candidates(8, tx);
        query.add_peers(extra.iter().cloned());
        expected.extend(extra);
        expected.sort_by_key(|enr| kbucket_key(enr.node_id()).distance(&query.target));
        expected.truncate(MAX_QUERY_PEERS);
        let kept = query.peers.iter().map(|peer| peer.enr.clone()).collect::<Vec<_>>();
        assert_eq!(kept, expected);
    }

    #[test]
    fn asked_candidates_stay_when_closer_ones_fill_the_query() {
        let target = NodeId::random();
        let mut candidates = (0..2 * MAX_QUERY_PEERS)
            .map(|_| {
                let key = SecretKey::new(&mut rand::rng());
                Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30303).build(&key).unwrap()
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|enr| kbucket_key(enr.node_id()).distance(&kbucket_key(target)));
        let (closer, farther) = candidates.split_at(MAX_QUERY_PEERS);
        let (tx, _rx) = oneshot::channel();
        let mut query = Query::new(target, farther.iter().cloned(), tx);
        assert_eq!(query.poll().unwrap(), farther[..QUERY_PARALLELISM]);

        // The closer candidates push every unasked one out and fill the query.
        query.on_success(farther[0].node_id(), closer);
        assert_eq!(query.peers.len(), MAX_QUERY_PEERS);
        let waiting = query
            .peers
            .iter()
            .filter(|peer| peer.state == PeerState::Waiting)
            .map(|peer| peer.enr.clone())
            .collect::<Vec<_>>();
        assert_eq!(waiting, farther[1..QUERY_PARALLELISM]);
        // The 15 requests in flight still count, one slot is free.
        assert_eq!(query.poll().unwrap(), closer[..1]);
    }

    #[test]
    fn distances_around_target_distance() {
        let target = NodeId::random();
        let (tx, _rx) = oneshot::channel();
        let query = Query::new(target, [], tx);
        assert_eq!(query.distances(id_at_distance(target, 200)).as_slice(), &[200, 201, 199]);
        assert_eq!(query.distances(id_at_distance(target, 256)).as_slice(), &[256, 255, 254]);
        assert_eq!(query.distances(id_at_distance(target, 1)).as_slice(), &[1, 2, 3]);
        assert_eq!(query.distances(target).as_slice(), &[1, 2, 3]);
    }
}
