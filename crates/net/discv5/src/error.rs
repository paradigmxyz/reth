//! Errors of the discv5 node and its requests.

use reth_net_kbucket::FailureReason;
use std::io;

/// Errors of the [`Discv5`](crate::Discv5) node.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// The node record has no UDP socket the local node can send to.
    #[error("node record has no contactable UDP socket")]
    NotContactable,
    /// The node or its IP address is banned.
    #[error("node is banned")]
    Banned,
    /// The routing table refused the node.
    #[error("failed adding node to the routing table, {0:?}")]
    AddNodeFailed(FailureReason),
    /// The subnet of the node's address holds as many routing table nodes as allowed.
    #[error("subnet of the node is full in the routing table")]
    SubnetLimit,
    /// No key used to identify rlpx network is configured.
    #[error("network stack identifier is not configured")]
    NetworkStackIdNotConfigured,
    /// Missing key used to identify rlpx network.
    #[error("fork missing on enr, key {0:?} and key 'eth' missing")]
    ForkMissing(&'static [u8]),
    /// Failed to decode [`ForkId`](reth_ethereum_forks::ForkId) rlp value.
    #[error("failed to decode fork id, 'eth': {0:?}")]
    ForkIdDecodeError(#[from] alloy_rlp::Error),
    /// Binding or configuring a discovery socket failed.
    #[error("discovery socket error, {0}")]
    Io(#[from] io::Error),
    /// The listen config contains no socket.
    #[error("listen config contains no socket")]
    NoListenSocket,
    /// Building or updating the local node record failed.
    #[error("local enr update failed, {0}")]
    Enr(#[from] enr::Error),
    /// A request to a remote node failed.
    #[error(transparent)]
    Request(#[from] RequestError),
}

/// Why a request to a remote node failed.
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    /// The node did not answer before the request timed out.
    #[error("request timed out")]
    Timeout,
    /// The node or its IP address is banned.
    #[error("node is banned")]
    Banned,
    /// The node record has no UDP socket the local node can send to.
    #[error("node record has no contactable UDP socket")]
    NotContactable,
    /// The request is addressed to the local node.
    #[error("request to the local node")]
    SelfRequest,
    /// Too many requests or queries are in flight.
    #[error("too many requests in flight")]
    TooManyRequests,
    /// The message does not fit a packet.
    #[error("request does not fit a packet")]
    MessageTooLarge,
    /// The node answered with a record of another node.
    #[error("response does not contain the record of the requested node")]
    InvalidResponse,
    /// The service has shut down.
    #[error("discv5 service stopped")]
    ServiceStopped,
}
