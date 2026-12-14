//! Possible errors when interacting with the network.

use crate::session::PendingSessionHandshakeError;
use reth_dns_discovery::resolver::NetError;
use reth_ecies::ECIESErrorImpl;
use reth_eth_wire::{
    errors::{EthHandshakeError, EthStreamError, P2PHandshakeError, P2PStreamError},
    DisconnectReason,
};
use reth_network_types::BackoffKind;
use std::{fmt, io, io::ErrorKind, net::SocketAddr};

/// Service kind.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum ServiceKind {
    /// Listener service.
    Listener(SocketAddr),
    /// Discovery service.
    Discovery(SocketAddr),
}

impl ServiceKind {
    /// Returns the appropriate flags for each variant.
    pub const fn flags(&self) -> &'static str {
        match self {
            Self::Listener(_) => "--port",
            Self::Discovery(_) => "--discovery.port",
        }
    }
}

impl fmt::Display for ServiceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Listener(addr) => write!(f, "{addr} (listener service)"),
            Self::Discovery(addr) => write!(f, "{addr} (discovery service)"),
        }
    }
}

/// All error variants for the network
#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    /// General IO error.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Error when an address is already in use.
    #[error("address {kind} is already in use (os error 98). Choose a different port using {}", kind.flags())]
    AddressAlreadyInUse {
        /// Service kind.
        kind: ServiceKind,
        /// IO error.
        error: io::Error,
    },
    /// IO error when creating the discovery service
    #[error("failed to launch discovery service on {0}: {1}")]
    Discovery(SocketAddr, io::Error),
    /// An error occurred with discovery v5 node.
    #[error("discv5 error, {0}")]
    Discv5Error(#[from] reth_discv5::Error),
    /// Error when setting up the DNS resolver failed
    ///
    /// See also [`DnsResolver`](reth_dns_discovery::DnsResolver::from_system_conf)
    #[error("failed to configure DNS resolver: {0}")]
    DnsResolver(#[from] NetError),
    /// The configured hello message cannot be used for sessions.
    #[error("invalid local hello message")]
    InvalidHello(#[from] P2PHandshakeError),
    /// Built-in `snap/2` is enabled together with other `RLPx` subprotocols.
    ///
    /// `snap/2` is only served on connections that share nothing but `eth` and `snap/2`, so a
    /// session that also shares another subprotocol would negotiate `snap/2` without serving it.
    #[error("built-in snap/2 cannot be combined with other RLPx subprotocols")]
    SnapWithSubprotocols,
}

impl NetworkError {
    /// Converts a `std::io::Error` to a more descriptive `NetworkError`.
    pub fn from_io_error(err: io::Error, kind: ServiceKind) -> Self {
        match err.kind() {
            ErrorKind::AddrInUse => Self::AddressAlreadyInUse { kind, error: err },
            _ => {
                if let ServiceKind::Discovery(address) = kind {
                    return Self::Discovery(address, err)
                }
                Self::Io(err)
            }
        }
    }
}

/// Abstraction over errors that can lead to a failed session
#[auto_impl::auto_impl(&)]
pub(crate) trait SessionError: fmt::Debug + fmt::Display {
    /// Returns true if the error indicates that the corresponding peer should be removed from peer
    /// discovery, for example if it's using a different genesis hash.
    fn merits_discovery_ban(&self) -> bool;

    /// Returns true if the error indicates that we'll never be able to establish a connection to
    /// that peer. For example, not matching capabilities or a mismatch in protocols.
    ///
    /// Note: This does not necessarily mean that either of the peers are in violation of the
    /// protocol but rather that they'll never be able to connect with each other. This check is
    /// a superset of [`Self::merits_discovery_ban`] which checks if the peer should not be part
    /// of the gossip network.
    fn is_fatal_protocol_error(&self) -> bool;

    /// Whether we should backoff.
    ///
    /// Returns the severity of the backoff that should be applied, or `None`, if no backoff should
    /// be applied.
    ///
    /// In case of `Some(BackoffKind)` will temporarily prevent additional
    /// connection attempts.
    fn should_backoff(&self) -> Option<BackoffKind>;
}

impl SessionError for EthStreamError {
    fn merits_discovery_ban(&self) -> bool {
        match self {
            Self::P2PStreamError(P2PStreamError::HandshakeError(
                P2PHandshakeError::HelloNotInHandshake |
                P2PHandshakeError::NonHelloMessageInHandshake,
            )) => true,
            Self::EthHandshakeError(err) => {
                #[expect(clippy::match_same_arms)]
                match err {
                    EthHandshakeError::NoResponse => {
                        // this happens when the conn simply stalled
                        false
                    }
                    EthHandshakeError::InvalidFork(_) => {
                        // this can occur when the remote or our node is running an outdated client,
                        // we shouldn't treat this as fatal, because the node can come back online
                        // with an updated version any time
                        false
                    }
                    _ => true,
                }
            }
            _ => false,
        }
    }

    fn is_fatal_protocol_error(&self) -> bool {
        match self {
            Self::P2PStreamError(err) => {
                matches!(
                    err,
                    P2PStreamError::HandshakeError(
                        P2PHandshakeError::NoSharedCapabilities |
                            P2PHandshakeError::HelloNotInHandshake |
                            P2PHandshakeError::NonHelloMessageInHandshake |
                            P2PHandshakeError::Disconnected(
                                DisconnectReason::UselessPeer |
                                    DisconnectReason::IncompatibleP2PProtocolVersion |
                                    DisconnectReason::ProtocolBreach
                            )
                    ) | P2PStreamError::UnknownReservedMessageId(_) |
                        P2PStreamError::UnknownSubprotocolMessageId(_) |
                        P2PStreamError::EmptyProtocolMessage |
                        P2PStreamError::ParseSharedCapability(_) |
                        P2PStreamError::CapabilityNotShared |
                        // `UselessPeer` is not fatal here: peer rotation sends it to healthy
                        // peers on established sessions.
                        P2PStreamError::Disconnected(
                            DisconnectReason::IncompatibleP2PProtocolVersion |
                                DisconnectReason::ProtocolBreach
                        ) |
                        P2PStreamError::MismatchedProtocolVersion { .. }
                )
            }
            Self::EthHandshakeError(err) => {
                #[expect(clippy::match_same_arms)]
                match err {
                    EthHandshakeError::NoResponse => {
                        // this happens when the conn simply stalled
                        false
                    }
                    EthHandshakeError::InvalidFork(_) => {
                        // this can occur when the remote or our node is running an outdated client,
                        // we shouldn't treat this as fatal, because the node can come back online
                        // with an updated version any time
                        false
                    }
                    _ => true,
                }
            }
            _ => false,
        }
    }

    fn should_backoff(&self) -> Option<BackoffKind> {
        if let Some(err) = self.as_io() {
            return err.should_backoff()
        }

        if let Some(err) = self.as_disconnected() {
            return match err {
                DisconnectReason::TooManyPeers |
                DisconnectReason::UselessPeer |
                DisconnectReason::AlreadyConnected |
                DisconnectReason::PingTimeout |
                DisconnectReason::DisconnectRequested |
                DisconnectReason::TcpSubsystemError => Some(BackoffKind::Low),

                DisconnectReason::ProtocolBreach |
                DisconnectReason::IncompatibleP2PProtocolVersion |
                DisconnectReason::NullNodeIdentity |
                DisconnectReason::ClientQuitting |
                DisconnectReason::UnexpectedHandshakeIdentity |
                DisconnectReason::ConnectedToSelf |
                DisconnectReason::SubprotocolSpecific => {
                    // These are considered fatal, and are handled by the
                    // [`SessionError::is_fatal_protocol_error`]
                    Some(BackoffKind::High)
                }
            }
        }

        // This only checks for a subset of error variants, the counterpart of
        // [`SessionError::is_fatal_protocol_error`]
        match self {
            // timeouts
            Self::EthHandshakeError(EthHandshakeError::NoResponse) |
            Self::P2PStreamError(
                P2PStreamError::HandshakeError(P2PHandshakeError::NoResponse) |
                P2PStreamError::PingTimeout,
            ) => Some(BackoffKind::Low),
            // malformed or abusive messages
            Self::P2PStreamError(
                P2PStreamError::Rlp(_) |
                P2PStreamError::UnknownReservedMessageId(_) |
                P2PStreamError::UnknownSubprotocolMessageId(_) |
                P2PStreamError::UnknownDisconnectReason(_) |
                P2PStreamError::MessageTooBig { .. } |
                P2PStreamError::SubprotocolMessageTooBig { .. } |
                P2PStreamError::EmptyProtocolMessage |
                P2PStreamError::InvalidPingPongPayload(_) |
                P2PStreamError::TooManyPings |
                P2PStreamError::PingerError(_) |
                P2PStreamError::Snap(_),
            ) => Some(BackoffKind::Medium),
            Self::P2PStreamError(P2PStreamError::SubprotocolInboundBufferFull { .. }) => {
                Some(BackoffKind::Low)
            }
            Self::EthHandshakeError(EthHandshakeError::InvalidFork(_)) => {
                // the remote can come back online after updating client version, so we can back off
                // for a bit
                Some(BackoffKind::Medium)
            }
            _ => None,
        }
    }
}

impl SessionError for PendingSessionHandshakeError {
    fn merits_discovery_ban(&self) -> bool {
        match self {
            Self::Eth(eth) => eth.merits_discovery_ban(),
            Self::Ecies(err) => matches!(
                err.inner(),
                ECIESErrorImpl::TagCheckDecryptFailed |
                    ECIESErrorImpl::TagCheckHeaderFailed |
                    ECIESErrorImpl::TagCheckBodyFailed |
                    ECIESErrorImpl::InvalidAuthData |
                    ECIESErrorImpl::InvalidAckData |
                    ECIESErrorImpl::InvalidHeader |
                    ECIESErrorImpl::Secp256k1(_) |
                    ECIESErrorImpl::InvalidHandshake { .. }
            ),
            // A peer that announces someone else's node id is broken or hostile, and its discovery
            // record cannot be trusted to point at a usable peer.
            Self::UnexpectedHandshakeIdentity(_) => true,
            Self::Timeout | Self::UnsupportedExtraCapability => false,
        }
    }

    fn is_fatal_protocol_error(&self) -> bool {
        match self {
            // During session setup, `UselessPeer` means the remote has no use for us at all.
            Self::Eth(eth) => {
                eth.is_fatal_protocol_error() ||
                    eth.as_disconnected() == Some(DisconnectReason::UselessPeer)
            }
            Self::Ecies(err) => matches!(
                err.inner(),
                ECIESErrorImpl::TagCheckDecryptFailed |
                    ECIESErrorImpl::TagCheckHeaderFailed |
                    ECIESErrorImpl::TagCheckBodyFailed |
                    ECIESErrorImpl::InvalidAuthData |
                    ECIESErrorImpl::InvalidAckData |
                    ECIESErrorImpl::InvalidHeader |
                    ECIESErrorImpl::Secp256k1(_) |
                    ECIESErrorImpl::InvalidHandshake { .. }
            ),
            Self::Timeout => false,
            Self::UnsupportedExtraCapability | Self::UnexpectedHandshakeIdentity(_) => true,
        }
    }

    fn should_backoff(&self) -> Option<BackoffKind> {
        match self {
            Self::Eth(eth) => eth.should_backoff(),
            Self::Ecies(_) => Some(BackoffKind::Low),
            Self::Timeout => Some(BackoffKind::Medium),
            Self::UnsupportedExtraCapability | Self::UnexpectedHandshakeIdentity(_) => {
                Some(BackoffKind::High)
            }
        }
    }
}

impl SessionError for io::Error {
    fn merits_discovery_ban(&self) -> bool {
        false
    }

    fn is_fatal_protocol_error(&self) -> bool {
        false
    }

    fn should_backoff(&self) -> Option<BackoffKind> {
        match self.kind() {
            // these usually happen when the remote instantly drops the connection, for example
            // if the previous connection isn't properly cleaned up yet and the peer is temp.
            // banned.
            ErrorKind::ConnectionReset | ErrorKind::BrokenPipe => Some(BackoffKind::Low),
            ErrorKind::ConnectionRefused => {
                // peer is unreachable, e.g. port not open or down
                Some(BackoffKind::High)
            }
            _ => Some(BackoffKind::Medium),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn test_is_fatal_disconnect() {
        let err = PendingSessionHandshakeError::Eth(EthStreamError::P2PStreamError(
            P2PStreamError::HandshakeError(P2PHandshakeError::Disconnected(
                DisconnectReason::UselessPeer,
            )),
        ));

        assert!(err.is_fatal_protocol_error());

        // Peer rotation sends `UselessPeer` on established sessions.
        let err = EthStreamError::P2PStreamError(P2PStreamError::Disconnected(
            DisconnectReason::UselessPeer,
        ));
        assert!(!err.is_fatal_protocol_error());
        assert!(PendingSessionHandshakeError::Eth(err).is_fatal_protocol_error());
    }

    #[test]
    fn ecies_unreadable_stream_is_not_banned() {
        let err = PendingSessionHandshakeError::Ecies(ECIESErrorImpl::UnreadableStream.into());

        assert!(!err.is_fatal_protocol_error());
        assert!(!err.merits_discovery_ban());
    }

    #[test]
    fn test_should_backoff() {
        let err = EthStreamError::P2PStreamError(P2PStreamError::HandshakeError(
            P2PHandshakeError::Disconnected(DisconnectReason::TooManyPeers),
        ));

        assert_eq!(err.as_disconnected(), Some(DisconnectReason::TooManyPeers));
        assert_eq!(err.should_backoff(), Some(BackoffKind::Low));

        let err = EthStreamError::P2PStreamError(P2PStreamError::Disconnected(
            DisconnectReason::UselessPeer,
        ));
        assert_eq!(err.should_backoff(), Some(BackoffKind::Low));

        let err = EthStreamError::P2PStreamError(P2PStreamError::HandshakeError(
            P2PHandshakeError::NoResponse,
        ));
        assert_eq!(err.should_backoff(), Some(BackoffKind::Low));

        let err = EthStreamError::P2PStreamError(P2PStreamError::InvalidPingPongPayload(0x02));
        assert_eq!(err.should_backoff(), Some(BackoffKind::Medium));

        let err = EthStreamError::P2PStreamError(P2PStreamError::TooManyPings);
        assert!(err.is_protocol_breach());
        assert_eq!(err.should_backoff(), Some(BackoffKind::Medium));
    }

    #[test]
    fn subprotocol_ingress_errors_have_distinct_reputation_outcomes() {
        let capability = reth_eth_wire::Capability::new_static("test", 1);
        let unknown =
            EthStreamError::P2PStreamError(P2PStreamError::UnknownSubprotocolMessageId(0xff));
        assert!(unknown.is_protocol_breach());
        assert!(unknown.is_fatal_protocol_error());

        let oversized = EthStreamError::P2PStreamError(P2PStreamError::SubprotocolMessageTooBig {
            capability: capability.clone(),
            message_size: 5,
            max_size: 4,
        });
        assert!(!oversized.is_protocol_breach());
        assert!(!oversized.is_fatal_protocol_error());
        assert_eq!(oversized.should_backoff(), Some(BackoffKind::Medium));

        let oversized_eth =
            EthStreamError::P2PStreamError(P2PStreamError::SubprotocolMessageTooBig {
                capability: reth_eth_wire::Capability::eth_68(),
                message_size: 5,
                max_size: 4,
            });
        assert!(oversized_eth.is_protocol_breach());

        let full = EthStreamError::P2PStreamError(P2PStreamError::SubprotocolInboundBufferFull {
            capability,
        });
        assert!(!full.is_protocol_breach());
        assert!(!full.is_fatal_protocol_error());
        assert_eq!(full.should_backoff(), Some(BackoffKind::Low));
    }

    #[test]
    fn test_address_in_use_message() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 1234));
        let kinds = [ServiceKind::Discovery(addr), ServiceKind::Listener(addr)];

        for kind in &kinds {
            let err = NetworkError::AddressAlreadyInUse {
                kind: *kind,
                error: io::Error::from(ErrorKind::AddrInUse),
            };

            assert!(err.to_string().contains(kind.flags()));
        }
    }
}
