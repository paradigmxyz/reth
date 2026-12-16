//! Error handling for (`EthStream`)[`crate::EthStream`]

use crate::{
    errors::P2PStreamError, message::MessageError, version::ParseVersionError, DisconnectReason,
};
use alloy_chains::Chain;
use alloy_primitives::B256;
use reth_eth_wire_types::{snap::SnapProtocolError, EthMessageID, EthVersion};
use reth_ethereum_forks::ValidationError;
use reth_primitives_traits::{GotExpected, GotExpectedBoxed};
use std::io;

/// Errors when sending/receiving messages
#[derive(thiserror::Error, Debug)]
pub enum EthStreamError {
    #[error(transparent)]
    /// Error of the underlying P2P connection.
    P2PStreamError(#[from] P2PStreamError),
    #[error(transparent)]
    /// Failed to parse peer's version.
    ParseVersionError(#[from] ParseVersionError),
    #[error(transparent)]
    /// Failed Ethereum handshake.
    EthHandshakeError(#[from] EthHandshakeError),
    /// Thrown when decoding a message failed.
    #[error(transparent)]
    InvalidMessage(#[from] MessageError),
    /// Thrown when decoding an inbound `snap` protocol message failed.
    #[error(transparent)]
    InvalidSnapMessage(#[from] SnapProtocolError),
    #[error("message size ({0}) exceeds max length (10MB)")]
    /// Received a message whose size exceeds the standard limit.
    MessageTooBig(usize),
    #[error(
        "TransactionHashes invalid len of fields: hashes_len={hashes_len} types_len={types_len} sizes_len={sizes_len}"
    )]
    /// Received malformed transaction hashes message with discrepancies in field lengths.
    TransactionHashesInvalidLenOfFields {
        /// The number of transaction hashes.
        hashes_len: usize,
        /// The number of transaction types.
        types_len: usize,
        /// The number of transaction sizes.
        sizes_len: usize,
    },
    /// Error when data is not received from peer for a prolonged period.
    #[error("never received data from remote peer")]
    StreamTimeout,
    /// Error triggered when an unknown or unsupported Ethereum message ID is received.
    #[error("Received unknown ETH message ID: 0x{message_id:X}")]
    UnsupportedMessage {
        /// The identifier of the unknown Ethereum message.
        message_id: u8,
    },
    /// Received a response that answers no request sent on this stream.
    ///
    /// The response is rejected before its items are decoded.
    #[error("received unsolicited {message_id:?} response with request id {request_id}")]
    UnsolicitedResponse {
        /// The message id of the response.
        message_id: EthMessageID,
        /// The request id the response carried.
        request_id: u64,
    },
    /// Received a response with more items than its request asked for.
    ///
    /// The response is rejected before its items are decoded.
    #[error(
        "{message_id:?} response with request id {request_id} exceeds the {max_items} requested items"
    )]
    ResponseExceedsRequest {
        /// The message id of the response.
        message_id: EthMessageID,
        /// The request id the response carried.
        request_id: u64,
        /// The number of items the request asked for.
        max_items: usize,
    },
    /// Received a response whose nested items exceed the decode memory budget.
    #[error(
        "{message_id:?} response with request id {request_id} exceeds the decode memory budget"
    )]
    ResponseExceedsMemoryBudget {
        /// The message id of the response.
        message_id: EthMessageID,
        /// The request id the response carried.
        request_id: u64,
    },
    /// Received a `NewBlock` announcement whose transactions exceed the decode memory budget.
    #[error("NewBlock announcement exceeds the decode memory budget")]
    NewBlockExceedsMemoryBudget,
    /// Received a `Transactions` broadcast with more transactions than accepted in one message.
    #[error("Transactions broadcast exceeds the transaction count limit")]
    TransactionsExceedCountLimit,
}

// === impl EthStreamError ===

impl EthStreamError {
    /// Returns the [`DisconnectReason`] if the error is a disconnect message
    pub const fn as_disconnected(&self) -> Option<DisconnectReason> {
        if let Self::P2PStreamError(err) = self {
            err.as_disconnected()
        } else {
            None
        }
    }

    /// Returns whether this error indicates a protocol breach on the receive side.
    ///
    /// These are errors caused by the remote peer sending invalid or malformed data
    /// that warrant disconnecting with [`DisconnectReason::ProtocolBreach`].
    pub fn is_protocol_breach(&self) -> bool {
        // Only the eth limit is set by the protocol, other subprotocol limits are local policy.
        if let Self::P2PStreamError(P2PStreamError::SubprotocolMessageTooBig {
            capability, ..
        }) = self
        {
            return capability.is_eth()
        }
        matches!(
            self,
            Self::InvalidMessage(_) |
                Self::InvalidSnapMessage(_) |
                Self::MessageTooBig(_) |
                Self::TransactionHashesInvalidLenOfFields { .. } |
                Self::UnsupportedMessage { .. } |
                Self::UnsolicitedResponse { .. } |
                Self::ResponseExceedsRequest { .. } |
                Self::ResponseExceedsMemoryBudget { .. } |
                Self::NewBlockExceedsMemoryBudget |
                Self::TransactionsExceedCountLimit |
                Self::P2PStreamError(
                    P2PStreamError::Rlp(_) |
                        P2PStreamError::Snap(_) |
                        P2PStreamError::MessageTooBig { .. } |
                        P2PStreamError::UnknownReservedMessageId(_) |
                        P2PStreamError::UnknownSubprotocolMessageId(_) |
                        P2PStreamError::EmptyProtocolMessage |
                        P2PStreamError::InvalidPingPongPayload(_) |
                        P2PStreamError::TooManyPings |
                        P2PStreamError::UnknownDisconnectReason(_)
                )
        )
    }

    /// Returns the [`io::Error`] if it was caused by IO
    pub const fn as_io(&self) -> Option<&io::Error> {
        if let Self::P2PStreamError(P2PStreamError::Io(io)) = self {
            return Some(io)
        }
        None
    }
}

impl From<io::Error> for EthStreamError {
    fn from(err: io::Error) -> Self {
        P2PStreamError::from(err).into()
    }
}

/// Error  that can occur during the `eth` sub-protocol handshake.
#[derive(thiserror::Error, Debug)]
pub enum EthHandshakeError {
    /// Status message received or sent outside of the handshake process.
    #[error("status message can only be recv/sent in handshake")]
    StatusNotInHandshake,
    /// Receiving a non-status message during the handshake phase.
    #[error("received non-status message when trying to handshake")]
    NonStatusMessageInHandshake,
    #[error("no response received when sending out handshake")]
    /// No response received during the handshake process.
    NoResponse,
    #[error(transparent)]
    /// Invalid fork data.
    InvalidFork(#[from] ValidationError),
    #[error("mismatched genesis in status message: {0}")]
    /// Mismatch in the genesis block during status exchange.
    MismatchedGenesis(GotExpectedBoxed<B256>),
    #[error("mismatched protocol version in status message: {0}")]
    /// Mismatched protocol versions in status messages.
    MismatchedProtocolVersion(GotExpected<EthVersion>),
    #[error("mismatched chain in status message: {0}")]
    /// Mismatch in chain details in status messages.
    MismatchedChain(GotExpected<Chain>),
    #[error("total difficulty bitlen is too large: got {got}, maximum {maximum}")]
    /// Excessively large total difficulty bit lengths.
    TotalDifficultyBitLenTooLarge {
        /// The actual bit length of the total difficulty.
        got: usize,
        /// The maximum allowed bit length for the total difficulty.
        maximum: usize,
    },
    #[error("earliest block > latest block: got {got}, latest {latest}")]
    /// Earliest block > latest block.
    EarliestBlockGreaterThanLatestBlock {
        /// The earliest block.
        got: u64,
        /// The latest block.
        latest: u64,
    },
    #[error("blockhash is zero")]
    /// Blockhash is zero.
    BlockhashZero,
}
