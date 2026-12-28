//! Implements Ethereum wire protocol for versions 66 through 73.
//! Defines structs/enums for messages, request-response pairs, and broadcasts.
//! Handles compatibility with [`EthVersion`].
//!
//! Examples include creating, encoding, and decoding protocol messages.
//!
//! Reference: [Ethereum Wire Protocol](https://github.com/ethereum/devp2p/blob/master/caps/eth.md).

use super::{
    broadcast::NewBlockHashes, BlockAccessLists, BlockBodies, BlockHeaders, GetBlockAccessLists,
    GetBlockBodies, GetBlockHeaders, GetNodeData, GetPooledTransactions, GetReceipts,
    GetReceipts70, NewPooledTransactionHashes66, NewPooledTransactionHashes68, NodeData,
    PooledTransactions, Receipts, Status, StatusEth69, Transactions,
};
use crate::{
    status::StatusMessage, BlockRangeUpdate, BroadcastPoolTransactions, CellMasks, Cells,
    EthNetworkPrimitives, EthVersion, GetCells, NetworkPrimitives, NewPooledTransactionHashes72,
    RawCapabilityMessage, Receipts69, Receipts70, SharedTransactions,
};
use alloc::{boxed::Box, string::String, sync::Arc};
use alloy_primitives::{
    bytes::{Buf, BufMut},
    Bytes,
};
use alloy_rlp::{Decodable, Encodable, Header};
use core::fmt::Debug;

/// [`MAX_MESSAGE_SIZE`] is the maximum cap on the size of a protocol message.
// https://github.com/ethereum/go-ethereum/blob/30602163d5d8321fbc68afdcbbaf2362b2641bde/eth/protocols/eth/protocol.go#L50
pub const MAX_MESSAGE_SIZE: usize = 10 * 1024 * 1024;

/// Multiplier applied to `max_message_size` to derive the in-memory budget for decoding
/// `Transactions` and `PooledTransactions` messages.
///
/// Decoded transactions expand relative to their RLP encoding due to struct overhead and heap
/// allocations. With many peers in flight this can cause significant memory pressure, so we
/// stop decoding once the cumulative in-memory size of decoded transactions exceeds
/// `max_message_size * TX_MEMORY_BUDGET_MULTIPLIER`. Remaining transactions are silently dropped.
pub const TX_MEMORY_BUDGET_MULTIPLIER: usize = 2;

/// Error when sending/receiving a message
#[derive(thiserror::Error, Debug)]
pub enum MessageError {
    /// Flags an unrecognized message ID for a given protocol version.
    #[error("message id {1:?} is invalid for version {0:?}")]
    Invalid(EthVersion, EthMessageID),
    /// Expected a Status message but received a different message type.
    #[error("expected status message but received {0:?}")]
    ExpectedStatusMessage(EthMessageID),
    /// Thrown when rlp decoding a message failed.
    #[error("RLP error: {0}")]
    RlpError(#[from] alloy_rlp::Error),
    /// Other message error with custom message
    #[error("{0}")]
    Other(String),
}

/// An `eth` protocol message, containing a message ID and payload.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ProtocolMessage<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// The unique identifier representing the type of the Ethereum message.
    pub message_type: EthMessageID,
    /// The content of the message, including specific data based on the message type.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "EthMessage<N>: serde::Serialize + serde::de::DeserializeOwned")
    )]
    pub message: EthMessage<N>,
}

impl<N: NetworkPrimitives> ProtocolMessage<N> {
    /// Decode only a Status message from RLP bytes.
    ///
    /// This is used during the eth handshake where only a Status message is a valid response.
    /// Returns an error if the message is not a Status message.
    pub fn decode_status(
        version: EthVersion,
        buf: &mut &[u8],
    ) -> Result<StatusMessage, MessageError> {
        // Check the id first, so other messages are rejected without decoding their body.
        let message_type = EthMessageID::decode(&mut &buf[..])?;
        if message_type != EthMessageID::Status {
            return Err(MessageError::ExpectedStatusMessage(message_type))
        }
        let EthMessage::Status(status) = Self::decode_message(version, buf)?.message else {
            return Err(MessageError::ExpectedStatusMessage(message_type))
        };
        Ok(status)
    }

    /// Create a new `ProtocolMessage` from a message type and message rlp bytes.
    ///
    /// This will enforce decoding according to the given [`EthVersion`] of the connection.
    pub fn decode_message(version: EthVersion, buf: &mut &[u8]) -> Result<Self, MessageError> {
        Self::decode_message_with_tx_memory_budget(version, buf, usize::MAX)
    }

    /// Like [`Self::decode_message`], but caps the cumulative in-memory size of decoded
    /// transactions in `Transactions` and `PooledTransactions` messages. Once exceeded,
    /// remaining transactions are silently dropped.
    ///
    /// Use [`TX_MEMORY_BUDGET_MULTIPLIER`] to derive a reasonable default.
    pub fn decode_message_with_tx_memory_budget(
        version: EthVersion,
        buf: &mut &[u8],
        tx_memory_budget: usize,
    ) -> Result<Self, MessageError> {
        let message_type = EthMessageID::decode(buf)?;
        if !message_type.is_supported_by(version) {
            return Err(MessageError::Invalid(version, message_type))
        }

        // For EIP-7642 (https://github.com/ethereum/EIPs/blob/master/EIPS/eip-7642.md):
        // pre-merge (legacy) status messages include total difficulty, whereas eth/69 omits it.
        let message = match message_type {
            EthMessageID::Status => EthMessage::Status(if version < EthVersion::Eth69 {
                StatusMessage::Legacy(Status::decode(buf)?)
            } else {
                StatusMessage::Eth69(StatusEth69::decode(buf)?)
            }),
            EthMessageID::NewBlockHashes => {
                EthMessage::NewBlockHashes(NewBlockHashes::decode(buf)?)
            }
            EthMessageID::NewBlock => {
                EthMessage::NewBlock(Box::new(N::NewBlockPayload::decode(buf)?))
            }
            EthMessageID::Transactions => EthMessage::Transactions(
                Transactions::decode_with_memory_budget(buf, tx_memory_budget)?,
            ),
            EthMessageID::NewPooledTransactionHashes => {
                if version >= EthVersion::Eth72 {
                    EthMessage::NewPooledTransactionHashes72(NewPooledTransactionHashes72::decode(
                        buf,
                    )?)
                } else if version >= EthVersion::Eth68 {
                    EthMessage::NewPooledTransactionHashes68(NewPooledTransactionHashes68::decode(
                        buf,
                    )?)
                } else {
                    EthMessage::NewPooledTransactionHashes66(NewPooledTransactionHashes66::decode(
                        buf,
                    )?)
                }
            }
            EthMessageID::GetBlockHeaders => EthMessage::GetBlockHeaders(RequestPair::decode(buf)?),
            EthMessageID::BlockHeaders => EthMessage::BlockHeaders(RequestPair::decode(buf)?),
            EthMessageID::GetBlockBodies => EthMessage::GetBlockBodies(RequestPair::decode(buf)?),
            EthMessageID::BlockBodies => EthMessage::BlockBodies(RequestPair::decode(buf)?),
            EthMessageID::GetPooledTransactions => {
                EthMessage::GetPooledTransactions(RequestPair::decode(buf)?)
            }
            EthMessageID::PooledTransactions => {
                EthMessage::PooledTransactions(RequestPair::decode_with(buf, |buf| {
                    if version >= EthVersion::Eth72 {
                        PooledTransactions::decode_eth72_with_memory_budget(buf, tx_memory_budget)
                    } else {
                        PooledTransactions::decode_with_memory_budget(buf, tx_memory_budget)
                    }
                })?)
            }
            EthMessageID::GetNodeData => EthMessage::GetNodeData(RequestPair::decode(buf)?),
            EthMessageID::NodeData => EthMessage::NodeData(RequestPair::decode(buf)?),
            EthMessageID::GetReceipts => {
                if version >= EthVersion::Eth70 {
                    EthMessage::GetReceipts70(RequestPair::decode(buf)?)
                } else {
                    EthMessage::GetReceipts(RequestPair::decode(buf)?)
                }
            }
            EthMessageID::Receipts => {
                match version {
                    v if v >= EthVersion::Eth70 => {
                        // eth/70 continues to omit bloom filters and adds the
                        // `lastBlockIncomplete` flag, encoded as
                        // `[request-id, lastBlockIncomplete, [[receipt₁, receipt₂], ...]]`.
                        EthMessage::Receipts70(RequestPair::decode(buf)?)
                    }
                    EthVersion::Eth69 => {
                        // with eth69, receipts no longer include the bloom
                        EthMessage::Receipts69(RequestPair::decode(buf)?)
                    }
                    _ => {
                        // before eth69 we need to decode the bloom  as well
                        EthMessage::Receipts(RequestPair::decode(buf)?)
                    }
                }
            }
            EthMessageID::BlockRangeUpdate => {
                EthMessage::BlockRangeUpdate(BlockRangeUpdate::decode(buf)?)
            }
            EthMessageID::GetBlockAccessLists => {
                EthMessage::GetBlockAccessLists(RequestPair::decode(buf)?)
            }
            EthMessageID::BlockAccessLists => {
                EthMessage::BlockAccessLists(RequestPair::decode(buf)?)
            }
            EthMessageID::Cells => EthMessage::Cells(RequestPair::<Cells>::decode_cells(
                version,
                message_type,
                buf,
                |cells| &cells.cell_mask,
            )?),
            EthMessageID::GetCells => EthMessage::GetCells(RequestPair::<GetCells>::decode_cells(
                version,
                message_type,
                buf,
                |request| &request.cell_mask,
            )?),
            EthMessageID::Other(_) => {
                let raw_payload = Bytes::copy_from_slice(buf);
                buf.advance(raw_payload.len());
                EthMessage::Other(RawCapabilityMessage::new(
                    message_type.to_u8() as usize,
                    raw_payload.into(),
                ))
            }
        };
        if !buf.is_empty() {
            return Err(alloy_rlp::Error::UnexpectedLength.into())
        }
        Ok(Self { message_type, message })
    }
}

impl<N: NetworkPrimitives> Encodable for ProtocolMessage<N> {
    /// Encodes the protocol message into bytes. The message type is encoded as a single byte and
    /// prepended to the message.
    fn encode(&self, out: &mut dyn BufMut) {
        self.message_type.encode(out);
        self.message.encode(out);
    }
    fn length(&self) -> usize {
        self.message_type.length() + self.message.length()
    }
}

impl<N: NetworkPrimitives> From<EthMessage<N>> for ProtocolMessage<N> {
    fn from(message: EthMessage<N>) -> Self {
        Self { message_type: message.message_id(), message }
    }
}

/// Represents messages that can be sent to multiple peers.
#[derive(Clone, Debug)]
pub struct ProtocolBroadcastMessage<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// The unique identifier representing the type of the Ethereum message.
    pub message_type: EthMessageID,
    /// The content of the message to be broadcasted, including specific data based on the message
    /// type.
    pub message: EthBroadcastMessage<N>,
}

impl<N: NetworkPrimitives> Encodable for ProtocolBroadcastMessage<N> {
    /// Encodes the protocol message into bytes. The message type is encoded as a single byte and
    /// prepended to the message.
    fn encode(&self, out: &mut dyn BufMut) {
        self.message_type.encode(out);
        self.message.encode(out);
    }
    fn length(&self) -> usize {
        self.message_type.length() + self.message.length()
    }
}

impl<N: NetworkPrimitives> From<EthBroadcastMessage<N>> for ProtocolBroadcastMessage<N> {
    fn from(message: EthBroadcastMessage<N>) -> Self {
        Self { message_type: message.message_id(), message }
    }
}

/// Represents a message in the eth wire protocol, versions 66, 67, 68 and 69.
///
/// The ethereum wire protocol is a set of messages that are broadcast to the network in two
/// styles:
///  * A request message sent by a peer (such as [`GetPooledTransactions`]), and an associated
///    response message (such as [`PooledTransactions`]).
///  * A message that is broadcast to the network, without a corresponding request.
///
/// The newer `eth/66` is an efficiency upgrade on top of `eth/65`, introducing a request id to
/// correlate request-response message pairs. This allows for request multiplexing.
///
/// The `eth/67` is based on `eth/66` but only removes two messages, [`GetNodeData`] and
/// [`NodeData`].
///
/// The `eth/68` changes only `NewPooledTransactionHashes` to include `types` and `sized`. For
/// it, `NewPooledTransactionHashes` is renamed as [`NewPooledTransactionHashes66`] and
/// [`NewPooledTransactionHashes68`] is defined.
///
/// The `eth/69` announces the historical block range served by the node. Removes total difficulty
/// information. And removes the Bloom field from receipts transferred over the protocol.
///
/// The `eth/70` ([EIP-7975](https://eips.ethereum.org/EIPS/eip-7975)) keeps the eth/69 status
/// format and introduces partial receipt requests/responses.
///
/// The `eth/71` ([EIP-8159](https://eips.ethereum.org/EIPS/eip-8159)) draft extends eth/70 with
/// block access list request/response messages.
///
/// The `eth/72` ([EIP-8070](https://eips.ethereum.org/EIPS/eip-8070)) adds a `cell_mask` to
/// `NewPooledTransactionHashes`, sends blob transactions in `PooledTransactions` without their
/// blobs, and adds `GetCells` and `Cells` to fetch blob cells by mask.
///
/// The `eth/73` ([EIP-8408](https://eips.ethereum.org/EIPS/eip-8408)) adds indexed cell requests
/// and responses.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EthMessage<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Represents a Status message required for the protocol handshake.
    Status(StatusMessage),
    /// Represents a `NewBlockHashes` message broadcast to the network.
    NewBlockHashes(NewBlockHashes),
    /// Represents a `NewBlock` message broadcast to the network.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::NewBlockPayload: serde::Serialize + serde::de::DeserializeOwned")
    )]
    NewBlock(Box<N::NewBlockPayload>),
    /// Represents a Transactions message broadcast to the network.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::BroadcastedTransaction: serde::Serialize + serde::de::DeserializeOwned")
    )]
    Transactions(Transactions<N::BroadcastedTransaction>),
    /// Represents a `NewPooledTransactionHashes` message for eth/66 version.
    NewPooledTransactionHashes66(NewPooledTransactionHashes66),
    /// Represents a `NewPooledTransactionHashes` message for eth/68 version.
    NewPooledTransactionHashes68(NewPooledTransactionHashes68),
    /// Represents a `NewPooledTransactionHashes` message for eth/72 version.
    NewPooledTransactionHashes72(NewPooledTransactionHashes72),

    // The following messages are request-response message pairs
    /// Represents a `GetBlockHeaders` request-response pair.
    GetBlockHeaders(RequestPair<GetBlockHeaders>),
    /// Represents a `BlockHeaders` request-response pair.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::BlockHeader: serde::Serialize + serde::de::DeserializeOwned")
    )]
    BlockHeaders(RequestPair<BlockHeaders<N::BlockHeader>>),
    /// Represents a `GetBlockBodies` request-response pair.
    GetBlockBodies(RequestPair<GetBlockBodies>),
    /// Represents a `BlockBodies` request-response pair.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::BlockBody: serde::Serialize + serde::de::DeserializeOwned")
    )]
    BlockBodies(RequestPair<BlockBodies<N::BlockBody>>),
    /// Represents a `GetPooledTransactions` request-response pair.
    GetPooledTransactions(RequestPair<GetPooledTransactions>),
    /// Represents a `PooledTransactions` request-response pair.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::PooledTransaction: serde::Serialize + serde::de::DeserializeOwned")
    )]
    PooledTransactions(RequestPair<PooledTransactions<N::PooledTransaction>>),
    /// Represents a `GetNodeData` request-response pair.
    GetNodeData(RequestPair<GetNodeData>),
    /// Represents a `NodeData` request-response pair.
    NodeData(RequestPair<NodeData>),
    /// Represents a `GetReceipts` request-response pair.
    GetReceipts(RequestPair<GetReceipts>),
    /// Represents a `GetReceipts` request for eth/70.
    ///
    /// Note: Unlike earlier protocol versions, the eth/70 encoding for
    /// `GetReceipts` in EIP-7975 inlines the request id. The type still wraps
    /// a [`RequestPair`], but with a custom inline encoding.
    GetReceipts70(RequestPair<GetReceipts70>),
    /// Represents a `GetBlockAccessLists` request-response pair for eth/71.
    GetBlockAccessLists(RequestPair<GetBlockAccessLists>),
    /// Represents a Receipts request-response pair.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::Receipt: serde::Serialize + serde::de::DeserializeOwned")
    )]
    Receipts(RequestPair<Receipts<N::Receipt>>),
    /// Represents a Receipts request-response pair for eth/69.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::Receipt: serde::Serialize + serde::de::DeserializeOwned")
    )]
    Receipts69(RequestPair<Receipts69<N::Receipt>>),
    /// Represents a Receipts request-response pair for eth/70.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::Receipt: serde::Serialize + serde::de::DeserializeOwned")
    )]
    ///
    /// Note: The eth/70 encoding for `Receipts` in EIP-7975 inlines the
    /// request id. The type still wraps a [`RequestPair`], but with a custom
    /// inline encoding.
    Receipts70(RequestPair<Receipts70<N::Receipt>>),
    /// Represents a `BlockAccessLists` request-response pair for eth/71.
    BlockAccessLists(RequestPair<BlockAccessLists>),
    /// Represents shared (eth/72+) or indexed (eth/73+) cells.
    Cells(RequestPair<Cells>),
    /// Represents a shared (eth/72+) or indexed (eth/73+) cell request.
    GetCells(RequestPair<GetCells>),
    /// Represents a `BlockRangeUpdate` message broadcast to the network.
    #[cfg_attr(
        feature = "serde",
        serde(bound = "N::BroadcastedTransaction: serde::Serialize + serde::de::DeserializeOwned")
    )]
    BlockRangeUpdate(BlockRangeUpdate),
    /// Represents an encoded message that doesn't match any other variant
    Other(RawCapabilityMessage),
}

impl<N: NetworkPrimitives> EthMessage<N> {
    /// Returns the message's ID.
    pub const fn message_id(&self) -> EthMessageID {
        match self {
            Self::Status(_) => EthMessageID::Status,
            Self::NewBlockHashes(_) => EthMessageID::NewBlockHashes,
            Self::NewBlock(_) => EthMessageID::NewBlock,
            Self::Transactions(_) => EthMessageID::Transactions,
            Self::NewPooledTransactionHashes66(_) |
            Self::NewPooledTransactionHashes68(_) |
            Self::NewPooledTransactionHashes72(_) => EthMessageID::NewPooledTransactionHashes,
            Self::GetBlockHeaders(_) => EthMessageID::GetBlockHeaders,
            Self::BlockHeaders(_) => EthMessageID::BlockHeaders,
            Self::GetBlockBodies(_) => EthMessageID::GetBlockBodies,
            Self::BlockBodies(_) => EthMessageID::BlockBodies,
            Self::GetPooledTransactions(_) => EthMessageID::GetPooledTransactions,
            Self::PooledTransactions(_) => EthMessageID::PooledTransactions,
            Self::GetNodeData(_) => EthMessageID::GetNodeData,
            Self::NodeData(_) => EthMessageID::NodeData,
            Self::GetReceipts(_) | Self::GetReceipts70(_) => EthMessageID::GetReceipts,
            Self::Receipts(_) | Self::Receipts69(_) | Self::Receipts70(_) => EthMessageID::Receipts,
            Self::BlockRangeUpdate(_) => EthMessageID::BlockRangeUpdate,
            Self::GetBlockAccessLists(_) => EthMessageID::GetBlockAccessLists,
            Self::BlockAccessLists(_) => EthMessageID::BlockAccessLists,
            Self::Cells(_) => EthMessageID::Cells,
            Self::GetCells(_) => EthMessageID::GetCells,
            Self::Other(msg) => EthMessageID::Other(msg.id as u8),
        }
    }

    /// Returns true if the message variant is a request.
    pub const fn is_request(&self) -> bool {
        matches!(
            self,
            Self::GetBlockBodies(_) |
                Self::GetBlockHeaders(_) |
                Self::GetReceipts(_) |
                Self::GetReceipts70(_) |
                Self::GetBlockAccessLists(_) |
                Self::GetCells(_) |
                Self::GetPooledTransactions(_) |
                Self::GetNodeData(_)
        )
    }

    /// Returns true if the message variant is a response to a request.
    pub const fn is_response(&self) -> bool {
        matches!(
            self,
            Self::PooledTransactions(_) |
                Self::Receipts(_) |
                Self::Receipts69(_) |
                Self::Receipts70(_) |
                Self::BlockAccessLists(_) |
                Self::BlockHeaders(_) |
                Self::BlockBodies(_) |
                Self::NodeData(_) |
                Self::Cells(_)
        )
    }
}

impl<N: NetworkPrimitives> Encodable for EthMessage<N> {
    fn encode(&self, out: &mut dyn BufMut) {
        match self {
            Self::Status(status) => status.encode(out),
            Self::NewBlockHashes(new_block_hashes) => new_block_hashes.encode(out),
            Self::NewBlock(new_block) => new_block.encode(out),
            Self::Transactions(transactions) => transactions.encode(out),
            Self::NewPooledTransactionHashes66(hashes) => hashes.encode(out),
            Self::NewPooledTransactionHashes68(hashes) => hashes.encode(out),
            Self::NewPooledTransactionHashes72(hashes) => hashes.encode(out),
            Self::GetBlockHeaders(request) => request.encode(out),
            Self::BlockHeaders(headers) => headers.encode(out),
            Self::GetBlockBodies(request) => request.encode(out),
            Self::BlockBodies(bodies) => bodies.encode(out),
            Self::GetPooledTransactions(request) => request.encode(out),
            Self::PooledTransactions(transactions) => transactions.encode(out),
            Self::GetNodeData(request) => request.encode(out),
            Self::NodeData(data) => data.encode(out),
            Self::GetReceipts(request) => request.encode(out),
            Self::GetReceipts70(request) => request.encode(out),
            Self::GetBlockAccessLists(request) => request.encode(out),
            Self::GetCells(request) => request.encode(out),
            Self::Receipts(receipts) => receipts.encode(out),
            Self::Receipts69(receipt69) => receipt69.encode(out),
            Self::Receipts70(receipt70) => receipt70.encode(out),
            Self::BlockAccessLists(block_access_lists) => block_access_lists.encode(out),
            Self::BlockRangeUpdate(block_range_update) => block_range_update.encode(out),
            Self::Cells(cells) => cells.encode(out),
            Self::Other(unknown) => out.put_slice(&unknown.payload),
        }
    }
    fn length(&self) -> usize {
        match self {
            Self::Status(status) => status.length(),
            Self::NewBlockHashes(new_block_hashes) => new_block_hashes.length(),
            Self::NewBlock(new_block) => new_block.length(),
            Self::Transactions(transactions) => transactions.length(),
            Self::NewPooledTransactionHashes66(hashes) => hashes.length(),
            Self::NewPooledTransactionHashes68(hashes) => hashes.length(),
            Self::NewPooledTransactionHashes72(hashes) => hashes.length(),
            Self::GetBlockHeaders(request) => request.length(),
            Self::BlockHeaders(headers) => headers.length(),
            Self::GetBlockBodies(request) => request.length(),
            Self::BlockBodies(bodies) => bodies.length(),
            Self::GetPooledTransactions(request) => request.length(),
            Self::PooledTransactions(transactions) => transactions.length(),
            Self::GetNodeData(request) => request.length(),
            Self::NodeData(data) => data.length(),
            Self::GetReceipts(request) => request.length(),
            Self::GetReceipts70(request) => request.length(),
            Self::GetBlockAccessLists(request) => request.length(),
            Self::GetCells(request) => request.length(),
            Self::Receipts(receipts) => receipts.length(),
            Self::Receipts69(receipt69) => receipt69.length(),
            Self::Receipts70(receipt70) => receipt70.length(),
            Self::BlockAccessLists(block_access_lists) => block_access_lists.length(),
            Self::BlockRangeUpdate(block_range_update) => block_range_update.length(),
            Self::Cells(cells) => cells.length(),
            Self::Other(unknown) => unknown.payload.len(),
        }
    }
}

/// Represents broadcast messages of [`EthMessage`] with the same object that can be sent to
/// multiple peers.
///
/// Messages that contain a list of hashes depend on the peer the message is sent to. A peer should
/// never receive a hash of an object (block, transaction) it has already seen.
///
/// Note: This is only useful for outgoing messages.
#[derive(Clone, Debug)]
pub enum EthBroadcastMessage<N: NetworkPrimitives = EthNetworkPrimitives> {
    /// Represents a new block broadcast message.
    NewBlock(Arc<N::NewBlockPayload>),
    /// Represents a transactions broadcast message.
    Transactions(SharedTransactions<N::BroadcastedTransaction>),
    /// Represents cached outbound pool transactions broadcast message.
    BroadcastPoolTransactions(BroadcastPoolTransactions),
}

// === impl EthBroadcastMessage ===

impl<N: NetworkPrimitives> EthBroadcastMessage<N> {
    /// Returns the message's ID.
    pub const fn message_id(&self) -> EthMessageID {
        match self {
            Self::NewBlock(_) => EthMessageID::NewBlock,
            Self::Transactions(_) | Self::BroadcastPoolTransactions(_) => {
                EthMessageID::Transactions
            }
        }
    }

    /// Encodes this broadcast to its id-prefixed `RLPx` message bytes.
    pub fn encoded(self) -> alloy_primitives::bytes::Bytes {
        alloy_rlp::encode(ProtocolBroadcastMessage::from(self)).into()
    }
}

impl<N: NetworkPrimitives> Encodable for EthBroadcastMessage<N> {
    fn encode(&self, out: &mut dyn BufMut) {
        match self {
            Self::NewBlock(new_block) => new_block.encode(out),
            Self::Transactions(transactions) => transactions.encode(out),
            Self::BroadcastPoolTransactions(transactions) => transactions.encode(out),
        }
    }

    fn length(&self) -> usize {
        match self {
            Self::NewBlock(new_block) => new_block.length(),
            Self::Transactions(transactions) => transactions.length(),
            Self::BroadcastPoolTransactions(transactions) => transactions.length(),
        }
    }
}

/// Represents message IDs for eth protocol messages.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum EthMessageID {
    /// Status message.
    Status = 0x00,
    /// New block hashes message.
    NewBlockHashes = 0x01,
    /// Transactions message.
    Transactions = 0x02,
    /// Get block headers message.
    GetBlockHeaders = 0x03,
    /// Block headers message.
    BlockHeaders = 0x04,
    /// Get block bodies message.
    GetBlockBodies = 0x05,
    /// Block bodies message.
    BlockBodies = 0x06,
    /// New block message.
    NewBlock = 0x07,
    /// New pooled transaction hashes message.
    NewPooledTransactionHashes = 0x08,
    /// Requests pooled transactions.
    GetPooledTransactions = 0x09,
    /// Represents pooled transactions.
    PooledTransactions = 0x0a,
    /// Requests node data.
    GetNodeData = 0x0d,
    /// Represents node data.
    NodeData = 0x0e,
    /// Requests receipts.
    GetReceipts = 0x0f,
    /// Represents receipts.
    Receipts = 0x10,
    /// Block range update.
    ///
    /// Introduced in Eth69
    BlockRangeUpdate = 0x11,
    /// Requests block access lists.
    ///
    /// Introduced in Eth71
    GetBlockAccessLists = 0x12,
    /// Represents block access lists.
    ///
    /// Introduced in Eth71
    BlockAccessLists = 0x13,

    /// Requests cells.
    ///
    /// Introduced in Eth72
    GetCells = 0x14,
    /// Represents Cells
    ///
    /// Introduced in Eth72
    Cells = 0x15,
    /// Represents unknown message types.
    Other(u8),
}

impl EthMessageID {
    /// Returns the corresponding `u8` value for an `EthMessageID`.
    pub const fn to_u8(&self) -> u8 {
        match self {
            Self::Status => 0x00,
            Self::NewBlockHashes => 0x01,
            Self::Transactions => 0x02,
            Self::GetBlockHeaders => 0x03,
            Self::BlockHeaders => 0x04,
            Self::GetBlockBodies => 0x05,
            Self::BlockBodies => 0x06,
            Self::NewBlock => 0x07,
            Self::NewPooledTransactionHashes => 0x08,
            Self::GetPooledTransactions => 0x09,
            Self::PooledTransactions => 0x0a,
            Self::GetNodeData => 0x0d,
            Self::NodeData => 0x0e,
            Self::GetReceipts => 0x0f,
            Self::Receipts => 0x10,
            Self::BlockRangeUpdate => 0x11,
            Self::GetBlockAccessLists => 0x12,
            Self::BlockAccessLists => 0x13,
            Self::GetCells => 0x14,
            Self::Cells => 0x15,
            Self::Other(value) => *value, // Return the stored `u8`
        }
    }

    /// Returns the max value for the given version.
    pub const fn max(version: EthVersion) -> u8 {
        if version.is_eth72_or_newer() {
            Self::Cells.to_u8()
        } else if version.is_eth71() {
            Self::BlockAccessLists.to_u8()
        } else if version.is_eth69_or_newer() {
            Self::BlockRangeUpdate.to_u8()
        } else {
            Self::Receipts.to_u8()
        }
    }

    /// Returns the total number of message types for the given version.
    ///
    /// This is used for message ID multiplexing.
    ///
    /// <https://github.com/ethereum/go-ethereum/blob/85077be58edea572f29c3b1a6a055077f1a56a8b/eth/protocols/eth/protocol.go#L45-L47>
    pub const fn message_count(version: EthVersion) -> u8 {
        Self::max(version) + 1
    }

    /// Returns true if the given version defines this message, so it can be decoded on it.
    ///
    /// Unknown ids are left to the caller.
    pub fn is_supported_by(&self, version: EthVersion) -> bool {
        match self {
            Self::GetNodeData | Self::NodeData => version < EthVersion::Eth67,
            Self::BlockRangeUpdate => version >= EthVersion::Eth69,
            Self::GetBlockAccessLists | Self::BlockAccessLists => version >= EthVersion::Eth71,
            Self::GetCells | Self::Cells => version >= EthVersion::Eth72,
            Self::Status |
            Self::NewBlockHashes |
            Self::Transactions |
            Self::GetBlockHeaders |
            Self::BlockHeaders |
            Self::GetBlockBodies |
            Self::BlockBodies |
            Self::NewBlock |
            Self::NewPooledTransactionHashes |
            Self::GetPooledTransactions |
            Self::PooledTransactions |
            Self::GetReceipts |
            Self::Receipts |
            Self::Other(_) => true,
        }
    }
}

impl Encodable for EthMessageID {
    fn encode(&self, out: &mut dyn BufMut) {
        out.put_u8(self.to_u8());
    }
    fn length(&self) -> usize {
        1
    }
}

impl Decodable for EthMessageID {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let id = match buf.first().ok_or(alloy_rlp::Error::InputTooShort)? {
            0x00 => Self::Status,
            0x01 => Self::NewBlockHashes,
            0x02 => Self::Transactions,
            0x03 => Self::GetBlockHeaders,
            0x04 => Self::BlockHeaders,
            0x05 => Self::GetBlockBodies,
            0x06 => Self::BlockBodies,
            0x07 => Self::NewBlock,
            0x08 => Self::NewPooledTransactionHashes,
            0x09 => Self::GetPooledTransactions,
            0x0a => Self::PooledTransactions,
            0x0d => Self::GetNodeData,
            0x0e => Self::NodeData,
            0x0f => Self::GetReceipts,
            0x10 => Self::Receipts,
            0x11 => Self::BlockRangeUpdate,
            0x12 => Self::GetBlockAccessLists,
            0x13 => Self::BlockAccessLists,
            0x14 => Self::GetCells,
            0x15 => Self::Cells,
            unknown => Self::Other(*unknown),
        };
        buf.advance(1);
        Ok(id)
    }
}

impl TryFrom<usize> for EthMessageID {
    type Error = &'static str;

    fn try_from(value: usize) -> Result<Self, Self::Error> {
        match value {
            0x00 => Ok(Self::Status),
            0x01 => Ok(Self::NewBlockHashes),
            0x02 => Ok(Self::Transactions),
            0x03 => Ok(Self::GetBlockHeaders),
            0x04 => Ok(Self::BlockHeaders),
            0x05 => Ok(Self::GetBlockBodies),
            0x06 => Ok(Self::BlockBodies),
            0x07 => Ok(Self::NewBlock),
            0x08 => Ok(Self::NewPooledTransactionHashes),
            0x09 => Ok(Self::GetPooledTransactions),
            0x0a => Ok(Self::PooledTransactions),
            0x0d => Ok(Self::GetNodeData),
            0x0e => Ok(Self::NodeData),
            0x0f => Ok(Self::GetReceipts),
            0x10 => Ok(Self::Receipts),
            0x11 => Ok(Self::BlockRangeUpdate),
            0x12 => Ok(Self::GetBlockAccessLists),
            0x13 => Ok(Self::BlockAccessLists),
            0x14 => Ok(Self::GetCells),
            0x15 => Ok(Self::Cells),
            _ => Err("Invalid message ID"),
        }
    }
}

/// This is used for all request-response style `eth` protocol messages.
/// This can represent either a request or a response, since both include a message payload and
/// request id.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
pub struct RequestPair<T> {
    /// id for the contained request or response message
    pub request_id: u64,

    /// the request or response message payload
    pub message: T,
}

impl<T> RequestPair<T> {
    /// Converts the message type with the given closure.
    pub fn map<F, R>(self, f: F) -> RequestPair<R>
    where
        F: FnOnce(T) -> R,
    {
        let Self { request_id, message } = self;
        RequestPair { request_id, message: f(message) }
    }

    /// Decodes the request id and then decodes the message payload using `decode_msg`.
    pub fn decode_with<F>(buf: &mut &[u8], decode_msg: F) -> alloy_rlp::Result<Self>
    where
        F: FnOnce(&mut &[u8]) -> alloy_rlp::Result<T>,
    {
        let header = Header::decode(buf)?;
        if !header.list {
            return Err(alloy_rlp::Error::UnexpectedString)
        }

        let (mut payload, remaining) = buf.split_at(header.payload_length);
        let request_id = u64::decode(&mut payload)?;
        let message = decode_msg(&mut payload)?;
        if !payload.is_empty() {
            return Err(alloy_rlp::Error::UnexpectedLength)
        }

        *buf = remaining;
        Ok(Self { request_id, message })
    }
}

/// Allows messages with request ids to be serialized into RLP bytes.
impl<T> Encodable for RequestPair<T>
where
    T: Encodable,
{
    fn encode(&self, out: &mut dyn alloy_rlp::BufMut) {
        let header =
            Header { list: true, payload_length: self.request_id.length() + self.message.length() };

        header.encode(out);
        self.request_id.encode(out);
        self.message.encode(out);
    }

    fn length(&self) -> usize {
        let payload_length = self.request_id.length() + self.message.length();
        Header { list: true, payload_length }.length_with_payload()
    }
}

impl<T: Decodable> RequestPair<T> {
    /// Decodes a cell message using its negotiated version and mask form.
    fn decode_cells(
        version: EthVersion,
        id: EthMessageID,
        buf: &mut &[u8],
        cell_mask: fn(&T) -> &CellMasks,
    ) -> Result<Self, MessageError> {
        let pair = Self::decode(buf)?;
        if version == EthVersion::Eth72 && cell_mask(&pair.message).is_indexed() {
            return Err(MessageError::Invalid(version, id))
        }
        Ok(pair)
    }
}

/// Allows messages with request ids to be deserialized into RLP bytes.
impl<T> Decodable for RequestPair<T>
where
    T: Decodable,
{
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        Self::decode_with(buf, T::decode)
    }
}

#[cfg(test)]
mod tests {
    use super::MessageError;
    use crate::{
        message::RequestPair, BlockAccessLists, Cells, EthMessage, EthMessageID,
        EthNetworkPrimitives, EthVersion, GetBlockAccessLists, GetCells, GetNodeData, NodeData,
        PooledTransactions, ProtocolMessage, RawCapabilityMessage, Status, StatusMessage,
    };
    use alloy_consensus::{SignableTransaction, TxEip4844, TxEip4844WithSidecar};
    use alloy_eips::{
        eip4844::{Blob, Bytes48},
        eip7594::{BlobTransactionSidecarEip7594, Cell},
    };
    use alloy_hardforks::{ForkHash, ForkId};
    use alloy_primitives::{hex, keccak256, Signature, B128, B256, U256};
    use alloy_rlp::{Decodable, Encodable, Error, Header};
    use reth_ethereum_primitives::{BlockBody, PooledTransactionVariant};
    use test_case::test_case;

    fn encode<T: Encodable>(value: T) -> Vec<u8> {
        let mut buf = vec![];
        value.encode(&mut buf);
        buf
    }

    #[test]
    fn test_removed_message_at_eth67() {
        let get_node_data = EthMessage::<EthNetworkPrimitives>::GetNodeData(RequestPair {
            request_id: 1337,
            message: GetNodeData(vec![]),
        });
        let buf = encode(ProtocolMessage {
            message_type: EthMessageID::GetNodeData,
            message: get_node_data,
        });
        let msg = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            crate::EthVersion::Eth67,
            &mut &buf[..],
        );
        assert!(matches!(msg, Err(MessageError::Invalid(..))));

        let node_data = EthMessage::<EthNetworkPrimitives>::NodeData(RequestPair {
            request_id: 1337,
            message: NodeData(vec![]),
        });
        let buf =
            encode(ProtocolMessage { message_type: EthMessageID::NodeData, message: node_data });
        let msg = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            crate::EthVersion::Eth67,
            &mut &buf[..],
        );
        assert!(matches!(msg, Err(MessageError::Invalid(..))));
    }

    #[test]
    fn test_bal_message_version_gating() {
        let get_block_access_lists =
            EthMessage::<EthNetworkPrimitives>::GetBlockAccessLists(RequestPair {
                request_id: 1337,
                message: GetBlockAccessLists(vec![]),
            });
        let buf = encode(ProtocolMessage {
            message_type: EthMessageID::GetBlockAccessLists,
            message: get_block_access_lists,
        });
        let msg = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            EthVersion::Eth70,
            &mut &buf[..],
        );
        assert!(matches!(
            msg,
            Err(MessageError::Invalid(EthVersion::Eth70, EthMessageID::GetBlockAccessLists))
        ));

        let block_access_lists =
            EthMessage::<EthNetworkPrimitives>::BlockAccessLists(RequestPair {
                request_id: 1337,
                message: BlockAccessLists(vec![]),
            });
        let buf = encode(ProtocolMessage {
            message_type: EthMessageID::BlockAccessLists,
            message: block_access_lists,
        });
        let msg = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            EthVersion::Eth70,
            &mut &buf[..],
        );
        assert!(matches!(
            msg,
            Err(MessageError::Invalid(EthVersion::Eth70, EthMessageID::BlockAccessLists))
        ));
    }

    #[test_case(EthMessageID::NodeData, EthVersion::Eth66 => true)]
    #[test_case(EthMessageID::NodeData, EthVersion::Eth67 => false)]
    #[test_case(EthMessageID::BlockRangeUpdate, EthVersion::Eth68 => false)]
    #[test_case(EthMessageID::BlockRangeUpdate, EthVersion::Eth69 => true)]
    #[test_case(EthMessageID::BlockAccessLists, EthVersion::Eth70 => false)]
    #[test_case(EthMessageID::BlockAccessLists, EthVersion::Eth71 => true)]
    #[test_case(EthMessageID::Cells, EthVersion::Eth71 => false)]
    #[test_case(EthMessageID::Cells, EthVersion::Eth72 => true)]
    fn message_id_is_supported_by(id: EthMessageID, version: EthVersion) -> bool {
        id.is_supported_by(version)
    }

    #[test]
    fn test_bal_message_eth71_roundtrip() {
        let msg = ProtocolMessage::from(EthMessage::<EthNetworkPrimitives>::GetBlockAccessLists(
            RequestPair { request_id: 42, message: GetBlockAccessLists(vec![]) },
        ));
        let encoded = encode(msg.clone());
        let decoded = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            EthVersion::Eth71,
            &mut &encoded[..],
        )
        .unwrap();

        assert_eq!(decoded, msg);
    }

    #[test]
    fn eth72_cell_packets_match_geth_vectors() {
        // Generated with Geth 24b38e763fdd7dee8b91007d5f1a94cd21c9a7f0.
        let mask = B128::from((1u128 | (1 << 8) | (1 << 127)).to_le_bytes());
        let hash =
            B256::from(hex!("0000000000000000000000000000000000000000000000000000000000001234"));
        let request = EthMessage::<EthNetworkPrimitives>::GetCells(RequestPair {
            request_id: 42,
            message: GetCells { hashes: vec![hash], cell_mask: mask.into() },
        });
        let empty = EthMessage::Cells(RequestPair {
            request_id: 42,
            message: Cells { cell_mask: mask.into(), ..Default::default() },
        });
        assert_eq!(alloy_rlp::encode(&request), hex!("f42ae1a000000000000000000000000000000000000000000000000000000000000012349001010000000000000000000000000080"));
        assert_eq!(alloy_rlp::encode(&empty), hex!("d42ac0c09001010000000000000000000000000080"));
        let mut cell = Cell::default();
        cell[0] = 1;
        cell[2047] = 2;
        let response = EthMessage::Cells(RequestPair {
            request_id: 42,
            message: Cells {
                hashes: vec![hash],
                cells: vec![vec![cell; 3]],
                cell_mask: mask.into(),
            },
        });
        let encoded = alloy_rlp::encode(&response);
        assert_eq!(encoded.len(), 6214);
        assert_eq!(
            keccak256(&encoded),
            B256::from(hex!("72c2afa3c896b0666ae473f075c1fc48133563f4bc8d22f7c1abb2aaf215dc3f"))
        );
        for message in [request, empty, response] {
            let encoded = alloy_rlp::encode(&message);
            assert_eq!(encoded.len(), message.length());
            let mut packet = vec![message.message_id().to_u8()];
            packet.extend_from_slice(&encoded);
            for version in [EthVersion::Eth72, EthVersion::Eth73] {
                let mut input = packet.as_slice();
                assert_eq!(
                    ProtocolMessage::decode_message(version, &mut input).unwrap().message,
                    message
                );
                assert!(input.is_empty());
            }
            let err = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
                EthVersion::Eth71,
                &mut packet.as_slice(),
            )
            .unwrap_err();
            assert!(
                matches!(err, MessageError::Invalid(EthVersion::Eth71, id) if id == message.message_id())
            );
        }
    }

    #[test]
    fn eth72_cell_packets_reject_nested_fields() {
        // The layout before EIP-8070 fixed it: `[request_id, [fields...]]`.
        let nested = |fields: &dyn Encodable| {
            let inner = Header { list: true, payload_length: fields.length() };
            let mut packet = Vec::new();
            Header { list: true, payload_length: 42u64.length() + inner.length_with_payload() }
                .encode(&mut packet);
            42u64.encode(&mut packet);
            inner.encode(&mut packet);
            fields.encode(&mut packet);
            packet
        };
        for (id, payload) in [
            (EthMessageID::GetCells, nested(&GetCells::default())),
            (EthMessageID::Cells, nested(&Cells::default())),
        ] {
            let mut packet = vec![id.to_u8()];
            packet.extend(payload);
            let err = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
                EthVersion::Eth72,
                &mut packet.as_slice(),
            )
            .unwrap_err();
            assert!(matches!(err, MessageError::RlpError(Error::InputTooShort)), "{err:?}");
        }
    }

    #[test]
    fn pooled_transactions_decode_by_eth_version() {
        let sidecar = BlobTransactionSidecarEip7594::new(
            vec![Blob::repeat_byte(1)],
            vec![Bytes48::repeat_byte(2)],
            vec![Bytes48::repeat_byte(3); 128],
        );
        let full = PooledTransactionVariant::Eip4844(
            TxEip4844WithSidecar {
                tx: TxEip4844 { blob_versioned_hashes: vec![B256::ZERO], ..Default::default() },
                sidecar: sidecar.into(),
            }
            .into_signed(Signature::test_signature()),
        );
        let mut without_blobs = full.clone();
        without_blobs.clear_eip7594_blobs();
        let decode = |version, tx: &PooledTransactionVariant| {
            let response =
                RequestPair { request_id: 7, message: PooledTransactions(vec![tx.clone()]) };
            let mut packet = vec![EthMessageID::PooledTransactions.to_u8()];
            packet.extend(alloy_rlp::encode(&response));
            let decoded = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
                version,
                &mut packet.as_slice(),
            );
            (decoded.map(|message| message.message), EthMessage::PooledTransactions(response))
        };

        for (version, tx) in [
            (EthVersion::Eth71, &full),
            (EthVersion::Eth71, &without_blobs),
            (EthVersion::Eth72, &without_blobs),
        ] {
            let (decoded, expected) = decode(version, tx);
            assert_eq!(decoded.unwrap(), expected);
        }
        // eth/72 peers fetch blobs with `GetCells`, so a body with blobs is invalid.
        let (decoded, _) = decode(EthVersion::Eth72, &full);
        assert!(matches!(
            decoded,
            Err(MessageError::RlpError(Error::Custom(
                "expected a blobless eth/72 pooled transaction"
            )))
        ));
    }

    #[test]
    fn request_pair_encode() {
        let request_pair = RequestPair { request_id: 1337, message: vec![5u8] };

        // c5: start of list (c0) + len(full_list) (length is <55 bytes)
        // 82: 0x80 + len(1337)
        // 05 39: 1337 (request_id)
        // === full_list ===
        // c1: start of list (c0) + len(list) (length is <55 bytes)
        // 05: 5 (message)
        let expected = hex!("c5820539c105");
        let got = encode(request_pair);
        assert_eq!(expected[..], got, "expected: {expected:X?}, got: {got:X?}",);
    }

    #[test]
    fn request_pair_decode() {
        let raw_pair = &hex!("c5820539c105")[..];

        let expected = RequestPair { request_id: 1337, message: vec![5u8] };

        let got = RequestPair::<Vec<u8>>::decode(&mut &*raw_pair).unwrap();
        assert_eq!(expected.length(), raw_pair.len());
        assert_eq!(expected, got);
    }

    #[test]
    fn malicious_request_pair_decode() {
        // A maliciously encoded request pair, where the len(full_list) is 5, but it
        // actually consumes 6 bytes when decoding
        //
        // c5: start of list (c0) + len(full_list) (length is <55 bytes)
        // 82: 0x80 + len(1337)
        // 05 39: 1337 (request_id)
        // === full_list ===
        // c2: start of list (c0) + len(list) (length is <55 bytes)
        // 05 05: 5 5(message)
        let raw_pair = &hex!("c5820539c20505")[..];

        let result = RequestPair::<Vec<u8>>::decode(&mut &*raw_pair);
        // The inner decoder is bounded by the outer list and cannot consume the extra byte.
        assert_eq!(result, Err(Error::InputTooShort));
    }

    #[test]
    fn request_pair_decode_rejects_string_header() {
        // A request pair wrapped in a string header instead of a list header
        //
        // 82: start of string (80) + len(payload)
        // 2d: 45 (request_id)
        // c0: empty list (message)
        let raw_pair = &hex!("822dc0")[..];

        let result = RequestPair::<Vec<u8>>::decode(&mut &*raw_pair);
        assert_eq!(result, Err(Error::UnexpectedString));

        let result = RequestPair::decode_with(&mut &*raw_pair, Vec::<u8>::decode);
        assert_eq!(result, Err(Error::UnexpectedString));
    }

    #[test]
    fn empty_block_bodies_protocol() {
        let empty_block_bodies =
            ProtocolMessage::from(EthMessage::<EthNetworkPrimitives>::BlockBodies(RequestPair {
                request_id: 0,
                message: Default::default(),
            }));
        let mut buf = Vec::new();
        empty_block_bodies.encode(&mut buf);
        let decoded =
            ProtocolMessage::decode_message(EthVersion::Eth68, &mut buf.as_slice()).unwrap();
        assert_eq!(empty_block_bodies, decoded);
    }

    #[test]
    fn empty_block_body_protocol() {
        let empty_block_bodies =
            ProtocolMessage::from(EthMessage::<EthNetworkPrimitives>::BlockBodies(RequestPair {
                request_id: 0,
                message: vec![BlockBody {
                    transactions: vec![],
                    ommers: vec![],
                    withdrawals: Some(Default::default()),
                }]
                .into(),
            }));
        let mut buf = Vec::new();
        empty_block_bodies.encode(&mut buf);
        let decoded =
            ProtocolMessage::decode_message(EthVersion::Eth68, &mut buf.as_slice()).unwrap();
        assert_eq!(empty_block_bodies, decoded);
    }

    #[test]
    fn decode_block_bodies_message() {
        let buf = hex!("06c48199c1c0");
        let msg = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            EthVersion::Eth68,
            &mut &buf[..],
        )
        .unwrap_err();
        assert!(matches!(msg, MessageError::RlpError(alloy_rlp::Error::InputTooShort)));
    }

    #[test]
    fn custom_message_roundtrip() {
        let custom_payload = vec![1, 2, 3, 4, 5];
        let custom_message = RawCapabilityMessage::new(0x20, custom_payload.into());
        let protocol_message = ProtocolMessage::<EthNetworkPrimitives> {
            message_type: EthMessageID::Other(0x20),
            message: EthMessage::Other(custom_message),
        };

        let encoded = encode(protocol_message.clone());
        assert_eq!(protocol_message.length(), encoded.len());
        let decoded = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            EthVersion::Eth68,
            &mut &encoded[..],
        )
        .unwrap();

        assert_eq!(protocol_message, decoded);
    }

    #[test]
    fn custom_message_empty_payload_roundtrip() {
        let custom_message = RawCapabilityMessage::new(0x30, vec![].into());
        let protocol_message = ProtocolMessage::<EthNetworkPrimitives> {
            message_type: EthMessageID::Other(0x30),
            message: EthMessage::Other(custom_message),
        };

        let encoded = encode(protocol_message.clone());
        let decoded = ProtocolMessage::<EthNetworkPrimitives>::decode_message(
            EthVersion::Eth68,
            &mut &encoded[..],
        )
        .unwrap();

        assert_eq!(protocol_message, decoded);
    }

    #[test]
    fn decode_status_success() {
        let status = Status {
            version: EthVersion::Eth68,
            chain: alloy_chains::Chain::mainnet(),
            total_difficulty: U256::from(100u64),
            blockhash: B256::random(),
            genesis: B256::random(),
            forkid: ForkId { hash: ForkHash([0xb7, 0x15, 0x07, 0x7d]), next: 0 },
        };

        let protocol_message = ProtocolMessage::<EthNetworkPrimitives>::from(EthMessage::Status(
            StatusMessage::Legacy(status),
        ));
        let encoded = encode(protocol_message);

        let decoded = ProtocolMessage::<EthNetworkPrimitives>::decode_status(
            EthVersion::Eth68,
            &mut &encoded[..],
        )
        .unwrap();

        assert!(matches!(decoded, StatusMessage::Legacy(s) if s == status));

        // A byte after the message is rejected.
        let mut appended = encoded;
        appended.push(0x80);
        assert!(matches!(
            ProtocolMessage::<EthNetworkPrimitives>::decode_status(
                EthVersion::Eth68,
                &mut appended.as_slice()
            ),
            Err(MessageError::RlpError(Error::UnexpectedLength))
        ));
    }

    #[test]
    fn eth_message_id_max_includes_block_range_update() {
        assert_eq!(EthMessageID::max(EthVersion::Eth69), EthMessageID::BlockRangeUpdate.to_u8(),);
        assert_eq!(EthMessageID::max(EthVersion::Eth70), EthMessageID::BlockRangeUpdate.to_u8(),);
        assert_eq!(EthMessageID::max(EthVersion::Eth68), EthMessageID::Receipts.to_u8());
    }

    #[test]
    fn decode_status_rejects_non_status() {
        let msg = EthMessage::<EthNetworkPrimitives>::GetBlockBodies(RequestPair {
            request_id: 1,
            message: crate::GetBlockBodies::default(),
        });
        let protocol_message =
            ProtocolMessage { message_type: EthMessageID::GetBlockBodies, message: msg };
        let encoded = encode(protocol_message);

        let result = ProtocolMessage::<EthNetworkPrimitives>::decode_status(
            EthVersion::Eth68,
            &mut &encoded[..],
        );

        assert!(matches!(
            result,
            Err(MessageError::ExpectedStatusMessage(EthMessageID::GetBlockBodies))
        ));

        // The id alone is enough: the body is never decoded once the id is rejected.
        let result = ProtocolMessage::<EthNetworkPrimitives>::decode_status(
            EthVersion::Eth68,
            &mut &encoded[..1],
        );
        assert!(matches!(
            result,
            Err(MessageError::ExpectedStatusMessage(EthMessageID::GetBlockBodies))
        ));
    }
}
