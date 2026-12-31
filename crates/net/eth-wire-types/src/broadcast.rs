//! Types for broadcasting new data.

use crate::{EthMessage, EthVersion, NetworkPrimitives};
use alloc::{sync::Arc, vec::Vec};
use alloy_consensus::transaction::TxHashRef;
use alloy_eips::eip2718::{Encodable2718, Typed2718};
use alloy_primitives::{bytes::BufMut, Bytes, TxHash, B128, B256, U128};
use alloy_rlp::{
    decode_append, Decodable, Encodable, Header, RlpDecodable, RlpDecodableWrapper, RlpEncodable,
    RlpEncodableWrapper,
};
use core::{fmt::Debug, mem};
use derive_more::{Deref, DerefMut, IntoIterator};
use reth_codecs_derive::{add_arbitrary_tests, generate_tests};
use reth_ethereum_primitives::TransactionSigned;
use reth_primitives_traits::{sync::OnceLock, Block, InMemorySize, SignedTransaction};

/// Soft limit for the number of hashes in a
/// [`NewPooledTransactionHashes`] broadcast message.
///
/// Spec'd at 4096 hashes.
///
/// <https://github.com/ethereum/devp2p/blob/master/caps/eth.md#newpooledtransactionhashes-0x08>
pub const SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE: usize = 4096;

/// Twice the spec'd soft limit for `NewPooledTransactionHashes` announcements.
///
/// This caps the initial allocation for the size and hash lists, which grow past it only as their
/// entries are decoded.
const NEW_POOLED_TRANSACTION_HASHES_DECODE_CAP: usize =
    2 * SOFT_LIMIT_COUNT_HASHES_IN_NEW_POOLED_TRANSACTIONS_BROADCAST_MESSAGE;

/// Smallest encoding of one announcement after its type: a one-byte size and an RLP string
/// holding its hash.
const MIN_ENCODED_ANNOUNCEMENT_LEN: usize = 1 + 1 + B256::len_bytes();

/// This informs peers of new blocks that have appeared on the network.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    RlpEncodableWrapper,
    RlpDecodableWrapper,
    Default,
    Deref,
    DerefMut,
    IntoIterator,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub struct NewBlockHashes(
    /// New block hashes and the block number for each blockhash.
    /// Clients should request blocks using a [`GetBlockBodies`](crate::GetBlockBodies) message.
    pub Vec<BlockHashNumber>,
);

// === impl NewBlockHashes ===

impl NewBlockHashes {
    /// Returns the latest block in the list of blocks.
    pub fn latest(&self) -> Option<&BlockHashNumber> {
        self.iter().max_by_key(|b| b.number)
    }
}

/// A block hash _and_ a block number.
#[derive(Clone, Debug, PartialEq, Eq, RlpEncodable, RlpDecodable, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub struct BlockHashNumber {
    /// The block hash
    pub hash: B256,
    /// The block number
    pub number: u64,
}

impl From<Vec<BlockHashNumber>> for NewBlockHashes {
    fn from(v: Vec<BlockHashNumber>) -> Self {
        Self(v)
    }
}

impl From<NewBlockHashes> for Vec<BlockHashNumber> {
    fn from(v: NewBlockHashes) -> Self {
        v.0
    }
}

/// A trait for block payloads transmitted through p2p.
pub trait NewBlockPayload:
    Encodable + Decodable + Clone + Eq + Debug + Send + Sync + Unpin + 'static
{
    /// The block type.
    type Block: Block;

    /// Returns a reference to the block.
    fn block(&self) -> &Self::Block;
}

/// A new block with the current total difficulty, which includes the difficulty of the returned
/// block.
#[derive(Clone, Debug, PartialEq, Eq, RlpEncodable, RlpDecodable, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
pub struct NewBlock<B = reth_ethereum_primitives::Block> {
    /// A new block.
    pub block: B,
    /// The current total difficulty.
    pub td: U128,
}

impl<B: Block + 'static> NewBlockPayload for NewBlock<B> {
    type Block = B;

    fn block(&self) -> &Self::Block {
        &self.block
    }
}

generate_tests!(#[rlp, 25] NewBlock<reth_ethereum_primitives::Block>, EthNewBlockTests);

/// This informs peers of transactions that have appeared on the network and are not yet included
/// in a block.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    RlpEncodableWrapper,
    RlpDecodableWrapper,
    Default,
    Deref,
    IntoIterator,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp, 10)]
pub struct Transactions<T = TransactionSigned>(
    /// New transactions for the peer to include in its mempool.
    pub Vec<T>,
);

impl<T: SignedTransaction> Transactions<T> {
    /// Returns `true` if the list of transactions contains any blob transactions.
    pub fn has_eip4844(&self) -> bool {
        self.iter().any(|tx| tx.is_eip4844())
    }
}

impl<T> From<Vec<T>> for Transactions<T> {
    fn from(txs: Vec<T>) -> Self {
        Self(txs)
    }
}

impl<T> From<Transactions<T>> for Vec<T> {
    fn from(txs: Transactions<T>) -> Self {
        txs.0
    }
}

impl<T: Decodable + InMemorySize> Transactions<T> {
    /// Decodes the RLP list of transactions, stopping once the cumulative
    /// [`InMemorySize`] of decoded transactions, each charged at least its inline size, exceeds
    /// `memory_budget` bytes. Any remaining transactions in the payload are skipped.
    pub fn decode_with_memory_budget(
        buf: &mut &[u8],
        memory_budget: usize,
    ) -> alloy_rlp::Result<Self> {
        decode_list_with_memory_budget(buf, memory_budget).map(Self)
    }
}

/// Decodes an RLP list, stopping once the cumulative [`InMemorySize`] of decoded items, each
/// charged at least its inline size, exceeds `memory_budget` bytes. Any remaining items in the
/// payload are skipped.
pub fn decode_list_with_memory_budget<T: Decodable + InMemorySize>(
    buf: &mut &[u8],
    memory_budget: usize,
) -> alloy_rlp::Result<Vec<T>> {
    decode_list_with_memory_budget_by(buf, memory_budget, T::decode)
}

/// Decodes each item with the version-specific decoder before charging its memory usage, which is
/// at least its inline size.
pub(crate) fn decode_list_with_memory_budget_by<T: InMemorySize>(
    buf: &mut &[u8],
    memory_budget: usize,
    mut decode: impl FnMut(&mut &[u8]) -> alloy_rlp::Result<T>,
) -> alloy_rlp::Result<Vec<T>> {
    let Header { list, payload_length } = Header::decode(buf)?;
    if !list {
        return Err(alloy_rlp::Error::UnexpectedString)
    }
    // Payload length checked by Header::decode.
    let (mut payload, rest) = buf.split_at(payload_length);

    let mut txs = Vec::with_capacity(estimated_transaction_list_capacity(payload_length));
    let mut total_size = 0usize;

    while !payload.is_empty() {
        let item = decode(&mut payload)?;
        total_size = total_size.saturating_add(item.size().max(size_of::<T>()));

        if total_size > memory_budget {
            break;
        }

        txs.push(item);
    }

    *buf = rest;
    Ok(txs)
}

// Keep this as a conservative hint: small lists stay allocation-free until the first push, while
// large untrusted payloads cannot force an outsized preallocation.
const MIN_TRANSACTION_RLP_SIZE_ESTIMATE: usize = 128;
const MIN_PREALLOCATED_TRANSACTIONS: usize = 4;
const MAX_PREALLOCATED_TRANSACTIONS: usize = 1024;

const fn estimated_transaction_list_capacity(payload_length: usize) -> usize {
    let estimate = payload_length / MIN_TRANSACTION_RLP_SIZE_ESTIMATE;
    if estimate < MIN_PREALLOCATED_TRANSACTIONS {
        0
    } else if estimate > MAX_PREALLOCATED_TRANSACTIONS {
        MAX_PREALLOCATED_TRANSACTIONS
    } else {
        estimate
    }
}

/// Same as [`Transactions`] but this is intended as egress message send from local to _many_ peers.
///
/// The list of transactions is constructed on per-peers basis, but the underlying transaction
/// objects are shared.
#[derive(
    Clone, Debug, PartialEq, Eq, RlpEncodableWrapper, RlpDecodableWrapper, Deref, IntoIterator,
)]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp, 20)]
pub struct SharedTransactions<T = TransactionSigned>(
    /// New transactions for the peer to include in its mempool.
    pub Vec<Arc<T>>,
);

/// A transaction that can be lazily encoded for pool-backed outbound propagation.
pub trait BroadcastPoolTransaction:
    Encodable + TxHashRef + Typed2718 + Send + Sync + 'static
{
}

impl<T> BroadcastPoolTransaction for T where
    T: Encodable + TxHashRef + Typed2718 + Send + Sync + 'static
{
}

/// Shared cached encoding for an outbound transaction.
///
/// This keeps the transaction object and its encoded bytes behind shared references so cloned
/// per-peer messages reuse the same EIP-2718 encoding.
pub struct LazyEncoded<T: ?Sized> {
    value: Arc<T>,
    encoded: Arc<OnceLock<Bytes>>,
}

impl<T: ?Sized> Clone for LazyEncoded<T> {
    fn clone(&self) -> Self {
        Self { value: Arc::clone(&self.value), encoded: Arc::clone(&self.encoded) }
    }
}

impl LazyEncoded<dyn BroadcastPoolTransaction> {
    /// Broadcast a signed transaction using the witness-inclusive hash for frames.
    pub fn from_signed<T: SignedTransaction>(tx: T) -> Self {
        if let Some(frame) = tx.frame_transaction() {
            Self::new(BroadcastFrame { hash: frame.trie_hash(), tx })
        } else {
            Self::new(tx)
        }
    }

    /// Wraps a transaction-like value and lazily caches its encoded bytes.
    pub fn new<T>(value: T) -> Self
    where
        T: BroadcastPoolTransaction,
    {
        let value: Arc<dyn BroadcastPoolTransaction> = Arc::new(value);
        Self { value, encoded: Arc::new(OnceLock::new()) }
    }
}

/// A directly broadcast frame has no pool entry to cache its network hash.
struct BroadcastFrame<T> {
    hash: TxHash,
    tx: T,
}

impl<T> TxHashRef for BroadcastFrame<T> {
    fn tx_hash(&self) -> &TxHash {
        &self.hash
    }
}

impl<T: Typed2718> Typed2718 for BroadcastFrame<T> {
    fn ty(&self) -> u8 {
        self.tx.ty()
    }
}

impl<T: Encodable> Encodable for BroadcastFrame<T> {
    fn encode(&self, out: &mut dyn BufMut) {
        self.tx.encode(out)
    }

    fn length(&self) -> usize {
        self.tx.length()
    }
}

fn network_hash<T: SignedTransaction>(tx: &T) -> TxHash {
    tx.frame_transaction().map_or_else(|| *tx.tx_hash(), Encodable2718::trie_hash)
}

impl<T: Encodable + ?Sized> Encodable for LazyEncoded<T> {
    fn encode(&self, out: &mut dyn BufMut) {
        let encoded = self.encoded.get_or_init(|| self.encode_uncached());
        out.put_slice(encoded);
    }

    fn length(&self) -> usize {
        self.encoded.get_or_init(|| self.encode_uncached()).len()
    }
}

impl<T: Encodable + ?Sized> LazyEncoded<T> {
    fn encode_uncached(&self) -> Bytes {
        alloy_rlp::encode(&self.value).into()
    }
}

impl<T: TxHashRef + ?Sized> TxHashRef for LazyEncoded<T> {
    fn tx_hash(&self) -> &TxHash {
        self.value.tx_hash()
    }
}

impl<T: Typed2718 + ?Sized> Typed2718 for LazyEncoded<T> {
    fn ty(&self) -> u8 {
        self.value.ty()
    }
}

impl<T: ?Sized> Debug for LazyEncoded<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LazyEncoded")
            .field("is_cached", &self.encoded.get().is_some())
            .finish_non_exhaustive()
    }
}

/// A lazily encoded transaction used for pool-backed full transaction propagation.
pub type LazyEncodedTransaction = LazyEncoded<dyn BroadcastPoolTransaction>;

/// Outbound-only full transaction propagation message backed by pool transactions.
///
/// This encodes to the same `Transactions` wire payload as [`SharedTransactions`], but is used by
/// the transaction manager when the source is the pool. Unlike [`SharedTransactions`], it can wrap
/// pool transaction references directly and cache each transaction's encoded bytes across per-peer
/// messages. Queued messages retain the pool-backed value and the shared cached bytes until they
/// are sent.
#[derive(Clone, Debug, Deref, RlpEncodableWrapper)]
pub struct BroadcastPoolTransactions(pub Vec<LazyEncodedTransaction>);

impl BroadcastPoolTransactions {
    /// Returns an iterator over the transaction hashes.
    pub fn iter_hashes(&self) -> impl Iterator<Item = &TxHash> + '_ {
        self.0.iter().map(TxHashRef::tx_hash)
    }
}

/// A wrapper type for all different new pooled transaction types
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NewPooledTransactionHashes {
    /// A list of transaction hashes valid for [66-68)
    Eth66(NewPooledTransactionHashes66),
    /// A list of transaction hashes valid for [68-72)
    ///
    /// Note: it is assumed that the payload is valid (all vectors have the same length)
    Eth68(NewPooledTransactionHashes68),
    /// A list of transaction hashes valid from [72..]
    ///
    /// This extends the eth/68 announcement payload with the `cell_mask` field introduced by
    /// [EIP-8070](https://eips.ethereum.org/EIPS/eip-8070).
    ///
    /// Note: it is assumed that the payload is valid (all vectors have the same length)
    Eth72(NewPooledTransactionHashes72),
}

// === impl NewPooledTransactionHashes ===

impl NewPooledTransactionHashes {
    /// Returns the message [`EthVersion`].
    pub const fn version(&self) -> EthVersion {
        match self {
            Self::Eth66(_) => EthVersion::Eth66,
            Self::Eth68(_) => EthVersion::Eth68,
            Self::Eth72(_) => EthVersion::Eth72,
        }
    }

    /// Returns `true` if the payload is valid for the given version
    pub const fn is_valid_for_version(&self, version: EthVersion) -> bool {
        match self {
            Self::Eth66(_) => {
                matches!(version, EthVersion::Eth67 | EthVersion::Eth66)
            }
            Self::Eth68(_) => {
                matches!(
                    version,
                    EthVersion::Eth68 | EthVersion::Eth69 | EthVersion::Eth70 | EthVersion::Eth71
                )
            }
            Self::Eth72(_) => version.is_eth72_or_newer(),
        }
    }

    /// Returns an iterator over all transaction hashes.
    pub fn iter_hashes(&self) -> impl Iterator<Item = &B256> + '_ {
        match self {
            Self::Eth66(msg) => msg.iter(),
            Self::Eth68(msg) => msg.hashes.iter(),
            Self::Eth72(msg) => msg.hashes.iter(),
        }
    }

    /// Returns an immutable reference to transaction hashes.
    pub const fn hashes(&self) -> &Vec<B256> {
        match self {
            Self::Eth66(msg) => &msg.0,
            Self::Eth68(msg) => &msg.hashes,
            Self::Eth72(msg) => &msg.hashes,
        }
    }

    /// Returns a mutable reference to transaction hashes.
    pub const fn hashes_mut(&mut self) -> &mut Vec<B256> {
        match self {
            Self::Eth66(msg) => &mut msg.0,
            Self::Eth68(msg) => &mut msg.hashes,
            Self::Eth72(msg) => &mut msg.hashes,
        }
    }

    /// Consumes the type and returns all hashes
    pub fn into_hashes(self) -> Vec<B256> {
        match self {
            Self::Eth66(msg) => msg.0,
            Self::Eth68(msg) => msg.hashes,
            Self::Eth72(msg) => msg.hashes,
        }
    }

    /// Returns an iterator over all transaction hashes.
    pub fn into_iter_hashes(self) -> impl Iterator<Item = B256> {
        match self {
            Self::Eth66(msg) => msg.into_iter(),
            Self::Eth68(msg) => msg.hashes.into_iter(),
            Self::Eth72(msg) => msg.hashes.into_iter(),
        }
    }

    /// Shortens the number of hashes in the message, keeping the first `len` hashes and dropping
    /// the rest. If `len` is greater than the number of hashes, this has no effect.
    pub fn truncate(&mut self, len: usize) {
        match self {
            Self::Eth66(msg) => msg.truncate(len),
            Self::Eth68(msg) => {
                msg.types.truncate(len);
                msg.sizes.truncate(len);
                msg.hashes.truncate(len);
            }
            Self::Eth72(msg) => {
                msg.types.truncate(len);
                msg.sizes.truncate(len);
                msg.hashes.truncate(len);
            }
        }
    }

    /// Returns true if the message is empty
    pub const fn is_empty(&self) -> bool {
        match self {
            Self::Eth66(msg) => msg.0.is_empty(),
            Self::Eth68(msg) => msg.hashes.is_empty(),
            Self::Eth72(msg) => msg.hashes.is_empty(),
        }
    }

    /// Returns the number of hashes in the message
    pub const fn len(&self) -> usize {
        match self {
            Self::Eth66(msg) => msg.0.len(),
            Self::Eth68(msg) => msg.hashes.len(),
            Self::Eth72(msg) => msg.hashes.len(),
        }
    }

    /// Returns an immutable reference to the inner type if this is an eth68 announcement.
    pub const fn as_eth72(&self) -> Option<&NewPooledTransactionHashes72> {
        match self {
            Self::Eth66(_) | Self::Eth68(_) => None,
            Self::Eth72(msg) => Some(msg),
        }
    }

    /// Returns a mutable reference to the inner type if this is an eth68 announcement.
    pub const fn as_eth72_mut(&mut self) -> Option<&mut NewPooledTransactionHashes72> {
        match self {
            Self::Eth66(_) | Self::Eth68(_) => None,
            Self::Eth72(msg) => Some(msg),
        }
    }

    /// Returns an immutable reference to the inner type if this is an eth68 announcement.
    pub const fn as_eth68(&self) -> Option<&NewPooledTransactionHashes68> {
        match self {
            Self::Eth66(_) | Self::Eth72(_) => None,
            Self::Eth68(msg) => Some(msg),
        }
    }

    /// Returns a mutable reference to the inner type if this is an eth68 announcement.
    pub const fn as_eth68_mut(&mut self) -> Option<&mut NewPooledTransactionHashes68> {
        match self {
            Self::Eth66(_) | Self::Eth72(_) => None,
            Self::Eth68(msg) => Some(msg),
        }
    }

    /// Returns a mutable reference to the inner type if this is an eth66 announcement.
    pub const fn as_eth66_mut(&mut self) -> Option<&mut NewPooledTransactionHashes66> {
        match self {
            Self::Eth66(msg) => Some(msg),
            Self::Eth68(_) | Self::Eth72(_) => None,
        }
    }

    /// Returns the inner type if this is an eth68 announcement.
    pub fn take_eth68(&mut self) -> Option<NewPooledTransactionHashes68> {
        match self {
            Self::Eth66(_) | Self::Eth72(_) => None,
            Self::Eth68(msg) => Some(mem::take(msg)),
        }
    }

    /// Returns the inner type if this is an eth66 announcement.
    pub fn take_eth66(&mut self) -> Option<NewPooledTransactionHashes66> {
        match self {
            Self::Eth66(msg) => Some(mem::take(msg)),
            Self::Eth68(_) | Self::Eth72(_) => None,
        }
    }
}

impl<N: NetworkPrimitives> From<NewPooledTransactionHashes> for EthMessage<N> {
    fn from(value: NewPooledTransactionHashes) -> Self {
        match value {
            NewPooledTransactionHashes::Eth66(msg) => Self::NewPooledTransactionHashes66(msg),
            NewPooledTransactionHashes::Eth68(msg) => Self::NewPooledTransactionHashes68(msg),
            NewPooledTransactionHashes::Eth72(msg) => Self::NewPooledTransactionHashes72(msg),
        }
    }
}

impl From<NewPooledTransactionHashes66> for NewPooledTransactionHashes {
    fn from(hashes: NewPooledTransactionHashes66) -> Self {
        Self::Eth66(hashes)
    }
}

impl From<NewPooledTransactionHashes68> for NewPooledTransactionHashes {
    fn from(hashes: NewPooledTransactionHashes68) -> Self {
        Self::Eth68(hashes)
    }
}

impl From<NewPooledTransactionHashes72> for NewPooledTransactionHashes {
    fn from(hashes: NewPooledTransactionHashes72) -> Self {
        Self::Eth72(hashes)
    }
}

/// This informs peers of transaction hashes for transactions that have appeared on the network,
/// but have not been included in a block.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    RlpEncodableWrapper,
    RlpDecodableWrapper,
    Default,
    Deref,
    DerefMut,
    IntoIterator,
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub struct NewPooledTransactionHashes66(
    /// Transaction hashes for new transactions that have appeared on the network.
    /// Clients should request the transactions with the given hashes using a
    /// [`GetPooledTransactions`](crate::GetPooledTransactions) message.
    pub Vec<B256>,
);

impl NewPooledTransactionHashes66 {
    /// Returns a new instance with capacity for `capacity` hashes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }
}

impl From<Vec<B256>> for NewPooledTransactionHashes66 {
    fn from(v: Vec<B256>) -> Self {
        Self(v)
    }
}

/// Same as [`NewPooledTransactionHashes66`] but extends that beside the transaction hashes,
/// the node sends the transaction types and their sizes (as defined in EIP-2718) as well.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NewPooledTransactionHashes68 {
    /// Transaction types for new transactions that have appeared on the network.
    ///
    /// ## Note on RLP encoding and decoding
    ///
    /// In the [eth/68 spec](https://eips.ethereum.org/EIPS/eip-5793#specification) this is defined
    /// the following way:
    ///  * `[type_0: B_1, type_1: B_1, ...]`
    ///
    /// This would make it seem like the [`Encodable`] and
    /// [`Decodable`] implementations should directly use a `Vec<u8>` for
    /// encoding and decoding, because it looks like this field should be encoded as a _list_ of
    /// bytes.
    ///
    /// However, [this is implemented in geth as a `[]byte`
    /// type](https://github.com/ethereum/go-ethereum/blob/82d934b1dd80cdd8190803ea9f73ed2c345e2576/eth/protocols/eth/protocol.go#L308-L313),
    /// which [ends up being encoded as a RLP
    /// string](https://github.com/ethereum/go-ethereum/blob/82d934b1dd80cdd8190803ea9f73ed2c345e2576/rlp/encode_test.go#L171-L176),
    /// **not** a RLP list.
    ///
    /// Because of this, we do not directly use the `Vec<u8>` when encoding and decoding, and
    /// instead use the [`Encodable`] and [`Decodable`]
    /// implementations for `&[u8]` instead, which encodes into a RLP string, and expects an RLP
    /// string when decoding.
    pub types: Vec<u8>,
    /// Transaction sizes for new transactions that have appeared on the network.
    pub sizes: Vec<usize>,
    /// Transaction hashes for new transactions that have appeared on the network.
    pub hashes: Vec<B256>,
}

#[cfg(feature = "arbitrary")]
impl proptest::prelude::Arbitrary for NewPooledTransactionHashes68 {
    type Parameters = ();
    fn arbitrary_with(_args: ()) -> Self::Strategy {
        use proptest::{collection::vec, prelude::*};
        // Generate a single random length for all vectors
        let vec_length = any::<usize>().prop_map(|x| x % 100 + 1); // Lengths between 1 and 100

        vec_length
            .prop_flat_map(|len| {
                // Use the generated length to create vectors of TxType, usize, and B256
                let types_vec = vec(
                    proptest_arbitrary_interop::arb::<reth_ethereum_primitives::TxType>()
                        .prop_map(|ty| ty as u8),
                    len..=len,
                );

                // Map the usize values to the range 0..131072(0x20000)
                let sizes_vec = vec(proptest::num::usize::ANY.prop_map(|x| x % 131072), len..=len);
                let hashes_vec = vec(any::<B256>(), len..=len);

                (types_vec, sizes_vec, hashes_vec)
            })
            .prop_map(|(types, sizes, hashes)| Self { types, sizes, hashes })
            .boxed()
    }

    type Strategy = proptest::prelude::BoxedStrategy<Self>;
}

impl NewPooledTransactionHashes68 {
    /// Returns the number of announced hashes.
    pub const fn len(&self) -> usize {
        self.hashes.len()
    }

    /// Returns whether there are no announced hashes.
    pub const fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    /// Returns a new instance with capacity for `capacity` entries.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            types: Vec::with_capacity(capacity),
            sizes: Vec::with_capacity(capacity),
            hashes: Vec::with_capacity(capacity),
        }
    }

    /// Returns an iterator over tx hashes zipped with corresponding metadata.
    pub fn metadata_iter(&self) -> impl Iterator<Item = (&B256, (u8, usize))> {
        self.hashes.iter().zip(self.types.iter().copied().zip(self.sizes.iter().copied()))
    }

    /// Appends a transaction
    pub fn push<T: SignedTransaction>(&mut self, tx: &T) {
        self.hashes.push(network_hash(tx));
        self.sizes.push(tx.encode_2718_len());
        self.types.push(tx.ty());
    }

    /// Appends the provided transactions
    pub fn extend<'a, T: SignedTransaction>(&mut self, txs: impl IntoIterator<Item = &'a T>) {
        for tx in txs {
            self.push(tx);
        }
    }

    /// Shrinks the capacity of the message vectors as much as possible.
    pub fn shrink_to_fit(&mut self) {
        self.hashes.shrink_to_fit();
        self.sizes.shrink_to_fit();
        self.types.shrink_to_fit()
    }

    /// Consumes and appends a transaction
    pub fn with_transaction<T: SignedTransaction>(mut self, tx: &T) -> Self {
        self.push(tx);
        self
    }

    /// Consumes and appends the provided transactions
    pub fn with_transactions<'a, T: SignedTransaction>(
        mut self,
        txs: impl IntoIterator<Item = &'a T>,
    ) -> Self {
        self.extend(txs);
        self
    }
}

impl Encodable for NewPooledTransactionHashes68 {
    fn encode(&self, out: &mut dyn bytes::BufMut) {
        #[derive(RlpEncodable)]
        struct EncodableNewPooledTransactionHashes68<'a> {
            types: &'a [u8],
            sizes: &'a Vec<usize>,
            hashes: &'a Vec<B256>,
        }

        let encodable = EncodableNewPooledTransactionHashes68 {
            types: &self.types[..],
            sizes: &self.sizes,
            hashes: &self.hashes,
        };

        encodable.encode(out);
    }
    fn length(&self) -> usize {
        #[derive(RlpEncodable)]
        struct EncodableNewPooledTransactionHashes68<'a> {
            types: &'a [u8],
            sizes: &'a Vec<usize>,
            hashes: &'a Vec<B256>,
        }

        let encodable = EncodableNewPooledTransactionHashes68 {
            types: &self.types[..],
            sizes: &self.sizes,
            hashes: &self.hashes,
        };

        encodable.length()
    }
}

impl Decodable for NewPooledTransactionHashes68 {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let Header { list, payload_length } = Header::decode(buf)?;
        if !list {
            return Err(alloy_rlp::Error::UnexpectedString)
        }
        // Payload length checked by Header::decode.
        let (mut payload, rest) = buf.split_at(payload_length);
        let (types, sizes, hashes) = decode_pooled_transaction_hashes_payload(&mut payload)?;

        if !payload.is_empty() {
            return Err(alloy_rlp::Error::ListLengthMismatch {
                expected: payload_length,
                got: payload_length - payload.len(),
            })
        }

        ensure_pooled_transaction_hashes_lengths(hashes.len(), types.len(), sizes.len())?;

        *buf = rest;
        Ok(Self { types, sizes, hashes })
    }
}

/// Same as [`NewPooledTransactionHashes68`] but adds the eth/72 `cell_mask` field from
/// [EIP-8070](https://eips.ethereum.org/EIPS/eip-8070).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NewPooledTransactionHashes72 {
    /// Transaction types for new transactions that have appeared on the network.
    ///
    /// ## Note on RLP encoding and decoding
    ///
    /// In the [eth/72 spec](https://eips.ethereum.org/EIPS/eip-8070#specification) this is defined
    /// the following way:
    ///  * `[types: B, [size_0: P, size_1: P, ...], [hash_0: B_32, hash_1: B_32, ...], cell_mask:
    ///    B_16]`
    pub types: Vec<u8>,
    /// Transaction sizes for new transactions that have appeared on the network.
    pub sizes: Vec<usize>,
    /// Transaction hashes for new transactions that have appeared on the network.
    pub hashes: Vec<B256>,
    /// Cell availability mask for blob-carrying transactions announced by this message.
    ///
    /// Per [EIP-8070](https://eips.ethereum.org/EIPS/eip-8070), this is a `B_16`
    /// bitarray over `CELLS_PER_EXT_BLOB`; bit `i` is set when the announcer has column
    /// `i` available for every blob-carrying transaction in the message.
    ///
    /// On the wire this field is always encoded as a 16 byte string, zero-filled when no
    /// type 3 transactions are announced: go-ethereum decodes the mask into a fixed
    /// `[16]byte` and rejects the RLP `nil` encoding the EIP text describes, so the
    /// always-present form is the de facto network format. `None` is equivalent to a zero
    /// mask; decoding additionally accepts the spec's `nil` encoding for compatibility.
    pub cell_mask: Option<B128>,
}

#[cfg(feature = "arbitrary")]
impl proptest::prelude::Arbitrary for NewPooledTransactionHashes72 {
    type Parameters = ();
    fn arbitrary_with(_args: ()) -> Self::Strategy {
        use proptest::{collection::vec, prelude::*};
        // Generate a single random length for all vectors
        let vec_length = any::<usize>().prop_map(|x| x % 100 + 1); // Lengths between 1 and 100

        vec_length
            .prop_flat_map(|len| {
                // Use the generated length to create vectors of TxType, usize, and B256
                let types_vec = vec(
                    proptest_arbitrary_interop::arb::<reth_ethereum_primitives::TxType>()
                        .prop_map(|ty| ty as u8),
                    len..=len,
                );

                // Map the usize values to the range 0..131072(0x20000)
                let sizes_vec = vec(proptest::num::usize::ANY.prop_map(|x| x % 131072), len..=len);
                let hashes_vec = vec(any::<B256>(), len..=len);
                // A zero mask is spelled `None`, so generating `Some(ZERO)` would produce a
                // value that cannot survive its own encoding.
                let cell_mask =
                    any::<Option<B128>>().prop_map(|mask| mask.filter(|mask| !mask.is_zero()));

                (types_vec, sizes_vec, hashes_vec, cell_mask)
            })
            .prop_map(|(types, sizes, hashes, cell_mask)| Self { types, sizes, hashes, cell_mask })
            .boxed()
    }

    type Strategy = proptest::prelude::BoxedStrategy<Self>;
}

impl NewPooledTransactionHashes72 {
    /// Returns the number of announced hashes.
    pub const fn len(&self) -> usize {
        self.hashes.len()
    }

    /// Returns whether there are no announced hashes.
    pub const fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    /// Cell mask advertising availability of every cell.
    ///
    /// Used when announcing blob transactions whose full sidecar is available locally, since
    /// every cell can be computed from the complete blob data.
    pub const ALL_CELLS_MASK: B128 = B128::repeat_byte(0xff);

    /// Returns a new instance with capacity for `capacity` entries and no cell mask.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            types: Vec::with_capacity(capacity),
            sizes: Vec::with_capacity(capacity),
            hashes: Vec::with_capacity(capacity),
            cell_mask: None,
        }
    }

    /// Returns an iterator over tx hashes zipped with corresponding metadata.
    pub fn metadata_iter(&self) -> impl Iterator<Item = (&B256, (u8, usize))> {
        self.hashes.iter().zip(self.types.iter().copied().zip(self.sizes.iter().copied()))
    }

    /// Appends a transaction
    pub fn push<T: SignedTransaction>(&mut self, tx: &T) {
        self.hashes.push(network_hash(tx));
        self.sizes.push(tx.encode_2718_len());
        self.types.push(tx.ty());
        if !tx.is_broadcastable_in_full() {
            self.cell_mask = Some(Self::ALL_CELLS_MASK);
        }
    }

    /// Appends the provided transactions
    pub fn extend<'a, T: SignedTransaction>(&mut self, txs: impl IntoIterator<Item = &'a T>) {
        for tx in txs {
            self.push(tx);
        }
    }

    /// Shrinks the capacity of the message vectors as much as possible.
    pub fn shrink_to_fit(&mut self) {
        self.hashes.shrink_to_fit();
        self.sizes.shrink_to_fit();
        self.types.shrink_to_fit()
    }

    /// Consumes and appends a transaction
    pub fn with_transaction<T: SignedTransaction>(mut self, tx: &T) -> Self {
        self.push(tx);
        self
    }

    /// Consumes and appends the provided transactions
    pub fn with_transactions<'a, T: SignedTransaction>(
        mut self,
        txs: impl IntoIterator<Item = &'a T>,
    ) -> Self {
        self.extend(txs);
        self
    }

    fn payload_length(&self) -> usize {
        self.types.as_slice().length() +
            self.sizes.length() +
            self.hashes.length() +
            self.cell_mask.unwrap_or_default().length()
    }
}

impl Encodable for NewPooledTransactionHashes72 {
    fn encode(&self, out: &mut dyn bytes::BufMut) {
        Header { list: true, payload_length: self.payload_length() }.encode(out);
        self.types.as_slice().encode(out);
        self.sizes.encode(out);
        self.hashes.encode(out);
        // A zero-filled mask when no cells are available, see the `cell_mask` field docs.
        self.cell_mask.unwrap_or_default().encode(out);
    }

    fn length(&self) -> usize {
        Header { list: true, payload_length: self.payload_length() }.length_with_payload()
    }
}

impl Decodable for NewPooledTransactionHashes72 {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let Header { list, payload_length } = Header::decode(buf)?;
        if !list {
            return Err(alloy_rlp::Error::UnexpectedString)
        }
        // Payload length checked by Header::decode.
        let (mut payload, rest) = buf.split_at(payload_length);
        let (types, sizes, hashes) = decode_pooled_transaction_hashes_payload(&mut payload)?;
        let Some(first_byte) = payload.first().copied() else {
            return Err(alloy_rlp::Error::InputTooShort)
        };
        let cell_mask = if first_byte == alloy_rlp::EMPTY_STRING_CODE {
            // The EIP-8070 `nil` encoding, tolerated for compatibility.
            payload = &payload[1..];
            None
        } else {
            // A zero mask is the wire representation of "no cells available", see the
            // `cell_mask` field docs.
            Some(B128::decode(&mut payload)?).filter(|mask| !mask.is_zero())
        };

        if !payload.is_empty() {
            return Err(alloy_rlp::Error::ListLengthMismatch {
                expected: payload_length,
                got: payload_length - payload.len(),
            })
        }

        ensure_pooled_transaction_hashes_lengths(hashes.len(), types.len(), sizes.len())?;

        *buf = rest;
        Ok(Self { types, sizes, hashes, cell_mask })
    }
}

/// Decodes the `types`, `sizes` and `hashes` fields of a `NewPooledTransactionHashes` payload.
///
/// Rejects a payload too short to hold one size and one hash per type, and stops decoding
/// `sizes` at the first entry beyond the number of types.
#[inline]
fn decode_pooled_transaction_hashes_payload(
    payload: &mut &[u8],
) -> alloy_rlp::Result<(Vec<u8>, Vec<usize>, Vec<B256>)> {
    let types = Header::decode_bytes(payload, false)?;
    if types.len().saturating_mul(MIN_ENCODED_ANNOUNCEMENT_LEN) > payload.len() {
        return Err(alloy_rlp::Error::InputTooShort)
    }
    let capacity = types.len().min(NEW_POOLED_TRANSACTION_HASHES_DECODE_CAP);

    // Each size takes at least one byte on the wire but a `usize` in memory, so decoding stops at
    // the first extra entry instead of reading a list longer than `types`.
    let mut sizes = Vec::with_capacity(capacity);
    let mut sizes_payload = Header::decode_bytes(payload, true)?;
    while !sizes_payload.is_empty() {
        if sizes.len() == types.len() {
            return Err(alloy_rlp::Error::Custom("more sizes than transaction types"))
        }
        sizes.push(usize::decode(&mut sizes_payload)?);
    }

    let mut hashes = Vec::with_capacity(capacity);
    decode_append(payload, &mut hashes)?;

    Ok((types.to_vec(), sizes, hashes))
}

#[inline]
const fn ensure_pooled_transaction_hashes_lengths(
    hashes_len: usize,
    types_len: usize,
    sizes_len: usize,
) -> alloy_rlp::Result<()> {
    if hashes_len != types_len {
        return Err(alloy_rlp::Error::ListLengthMismatch { expected: hashes_len, got: types_len })
    }
    if hashes_len != sizes_len {
        return Err(alloy_rlp::Error::ListLengthMismatch { expected: hashes_len, got: sizes_len })
    }

    Ok(())
}

/// Interface for handling mempool message data. Used in various filters in pipelines in
/// `TransactionsManager` and in queries to `TransactionPool`.
pub trait HandleMempoolData {
    /// The announcement contains no entries.
    fn is_empty(&self) -> bool;

    /// Returns the number of entries.
    fn len(&self) -> usize;

    /// Retain only entries for which the hash in the entry satisfies a given predicate.
    fn retain_by_hash(&mut self, f: impl FnMut(&TxHash) -> bool);
}

impl<T: SignedTransaction> HandleMempoolData for Vec<T> {
    fn is_empty(&self) -> bool {
        self.is_empty()
    }

    fn len(&self) -> usize {
        self.len()
    }

    fn retain_by_hash(&mut self, mut f: impl FnMut(&TxHash) -> bool) {
        self.retain(|tx| f(&network_hash(tx)))
    }
}

/// The earliest block, the latest block and hash of the latest block which can be provided.
/// See [BlockRangeUpdate](https://github.com/ethereum/devp2p/blob/master/caps/eth.md#blockrangeupdate-0x11).
#[derive(Clone, Debug, PartialEq, Eq, Default, RlpEncodable, RlpDecodable)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "camelCase"))]
pub struct BlockRangeUpdate {
    /// The earliest block which is available.
    pub earliest: u64,
    /// The latest block which is available.
    pub latest: u64,
    /// Latest available block's hash.
    pub latest_hash: B256,
}

impl InMemorySize for NewPooledTransactionHashes {
    fn size(&self) -> usize {
        match self {
            Self::Eth66(msg) => msg.0.len() * core::mem::size_of::<B256>(),
            Self::Eth68(msg) => {
                msg.types.len() * core::mem::size_of::<u8>() +
                    msg.sizes.len() * core::mem::size_of::<usize>() +
                    msg.hashes.len() * core::mem::size_of::<B256>()
            }
            Self::Eth72(msg) => {
                msg.types.len() * core::mem::size_of::<u8>() +
                    msg.sizes.len() * core::mem::size_of::<usize>() +
                    msg.hashes.len() * core::mem::size_of::<B256>() +
                    core::mem::size_of::<B128>()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{transaction::TxHashRef, Typed2718};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{b256, hex, Bytes, Signature, U256};
    use alloy_rlp::{RlpDecodable, RlpEncodable};
    use proptest::prelude::*;
    use reth_ethereum_primitives::{Transaction, TransactionSigned};
    use std::str::FromStr;

    /// Takes as input a struct / encoded hex message pair, ensuring that we encode to the exact hex
    /// message, and decode to the exact struct.
    fn test_encoding_vector<T: Encodable + Decodable + PartialEq + core::fmt::Debug>(
        input: (T, &[u8]),
    ) {
        let (expected_decoded, expected_encoded) = input;
        let mut encoded = Vec::new();
        expected_decoded.encode(&mut encoded);

        assert_eq!(hex::encode(&encoded), hex::encode(expected_encoded));

        let decoded = T::decode(&mut encoded.as_ref()).unwrap();
        assert_eq!(expected_decoded, decoded);
    }

    fn encoded<T: Encodable>(value: &T) -> Vec<u8> {
        let mut out = Vec::new();
        value.encode(&mut out);
        out
    }

    #[derive(RlpEncodable, RlpDecodable)]
    struct EncodableNewPooledTransactionHashes68 {
        types: Bytes,
        sizes: Vec<usize>,
        hashes: Vec<B256>,
    }

    type NewPooledTransactionHashes68Fields = (Vec<u8>, Vec<usize>, Vec<B256>);

    fn decode_eth68_hashes_derived(
        buf: &mut &[u8],
    ) -> alloy_rlp::Result<NewPooledTransactionHashes68> {
        let encodable = EncodableNewPooledTransactionHashes68::decode(buf)?;
        let msg = NewPooledTransactionHashes68 {
            types: encodable.types.into(),
            sizes: encodable.sizes,
            hashes: encodable.hashes,
        };

        ensure_pooled_transaction_hashes_lengths(
            msg.hashes.len(),
            msg.types.len(),
            msg.sizes.len(),
        )?;

        Ok(msg)
    }

    fn eth68_hash_fields_strategy() -> impl Strategy<Value = NewPooledTransactionHashes68Fields> {
        // Independent lengths almost never match, so half the cases share one length.
        prop_oneof![
            (0usize..128).prop_map(|len| (len, len, len)),
            (0usize..128, 0usize..128, 0usize..128),
        ]
        .prop_flat_map(|(types_len, sizes_len, hashes_len)| {
            (
                proptest::collection::vec(any::<u8>(), types_len),
                proptest::collection::vec(0usize..131_072, sizes_len),
                proptest::collection::vec(any::<B256>(), hashes_len),
            )
        })
    }

    proptest! {
        #[test]
        fn broadcast_pool_transactions_match_shared_transactions_encoding(
            txs in proptest::collection::vec(
                proptest_arbitrary_interop::arb::<TransactionSigned>(),
                0..32,
            )
        ) {
            let shared = SharedTransactions::<TransactionSigned>(
                txs.iter().cloned().map(Arc::new).collect(),
            );
            let broadcast = BroadcastPoolTransactions(
                txs.iter().cloned().map(LazyEncoded::new).collect(),
            );

            prop_assert_eq!(broadcast.length(), shared.length());

            let shared_encoded = encoded(&shared);
            let broadcast_encoded = encoded(&broadcast);
            prop_assert_eq!(&broadcast_encoded, &shared_encoded);

            let broadcast_encoded_cached = encoded(&broadcast);
            prop_assert_eq!(&broadcast_encoded_cached, &shared_encoded);

            let mut shared_bytes = shared_encoded.as_slice();
            let decoded_shared = SharedTransactions::<TransactionSigned>::decode(&mut shared_bytes)
                .expect("shared transactions decode");
            prop_assert!(shared_bytes.is_empty());

            let mut broadcast_bytes = broadcast_encoded.as_slice();
            let decoded_broadcast =
                SharedTransactions::<TransactionSigned>::decode(&mut broadcast_bytes)
                    .expect("broadcast pool transactions decode as shared transactions");
            prop_assert!(broadcast_bytes.is_empty());

            prop_assert_eq!(decoded_broadcast, decoded_shared);
        }

        #[test]
        fn eth_68_handrolled_decode_matches_derived_implementation(
            (types, sizes, hashes) in eth68_hash_fields_strategy()
        ) {
            let lengths_match = types.len() == sizes.len() && sizes.len() == hashes.len();
            let encodable = EncodableNewPooledTransactionHashes68 {
                types: Bytes::from(types),
                sizes,
                hashes,
            };
            let encoded = encoded(&encodable);

            let mut derived_buf = encoded.as_slice();
            let derived = decode_eth68_hashes_derived(&mut derived_buf);

            let mut handrolled_buf = encoded.as_slice();
            let handrolled = NewPooledTransactionHashes68::decode(&mut handrolled_buf);

            // The hand-rolled decoder stops early on malformed lengths, so only success must match.
            prop_assert_eq!(handrolled.as_ref().ok(), derived.as_ref().ok());
            prop_assert_eq!(handrolled.is_ok(), lengths_match);
            if handrolled.is_ok() {
                prop_assert!(derived_buf.is_empty());
                prop_assert!(handrolled_buf.is_empty());
            }
        }
    }

    #[test]
    fn can_return_latest_block() {
        let mut blocks = NewBlockHashes(vec![BlockHashNumber { hash: B256::random(), number: 0 }]);
        let latest = blocks.latest().unwrap();
        assert_eq!(latest.number, 0);

        blocks.push(BlockHashNumber { hash: B256::random(), number: 100 });
        blocks.push(BlockHashNumber { hash: B256::random(), number: 2 });
        let latest = blocks.latest().unwrap();
        assert_eq!(latest.number, 100);
    }

    #[test]
    fn eth_68_tx_hash_roundtrip() {
        let vectors = vec![
            (
                NewPooledTransactionHashes68 { types: vec![], sizes: vec![], hashes: vec![] },
                &hex!("c380c0c0")[..],
            ),
            (
                NewPooledTransactionHashes68 {
                    types: vec![0x00],
                    sizes: vec![0x00],
                    hashes: vec![
                        B256::ZERO,
                    ],
                },
                &hex!(
                    "e500c180e1a00000000000000000000000000000000000000000000000000000000000000000"
                )[..],
            ),
            (
                NewPooledTransactionHashes68 {
                    types: vec![0x00, 0x00],
                    sizes: vec![0x00, 0x00],
                    hashes: vec![
                        B256::ZERO,
                        B256::ZERO,
                    ],
                },
                &hex!(
                    "f84a820000c28080f842a00000000000000000000000000000000000000000000000000000000000000000a00000000000000000000000000000000000000000000000000000000000000000"
                )[..],
            ),
            (
                NewPooledTransactionHashes68 {
                    types: vec![0x02],
                    sizes: vec![0xb6],
                    hashes: vec![
                        b256!("0xfecbed04c7b88d8e7221a0a3f5dc33f220212347fc167459ea5cc9c3eb4c1124"),
                    ],
                },
                &hex!(
                    "e602c281b6e1a0fecbed04c7b88d8e7221a0a3f5dc33f220212347fc167459ea5cc9c3eb4c1124"
                )[..],
            ),
            (
                NewPooledTransactionHashes68 {
                    types: vec![0xff, 0xff],
                    sizes: vec![0xffffffff, 0xffffffff],
                    hashes: vec![
                        B256::repeat_byte(0xff),
                        B256::repeat_byte(0xff),
                    ],
                },
                &hex!(
                    "f85282ffffca84ffffffff84fffffffff842a0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffa0ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                )[..],
            ),
            (
                NewPooledTransactionHashes68 {
                    types: vec![0xff, 0xff],
                    sizes: vec![0xffffffff, 0xffffffff],
                    hashes: vec![
                        b256!("0xbeefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafe"),
                        b256!("0xbeefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafe"),
                    ],
                },
                &hex!(
                    "f85282ffffca84ffffffff84fffffffff842a0beefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafea0beefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafebeefcafe"
                )[..],
            ),
            (
                NewPooledTransactionHashes68 {
                    types: vec![0x10, 0x10],
                    sizes: vec![0xdeadc0de, 0xdeadc0de],
                    hashes: vec![
                        b256!("0x3b9aca00f0671c9a2a1b817a0a78d3fe0c0f776cccb2a8c3c1b412a4f4e4d4e2"),
                        b256!("0x3b9aca00f0671c9a2a1b817a0a78d3fe0c0f776cccb2a8c3c1b412a4f4e4d4e2"),
                    ],
                },
                &hex!(
                    "f852821010ca84deadc0de84deadc0def842a03b9aca00f0671c9a2a1b817a0a78d3fe0c0f776cccb2a8c3c1b412a4f4e4d4e2a03b9aca00f0671c9a2a1b817a0a78d3fe0c0f776cccb2a8c3c1b412a4f4e4d4e2"
                )[..],
            ),
            (
                NewPooledTransactionHashes68 {
                    types: vec![0x6f, 0x6f],
                    sizes: vec![0x7fffffff, 0x7fffffff],
                    hashes: vec![
                        B256::with_last_byte(2),
                        B256::with_last_byte(2),
                    ],
                },
                &hex!(
                    "f852826f6fca847fffffff847ffffffff842a00000000000000000000000000000000000000000000000000000000000000002a00000000000000000000000000000000000000000000000000000000000000002"
                )[..],
            ),
        ];

        for vector in vectors {
            test_encoding_vector(vector);
        }
    }

    #[test]
    fn eth_72_zero_cell_mask_decodes_as_none() {
        // The wire cannot tell a zero mask from an absent one, so `None` is the only
        // representation that survives a round trip.
        let zero = NewPooledTransactionHashes72 {
            types: vec![],
            sizes: vec![],
            hashes: vec![],
            cell_mask: Some(B128::ZERO),
        };

        let mut encoded = Vec::new();
        zero.encode(&mut encoded);

        let decoded = NewPooledTransactionHashes72::decode(&mut &encoded[..]).unwrap();

        assert_eq!(decoded.cell_mask, None);
        assert_eq!(encoded, hex!("d480c0c09000000000000000000000000000000000"));
    }

    #[test]
    fn eth_72_tx_hash_roundtrip() {
        let vectors = vec![
            // `None` is always encoded as a zero-filled 16 byte mask, matching go-ethereum's
            // non-optional `[16]byte` field.
            (
                NewPooledTransactionHashes72 {
                    types: vec![],
                    sizes: vec![],
                    hashes: vec![],
                    cell_mask: None,
                },
                &hex!("d480c0c09000000000000000000000000000000000")[..],
            ),
            (
                NewPooledTransactionHashes72 {
                    types: vec![],
                    sizes: vec![],
                    hashes: vec![],
                    cell_mask: Some(B128::repeat_byte(0x11)),
                },
                &hex!("d480c0c09011111111111111111111111111111111")[..],
            ),
        ];

        for vector in vectors {
            test_encoding_vector(vector);
        }
    }

    #[test]
    fn eth_72_decodes_spec_nil_cell_mask() {
        // The EIP-8070 text encodes an absent mask as the RLP empty string; decoding stays
        // lenient even though reth never produces this form.
        let encoded = hex!("c480c0c080");

        let decoded = NewPooledTransactionHashes72::decode(&mut encoded.as_ref()).unwrap();

        assert_eq!(decoded.cell_mask, None);
    }

    #[test]
    fn eth_72_rejects_missing_cell_mask() {
        let encoded_eth68_payload = hex!("c380c0c0");

        let result = NewPooledTransactionHashes72::decode(&mut encoded_eth68_payload.as_ref());

        assert!(matches!(result, Err(alloy_rlp::Error::InputTooShort)));
    }

    fn signed_transaction() -> impl SignedTransaction {
        TransactionSigned::new_unhashed(
            Transaction::Legacy(Default::default()),
            Signature::new(
                U256::from_str(
                    "0x64b1702d9298fee62dfeccc57d322a463ad55ca201256d01f62b45b2e1c21c12",
                )
                .unwrap(),
                U256::from_str(
                    "0x64b1702d9298fee62dfeccc57d322a463ad55ca201256d01f62b45b2e1c21c10",
                )
                .unwrap(),
                false,
            ),
        )
    }

    #[test]
    fn test_pooled_tx_hashes_68_push() {
        let tx = signed_transaction();
        let mut tx_hashes =
            NewPooledTransactionHashes68 { types: vec![], sizes: vec![], hashes: vec![] };
        tx_hashes.push(&tx);
        assert_eq!(tx_hashes.types.len(), 1);
        assert_eq!(tx_hashes.sizes.len(), 1);
        assert_eq!(tx_hashes.hashes.len(), 1);
        assert_eq!(tx_hashes.types[0], tx.ty());
        assert_eq!(tx_hashes.sizes[0], tx.encode_2718_len());
        assert_eq!(tx_hashes.hashes[0], *tx.tx_hash());
    }

    #[test]
    fn test_pooled_tx_hashes_68_extend() {
        let tx = signed_transaction();
        let txs = vec![tx.clone(), tx.clone()];
        let mut tx_hashes =
            NewPooledTransactionHashes68 { types: vec![], sizes: vec![], hashes: vec![] };
        tx_hashes.extend(&txs);
        assert_eq!(tx_hashes.types.len(), 2);
        assert_eq!(tx_hashes.sizes.len(), 2);
        assert_eq!(tx_hashes.hashes.len(), 2);
        assert_eq!(tx_hashes.types[0], tx.ty());
        assert_eq!(tx_hashes.sizes[0], tx.encode_2718_len());
        assert_eq!(tx_hashes.hashes[0], *tx.tx_hash());
        assert_eq!(tx_hashes.types[1], tx.ty());
        assert_eq!(tx_hashes.sizes[1], tx.encode_2718_len());
        assert_eq!(tx_hashes.hashes[1], *tx.tx_hash());
    }

    #[test]
    fn test_pooled_tx_hashes_68_with_transaction() {
        let tx = signed_transaction();
        let tx_hashes =
            NewPooledTransactionHashes68 { types: vec![], sizes: vec![], hashes: vec![] }
                .with_transaction(&tx);
        assert_eq!(tx_hashes.types.len(), 1);
        assert_eq!(tx_hashes.sizes.len(), 1);
        assert_eq!(tx_hashes.hashes.len(), 1);
        assert_eq!(tx_hashes.types[0], tx.ty());
        assert_eq!(tx_hashes.sizes[0], tx.encode_2718_len());
        assert_eq!(tx_hashes.hashes[0], *tx.tx_hash());
    }

    #[test]
    fn test_pooled_tx_hashes_68_with_transactions() {
        let tx = signed_transaction();
        let txs = vec![tx.clone(), tx.clone()];
        let tx_hashes =
            NewPooledTransactionHashes68 { types: vec![], sizes: vec![], hashes: vec![] }
                .with_transactions(&txs);
        assert_eq!(tx_hashes.types.len(), 2);
        assert_eq!(tx_hashes.sizes.len(), 2);
        assert_eq!(tx_hashes.hashes.len(), 2);
        assert_eq!(tx_hashes.types[0], tx.ty());
        assert_eq!(tx_hashes.sizes[0], tx.encode_2718_len());
        assert_eq!(tx_hashes.hashes[0], *tx.tx_hash());
        assert_eq!(tx_hashes.types[1], tx.ty());
        assert_eq!(tx_hashes.sizes[1], tx.encode_2718_len());
        assert_eq!(tx_hashes.hashes[1], *tx.tx_hash());
    }

    #[test]
    fn eth_68_stops_decoding_sizes_beyond_types() {
        let encoded = encoded(&EncodableNewPooledTransactionHashes68 {
            types: Bytes::from_static(&[0x02]),
            sizes: vec![0; 1024],
            hashes: vec![B256::ZERO],
        });

        let result = NewPooledTransactionHashes68::decode(&mut encoded.as_slice());

        assert_eq!(result, Err(alloy_rlp::Error::Custom("more sizes than transaction types")));
    }

    #[test]
    fn eth_68_types_need_room_for_sizes_and_hashes() {
        let too_short = encoded(&EncodableNewPooledTransactionHashes68 {
            types: Bytes::from_static(&[0x02; 4]),
            sizes: vec![],
            hashes: vec![],
        });

        let result = NewPooledTransactionHashes68::decode(&mut too_short.as_slice());

        assert_eq!(result, Err(alloy_rlp::Error::InputTooShort));

        // One-byte sizes leave the smallest room per entry that a valid announcement can have.
        let eth68 = NewPooledTransactionHashes68 {
            types: vec![0x02; 8],
            sizes: vec![0; 8],
            hashes: vec![B256::ZERO; 8],
        };
        let decoded = NewPooledTransactionHashes68::decode(&mut encoded(&eth68).as_slice());
        assert_eq!(decoded, Ok(eth68.clone()));

        let eth72 = NewPooledTransactionHashes72 {
            types: eth68.types,
            sizes: eth68.sizes,
            hashes: eth68.hashes,
            cell_mask: None,
        };
        let decoded = NewPooledTransactionHashes72::decode(&mut encoded(&eth72).as_slice());
        assert_eq!(decoded, Ok(eth72));
    }

    #[test]
    fn decode_with_memory_budget_charges_inline_size() {
        // An empty `Vec` reports no memory, below its inline size, like types that only count the
        // active variant.
        let tx = Vec::<u64>::new();
        assert!(tx.size() < size_of::<Vec<u64>>());

        let budget = 4 * size_of::<Vec<u64>>() + 1;
        let encoded = encoded(&Transactions(vec![tx; 16]));
        let decoded =
            Transactions::<Vec<u64>>::decode_with_memory_budget(&mut encoded.as_slice(), budget)
                .unwrap();
        assert_eq!(decoded.0.len(), budget / size_of::<Vec<u64>>());
    }
}
