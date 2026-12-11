//! External address discovery: PONG recipient votes and the incoming-session check after an
//! update of the local ENR.

use enr::NodeId;
use reth_concurrency::sync::time::Instant;
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    time::Duration,
};

/// How long a vote counts.
pub(crate) const VOTE_DURATION: Duration = Duration::from_secs(120);

/// Minimum number of votes for a socket to win.
pub(crate) const MIN_VOTES: usize = 10;

/// The runner-up must have fewer than `CLEAR_MAJORITY_PERCENT` percent of the winner's votes.
pub(crate) const CLEAR_MAJORITY_PERCENT: usize = 70;

/// Maximum number of voters tracked per address family.
pub(crate) const MAX_VOTES: usize = 1024;

/// Number of incoming sessions that confirm an updated socket is reachable.
pub(crate) const INCOMING_SESSIONS_REQUIRED: u8 = 2;

/// How long votes of an address family are ignored after its socket was found unreachable.
pub(crate) const NAT_RETRY: Duration = Duration::from_secs(6 * 60 * 60);

/// Votes on the external UDP socket of the local node, per address family.
#[derive(Debug)]
pub(crate) struct IpVotes {
    /// IPv4 votes.
    v4: FamilyVotes,
    /// IPv6 votes.
    v6: FamilyVotes,
    /// How long to wait for incoming sessions after an update, `None` to skip the check.
    auto_nat_listen_duration: Option<Duration>,
}

impl IpVotes {
    /// Creates an empty vote tally.
    pub(crate) fn new(auto_nat_listen_duration: Option<Duration>) -> Self {
        Self { v4: FamilyVotes::default(), v6: FamilyVotes::default(), auto_nat_listen_duration }
    }

    /// Records the vote of `voter` for `socket` and returns the winning socket of its family, if
    /// there is one.
    ///
    /// `trusted` votes come from nodes we contacted or that proved their endpoint. Other votes
    /// only count while the family lacks [`MIN_VOTES`] votes and `accept_untrusted` is set.
    pub(crate) fn insert(
        &mut self,
        now: Instant,
        voter: NodeId,
        socket: SocketAddr,
        trusted: bool,
        accept_untrusted: bool,
    ) -> Option<SocketAddr> {
        let family = self.family(socket.is_ipv4());
        if let NatState::Revoked { until } = family.nat {
            if now < until {
                return None
            }
            family.nat = NatState::Idle;
        }
        family.expire(now);
        if !trusted && !(accept_untrusted && family.votes.len() < MIN_VOTES) {
            return None
        }
        family.insert(now, voter, socket);
        family.winner()
    }

    /// Starts the reachability check after the local ENR socket of a family was updated.
    pub(crate) fn on_enr_updated(&mut self, now: Instant, ipv4: bool) {
        if let Some(duration) = self.auto_nat_listen_duration {
            self.family(ipv4).nat = NatState::Probing { deadline: now + duration, incoming: 0 };
        }
    }

    /// Counts an incoming session on a family.
    pub(crate) const fn on_incoming_session(&mut self, ipv4: bool) {
        let family = self.family(ipv4);
        if let NatState::Probing { incoming, .. } = &mut family.nat {
            *incoming += 1;
            if *incoming >= INCOMING_SESSIONS_REQUIRED {
                family.nat = NatState::Idle;
            }
        }
    }

    /// Returns the deadline of a running reachability check.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        [&self.v4, &self.v6]
            .into_iter()
            .filter_map(|family| match family.nat {
                NatState::Probing { deadline, .. } => Some(deadline),
                _ => None,
            })
            .min()
    }

    /// Ends reachability checks that are past their deadline. Returns, per family, whether its
    /// socket was found unreachable and must be removed from the local ENR: `(ipv4, ipv6)`.
    pub(crate) fn on_timeout(&mut self, now: Instant) -> (bool, bool) {
        (self.v4.revoke_if_due(now), self.v6.revoke_if_due(now))
    }

    const fn family(&mut self, ipv4: bool) -> &mut FamilyVotes {
        if ipv4 {
            &mut self.v4
        } else {
            &mut self.v6
        }
    }
}

/// Votes of one address family.
#[derive(Debug, Default)]
struct FamilyVotes {
    /// The current vote of each voter and when it was cast.
    votes: HashMap<NodeId, (SocketAddr, Instant)>,
    /// Votes in the order they were cast, to expire them. Entries of replaced votes are stale.
    order: VecDeque<(Instant, NodeId)>,
    /// Number of current votes per socket.
    tally: HashMap<SocketAddr, usize>,
    /// Reachability check of the advertised socket.
    nat: NatState,
}

impl FamilyVotes {
    fn insert(&mut self, now: Instant, voter: NodeId, socket: SocketAddr) {
        if !self.votes.contains_key(&voter) && self.votes.len() >= MAX_VOTES {
            return
        }
        if let Some((previous, _)) = self.votes.insert(voter, (socket, now)) {
            self.untally(previous);
        }
        *self.tally.entry(socket).or_default() += 1;
        self.order.push_back((now, voter));
        // Replaced votes leave stale entries behind, drop them before they pile up.
        if self.order.len() > 2 * MAX_VOTES {
            let votes = &self.votes;
            self.order.retain(|(cast, voter)| votes.get(voter).is_some_and(|(_, t)| t == cast));
        }
    }

    fn expire(&mut self, now: Instant) {
        while let Some(&(cast, voter)) = self.order.front() &&
            cast + VOTE_DURATION <= now
        {
            self.order.pop_front();
            if let Some(&(socket, current)) = self.votes.get(&voter) &&
                current == cast
            {
                self.votes.remove(&voter);
                self.untally(socket);
            }
        }
    }

    fn untally(&mut self, socket: SocketAddr) {
        if let Some(count) = self.tally.get_mut(&socket) {
            *count -= 1;
            if *count == 0 {
                self.tally.remove(&socket);
            }
        }
    }

    /// Returns the socket with at least [`MIN_VOTES`] votes and a clear majority.
    fn winner(&self) -> Option<SocketAddr> {
        let mut best = None;
        let mut runner_up = 0;
        for (&socket, &count) in &self.tally {
            match best {
                Some((_, best_count)) if count <= best_count => runner_up = runner_up.max(count),
                _ => {
                    runner_up = runner_up.max(best.map_or(0, |(_, c)| c));
                    best = Some((socket, count));
                }
            }
        }
        let (socket, count) = best?;
        (count >= MIN_VOTES && runner_up * 100 < count * CLEAR_MAJORITY_PERCENT).then_some(socket)
    }

    fn revoke_if_due(&mut self, now: Instant) -> bool {
        if let NatState::Probing { deadline, .. } = self.nat &&
            deadline <= now
        {
            self.nat = NatState::Revoked { until: now + NAT_RETRY };
            self.votes.clear();
            self.order.clear();
            self.tally.clear();
            return true
        }
        false
    }
}

/// Reachability of the socket advertised for an address family.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum NatState {
    /// No check running.
    #[default]
    Idle,
    /// The socket was updated by votes, waiting for incoming sessions.
    Probing {
        /// When the check fails.
        deadline: Instant,
        /// Incoming sessions seen so far.
        incoming: u8,
    },
    /// The socket was unreachable, votes are ignored until `until`.
    Revoked {
        /// End of the back-off.
        until: Instant,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(last: u8) -> SocketAddr {
        SocketAddr::from(([1, 2, 3, last], 30303))
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn winner_needs_minimum_and_clear_majority() {
        let now = Instant::now();
        let mut votes = IpVotes::new(None);
        for _ in 0..MIN_VOTES - 1 {
            assert_eq!(votes.insert(now, NodeId::random(), addr(1), true, false), None);
        }
        assert_eq!(votes.insert(now, NodeId::random(), addr(1), true, false), Some(addr(1)));

        // A runner-up with 7 votes against 10 blocks the majority, against 11 it does not.
        for _ in 0..6 {
            votes.insert(now, NodeId::random(), addr(2), true, false);
        }
        assert_eq!(votes.insert(now, NodeId::random(), addr(2), true, false), None);
        assert_eq!(votes.insert(now, NodeId::random(), addr(1), true, false), Some(addr(1)));
        let mut votes = IpVotes::new(None);
        for _ in 0..7 {
            votes.insert(now, NodeId::random(), addr(2), true, false);
        }
        for _ in 0..9 {
            votes.insert(now, NodeId::random(), addr(1), true, false);
        }
        assert_eq!(votes.insert(now, NodeId::random(), addr(1), true, false), None);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn votes_expire_and_voters_vote_once() {
        let now = Instant::now();
        let mut votes = IpVotes::new(None);
        let voter = NodeId::random();
        for _ in 0..MIN_VOTES {
            assert_eq!(votes.insert(now, voter, addr(1), true, false), None);
        }
        for _ in 0..MIN_VOTES - 1 {
            votes.insert(now, NodeId::random(), addr(1), true, false);
        }
        assert_eq!(votes.v4.votes.len(), MIN_VOTES);
        assert_eq!(votes.insert(now + VOTE_DURATION, NodeId::random(), addr(1), true, false), None);
        assert_eq!(votes.v4.votes.len(), 1);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn untrusted_votes_only_fill_the_minimum() {
        let now = Instant::now();
        let mut votes = IpVotes::new(None);
        assert_eq!(votes.insert(now, NodeId::random(), addr(1), false, false), None);
        assert!(votes.v4.votes.is_empty());
        for _ in 0..MIN_VOTES + 5 {
            votes.insert(now, NodeId::random(), addr(1), false, true);
        }
        assert_eq!(votes.v4.votes.len(), MIN_VOTES);
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn unreachable_update_is_revoked() {
        let now = Instant::now();
        let duration = Duration::from_secs(300);
        let mut votes = IpVotes::new(Some(duration));
        votes.on_enr_updated(now, true);
        votes.on_incoming_session(true);
        assert_eq!(votes.next_deadline(), Some(now + duration));
        assert_eq!(votes.on_timeout(now + duration), (true, false));
        assert_eq!(votes.next_deadline(), None);
        for _ in 0..MIN_VOTES {
            assert_eq!(votes.insert(now + duration, NodeId::random(), addr(1), true, false), None);
        }

        let mut votes = IpVotes::new(Some(duration));
        votes.on_enr_updated(now, false);
        votes.on_incoming_session(false);
        votes.on_incoming_session(false);
        assert_eq!(votes.on_timeout(now + duration), (false, false));
    }
}
