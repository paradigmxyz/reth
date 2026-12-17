//! Packet encoding: header masking, the three packet kinds and their size rules.
//!
//! See the [packet encoding section](https://github.com/ethereum/devp2p/blob/master/discv5/discv5-wire.md#packet-encoding)
//! of the specification.

use super::{
    crypto::{
        CryptoError, HandshakeProof, Session, EPHEMERAL_PUBKEY_SIZE, GCM_TAG_SIZE,
        ID_SIGNATURE_SIZE,
    },
    message::Message,
};
use aes::{cipher::KeyInit, Aes128};
use alloy_rlp::Encodable;
use ctr::{
    cipher::{InnerIvInit, StreamCipher},
    Ctr128BE,
};
use enr::{Enr, NodeId};
use secp256k1::SecretKey;
use std::fmt;

/// Maximum size of a discv5 packet.
pub const MAX_PACKET_SIZE: usize = 1280;

/// Minimum size of a discv5 packet, the size of a WHOAREYOU packet.
pub const MIN_PACKET_SIZE: usize = 63;

/// Size of the random masking IV that starts every packet.
pub const MASKING_IV_SIZE: usize = 16;

/// Size of the static header: `protocol-id || version || flag || nonce || authdata-size`.
pub const STATIC_HEADER_SIZE: usize = 23;

/// Maximum size of a message plaintext (message type byte plus RLP list) that fits an ordinary
/// message packet.
pub const MAX_MESSAGE_SIZE: usize =
    MAX_PACKET_SIZE - HEADER_PREFIX_SIZE - MESSAGE_AUTHDATA_SIZE - GCM_TAG_SIZE;

/// The 96-bit nonce of a message packet, also the AES-GCM nonce of its message.
pub type MessageNonce = [u8; 12];

/// The random identity challenge of a WHOAREYOU packet.
pub type IdNonce = [u8; 16];

/// Protocol identifier at the start of the static header.
const PROTOCOL_ID: &[u8; 6] = b"discv5";

/// Protocol version 0x0001, big-endian.
const PROTOCOL_VERSION: [u8; 2] = [0, 1];

/// Flag of ordinary message packets.
const FLAG_MESSAGE: u8 = 0;

/// Flag of WHOAREYOU packets.
const FLAG_WHOAREYOU: u8 = 1;

/// Flag of handshake message packets.
const FLAG_HANDSHAKE: u8 = 2;

/// Size of the masking IV plus the static header.
const HEADER_PREFIX_SIZE: usize = MASKING_IV_SIZE + STATIC_HEADER_SIZE;

/// Authdata size of message packets: `src-id`.
const MESSAGE_AUTHDATA_SIZE: usize = 32;

/// Authdata size of WHOAREYOU packets: `id-nonce || enr-seq`.
const WHOAREYOU_AUTHDATA_SIZE: usize = 24;

/// Size of the fixed part of the handshake authdata: `src-id || sig-size || eph-key-size`.
const HANDSHAKE_AUTHDATA_HEAD_SIZE: usize = 34;

/// Size of the challenge data: `masking-iv || static-header || authdata` of a WHOAREYOU packet.
const CHALLENGE_DATA_SIZE: usize = HEADER_PREFIX_SIZE + WHOAREYOU_AUTHDATA_SIZE;

/// Size of the random payload of packets sent to provoke a WHOAREYOU, as in geth.
const RANDOM_PAYLOAD_SIZE: usize = 20;

/// The AES-128-CTR header masking key of one destination node, `dest-id[:16]`.
///
/// Create it once for the local node to decode received packets, and once per remote node to
/// encode packets for it, so the AES key schedule is not recomputed per packet.
#[derive(Clone)]
pub struct HeaderMask(Aes128);

impl HeaderMask {
    /// Creates the header mask of packets sent to `node_id`.
    pub fn new(node_id: &NodeId) -> Self {
        let raw = node_id.raw();
        let mut key = [0; 16];
        key.copy_from_slice(&raw[..16]);
        Self(Aes128::new(&key.into()))
    }

    /// Returns the masking keystream for a packet with masking IV `iv`.
    fn keystream(&self, iv: &[u8; MASKING_IV_SIZE]) -> Ctr128BE<&Aes128> {
        Ctr128BE::from_core(InnerIvInit::inner_iv_init(&self.0, iv.into()))
    }

    /// Masks the header of the packet at the start of `packet`, which spans the masking IV, static
    /// header and authdata.
    fn mask_header(&self, packet: &mut [u8]) {
        let (iv, header) = packet.split_at_mut(MASKING_IV_SIZE);
        let mut iv_bytes = [0; MASKING_IV_SIZE];
        iv_bytes.copy_from_slice(iv);
        self.keystream(&iv_bytes).apply_keystream(header);
    }
}

impl fmt::Debug for HeaderMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeaderMask").finish_non_exhaustive()
    }
}

/// A decoded packet, borrowing the datagram it was decoded from.
///
/// For message and handshake packets, decrypt the message with
/// [`Session::decrypt_in_place`]`(&packet.nonce, packet.authenticated_data, packet.ciphertext)`.
#[derive(Debug)]
pub struct Packet<'a> {
    /// The packet's message nonce. For WHOAREYOU packets, the nonce of the message packet that
    /// triggered the challenge.
    pub nonce: MessageNonce,
    /// The kind of packet and its authdata.
    pub kind: PacketKind<'a>,
    /// The message's AES-GCM associated data: `masking-iv || static-header || authdata`, with the
    /// header unmasked.
    pub authenticated_data: &'a [u8],
    /// The encrypted message including its authentication tag. Empty for WHOAREYOU packets,
    /// at least [`GCM_TAG_SIZE`] bytes otherwise.
    pub ciphertext: &'a mut [u8],
}

/// The kind of a decoded [`Packet`] and its authdata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketKind<'a> {
    /// An ordinary message packet.
    Message {
        /// Node id of the sender.
        src_id: NodeId,
    },
    /// A WHOAREYOU handshake challenge.
    WhoAreYou {
        /// The random identity challenge.
        id_nonce: IdNonce,
        /// The highest ENR sequence number of the local node known to the sender, zero if it has
        /// no record.
        enr_seq: u64,
        /// The challenge data, input of [`Session::initiator`].
        challenge_data: ChallengeData,
    },
    /// A handshake message packet, answering a WHOAREYOU challenge.
    Handshake {
        /// Node id of the sender.
        src_id: NodeId,
        /// The raw `id-signature`, verified by [`Session::recipient`].
        id_signature: &'a [u8],
        /// The raw ephemeral public key, parsed by [`Session::recipient`].
        ephemeral_pubkey: &'a [u8],
        /// The sender's raw RLP encoded node record, `None` if the packet carries no record. Not
        /// decoded or verified.
        record: Option<&'a [u8]>,
    },
}

/// The challenge data of a WHOAREYOU packet, `masking-iv || static-header || authdata`.
///
/// Both sides of the handshake feed it into the key derivation and the identity proof: the
/// recipient keeps the value returned by [`encode_whoareyou_packet`], the initiator takes it from
/// [`PacketKind::WhoAreYou`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ChallengeData(pub(crate) [u8; CHALLENGE_DATA_SIZE]);

impl ChallengeData {
    /// Returns the raw challenge data.
    pub const fn as_bytes(&self) -> &[u8; CHALLENGE_DATA_SIZE] {
        &self.0
    }
}

impl fmt::Debug for ChallengeData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChallengeData({})", alloy_primitives::hex::encode(self.0))
    }
}

/// Errors of packet decoding and encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PacketError {
    /// The datagram is not a discv5 packet: it is shorter than [`MIN_PACKET_SIZE`] or its
    /// unmasked protocol id or version does not match. The datagram was not modified.
    #[error("not a discv5 packet")]
    Unrecognized,
    /// The packet exceeds [`MAX_PACKET_SIZE`].
    #[error("packet of {0} bytes exceeds the maximum packet size")]
    TooLarge(usize),
    /// The header flag is not a known packet kind.
    #[error("invalid packet flag {0}")]
    InvalidFlag(u8),
    /// The authdata size is invalid for the packet kind or exceeds the packet.
    #[error("invalid authdata size {size} for packet flag {flag}")]
    InvalidAuthDataSize {
        /// The header flag.
        flag: u8,
        /// The declared authdata size.
        size: u16,
    },
    /// The signature and key sizes of a handshake packet exceed its authdata.
    #[error("handshake signature size {sig_size} and key size {key_size} exceed the authdata")]
    InvalidHandshakeSizes {
        /// The declared signature size.
        sig_size: u8,
        /// The declared ephemeral key size.
        key_size: u8,
    },
    /// A message or handshake packet is too short to hold an authentication tag.
    #[error("packet message shorter than the authentication tag")]
    MessageTooShort,
    /// A WHOAREYOU packet carries a message.
    #[error("WHOAREYOU packet with message data")]
    UnexpectedMessage,
    /// Encrypting the message failed.
    #[error(transparent)]
    Crypto(#[from] CryptoError),
}

/// Decodes a packet received by the local node, unmasking its header in place.
///
/// `local_mask` is the [`HeaderMask`] of the local node id. The returned [`Packet`] borrows the
/// datagram; decoding allocates nothing.
///
/// Returns [`PacketError::Unrecognized`] for datagrams that are not discv5 packets, and leaves
/// them byte-for-byte unmodified so that they can be passed on to discv4, which shares the UDP
/// socket.
pub fn decode_packet<'a>(
    local_mask: &HeaderMask,
    datagram: &'a mut [u8],
) -> Result<Packet<'a>, PacketError> {
    if datagram.len() < MIN_PACKET_SIZE {
        return Err(PacketError::Unrecognized)
    }

    // Unmask a copy of the static header so the datagram stays untouched until it is known to be
    // a well-formed discv5 packet.
    let mut iv = [0; MASKING_IV_SIZE];
    iv.copy_from_slice(&datagram[..MASKING_IV_SIZE]);
    let mut keystream = local_mask.keystream(&iv);
    let mut static_header = [0; STATIC_HEADER_SIZE];
    static_header.copy_from_slice(&datagram[MASKING_IV_SIZE..HEADER_PREFIX_SIZE]);
    keystream.apply_keystream(&mut static_header);

    if &static_header[..6] != PROTOCOL_ID || static_header[6..8] != PROTOCOL_VERSION {
        return Err(PacketError::Unrecognized)
    }
    if datagram.len() > MAX_PACKET_SIZE {
        return Err(PacketError::TooLarge(datagram.len()))
    }

    let flag = static_header[8];
    let mut nonce = MessageNonce::default();
    nonce.copy_from_slice(&static_header[9..21]);
    let authdata_size = u16::from_be_bytes([static_header[21], static_header[22]]);
    let invalid_size = PacketError::InvalidAuthDataSize { flag, size: authdata_size };
    let authdata_len = usize::from(authdata_size);
    let size_ok = match flag {
        FLAG_MESSAGE => authdata_len == MESSAGE_AUTHDATA_SIZE,
        FLAG_WHOAREYOU => authdata_len == WHOAREYOU_AUTHDATA_SIZE,
        FLAG_HANDSHAKE => authdata_len >= HANDSHAKE_AUTHDATA_HEAD_SIZE,
        _ => return Err(PacketError::InvalidFlag(flag)),
    };
    let header_len = HEADER_PREFIX_SIZE + authdata_len;
    if !size_ok || header_len > datagram.len() {
        return Err(invalid_size)
    }
    let message_len = datagram.len() - header_len;
    if flag == FLAG_WHOAREYOU {
        if message_len != 0 {
            return Err(PacketError::UnexpectedMessage)
        }
    } else if message_len < GCM_TAG_SIZE {
        return Err(PacketError::MessageTooShort)
    }

    datagram[MASKING_IV_SIZE..HEADER_PREFIX_SIZE].copy_from_slice(&static_header);
    let (header, ciphertext) = datagram.split_at_mut(header_len);
    keystream.apply_keystream(&mut header[HEADER_PREFIX_SIZE..]);
    let header = &*header;
    let authdata = &header[HEADER_PREFIX_SIZE..];

    let kind = match flag {
        FLAG_MESSAGE => PacketKind::Message { src_id: node_id(authdata) },
        FLAG_WHOAREYOU => {
            let mut id_nonce = IdNonce::default();
            id_nonce.copy_from_slice(&authdata[..16]);
            let mut enr_seq = [0; 8];
            enr_seq.copy_from_slice(&authdata[16..]);
            let mut challenge_data = [0; CHALLENGE_DATA_SIZE];
            challenge_data.copy_from_slice(header);
            PacketKind::WhoAreYou {
                id_nonce,
                enr_seq: u64::from_be_bytes(enr_seq),
                challenge_data: ChallengeData(challenge_data),
            }
        }
        _ => {
            let sig_size = authdata[32];
            let key_size = authdata[33];
            let rest = &authdata[HANDSHAKE_AUTHDATA_HEAD_SIZE..];
            let key_end = usize::from(sig_size) + usize::from(key_size);
            if key_end > rest.len() {
                return Err(PacketError::InvalidHandshakeSizes { sig_size, key_size })
            }
            let (id_signature, rest) = rest.split_at(usize::from(sig_size));
            let (ephemeral_pubkey, record) = rest.split_at(usize::from(key_size));
            PacketKind::Handshake {
                src_id: node_id(authdata),
                id_signature,
                ephemeral_pubkey,
                record: (!record.is_empty()).then_some(record),
            }
        }
    };

    Ok(Packet { nonce, kind, authenticated_data: header, ciphertext })
}

/// Appends an ordinary message packet carrying `message`, encrypted with `session`, to `out`.
///
/// `dest_mask` is the [`HeaderMask`] of the destination node, `src_id` the local node id. Returns
/// the packet's nonce, which a WHOAREYOU reply references.
///
/// Returns [`PacketError::TooLarge`] without writing anything if the packet would exceed
/// [`MAX_PACKET_SIZE`], i.e. if the message exceeds [`MAX_MESSAGE_SIZE`].
pub fn encode_message_packet(
    out: &mut Vec<u8>,
    dest_mask: &HeaderMask,
    src_id: &NodeId,
    session: &mut Session,
    message: &Message<'_>,
) -> Result<MessageNonce, PacketError> {
    let nonce = session.next_nonce();
    encode_encrypted_packet(
        out,
        dest_mask,
        &rand::random(),
        FLAG_MESSAGE,
        &nonce,
        &[&src_id.raw()],
        session,
        message,
    )?;
    Ok(nonce)
}

/// Appends a WHOAREYOU packet answering the message packet with nonce `request_nonce` to `out`.
///
/// `dest_mask` is the [`HeaderMask`] of the destination node, `enr_seq` the sequence number of
/// its record known locally, zero if none. Generates a random `id-nonce` and returns the
/// challenge data, which [`Session::recipient`] needs to complete the handshake.
pub fn encode_whoareyou_packet(
    out: &mut Vec<u8>,
    dest_mask: &HeaderMask,
    request_nonce: &MessageNonce,
    enr_seq: u64,
) -> ChallengeData {
    let (iv, id_nonce) = rand::random::<([u8; MASKING_IV_SIZE], IdNonce)>();
    encode_whoareyou_packet_with(out, dest_mask, &iv, request_nonce, &id_nonce, enr_seq)
}

/// Appends a handshake message packet carrying `message` to `out`.
///
/// `session` and `proof` are the result of [`Session::initiator`]. `record` is the local node
/// record, to be included if the `enr-seq` of the WHOAREYOU challenge is lower than its sequence
/// number. Returns the packet's nonce.
///
/// Returns [`PacketError::TooLarge`] without writing anything if the packet would exceed
/// [`MAX_PACKET_SIZE`].
pub fn encode_handshake_packet(
    out: &mut Vec<u8>,
    dest_mask: &HeaderMask,
    src_id: &NodeId,
    session: &mut Session,
    proof: &HandshakeProof,
    record: Option<&Enr<SecretKey>>,
    message: &Message<'_>,
) -> Result<MessageNonce, PacketError> {
    let nonce = session.next_nonce();
    encode_handshake_packet_with(
        out,
        dest_mask,
        &rand::random(),
        &nonce,
        src_id,
        session,
        proof,
        record,
        message,
    )?;
    Ok(nonce)
}

/// Appends an ordinary message packet with a random payload to `out`.
///
/// Sent instead of a message when there is no session with the destination node, to provoke a
/// WHOAREYOU challenge. Returns the packet's random nonce, which the WHOAREYOU reply references.
pub fn encode_random_packet(
    out: &mut Vec<u8>,
    dest_mask: &HeaderMask,
    src_id: &NodeId,
) -> MessageNonce {
    let (nonce, iv, payload) =
        rand::random::<(MessageNonce, [u8; MASKING_IV_SIZE], [u8; RANDOM_PAYLOAD_SIZE])>();
    let start = out.len();
    write_header(out, &iv, FLAG_MESSAGE, &nonce, &[&src_id.raw()]);
    dest_mask.mask_header(&mut out[start..]);
    out.extend_from_slice(&payload);
    nonce
}

/// [`encode_whoareyou_packet`] with a caller-chosen masking IV and `id-nonce`.
fn encode_whoareyou_packet_with(
    out: &mut Vec<u8>,
    dest_mask: &HeaderMask,
    iv: &[u8; MASKING_IV_SIZE],
    request_nonce: &MessageNonce,
    id_nonce: &IdNonce,
    enr_seq: u64,
) -> ChallengeData {
    let start = out.len();
    write_header(out, iv, FLAG_WHOAREYOU, request_nonce, &[id_nonce, &enr_seq.to_be_bytes()]);
    let mut challenge_data = [0; CHALLENGE_DATA_SIZE];
    challenge_data.copy_from_slice(&out[start..]);
    dest_mask.mask_header(&mut out[start..]);
    ChallengeData(challenge_data)
}

/// [`encode_handshake_packet`] with a caller-chosen masking IV and nonce.
#[expect(clippy::too_many_arguments)]
fn encode_handshake_packet_with(
    out: &mut Vec<u8>,
    dest_mask: &HeaderMask,
    iv: &[u8; MASKING_IV_SIZE],
    nonce: &MessageNonce,
    src_id: &NodeId,
    session: &Session,
    proof: &HandshakeProof,
    record: Option<&Enr<SecretKey>>,
    message: &Message<'_>,
) -> Result<(), PacketError> {
    // The record is written into a stack buffer so the authdata can be passed as slices. Records
    // are at most 300 bytes, so the buffer only overflows for packets that are too large anyway.
    let mut record_buf = [0; MAX_PACKET_SIZE];
    let record_len = record.map_or(0, Encodable::length);
    if record_len > MAX_PACKET_SIZE {
        let packet_len = HEADER_PREFIX_SIZE +
            HANDSHAKE_AUTHDATA_HEAD_SIZE +
            ID_SIGNATURE_SIZE +
            EPHEMERAL_PUBKEY_SIZE +
            record_len +
            message.encoded_len() +
            GCM_TAG_SIZE;
        return Err(PacketError::TooLarge(packet_len))
    }
    if let Some(record) = record {
        record.encode(&mut &mut record_buf[..record_len]);
    }
    let sizes = [ID_SIGNATURE_SIZE as u8, EPHEMERAL_PUBKEY_SIZE as u8];
    encode_encrypted_packet(
        out,
        dest_mask,
        iv,
        FLAG_HANDSHAKE,
        nonce,
        &[
            &src_id.raw(),
            &sizes,
            &proof.id_signature,
            &proof.ephemeral_pubkey,
            &record_buf[..record_len],
        ],
        session,
        message,
    )
}

/// Appends a message or handshake packet with the given authdata and encrypted `message` to
/// `out`, writing nothing if the packet would exceed [`MAX_PACKET_SIZE`].
#[expect(clippy::too_many_arguments)]
fn encode_encrypted_packet(
    out: &mut Vec<u8>,
    dest_mask: &HeaderMask,
    iv: &[u8; MASKING_IV_SIZE],
    flag: u8,
    nonce: &MessageNonce,
    authdata: &[&[u8]],
    session: &Session,
    message: &Message<'_>,
) -> Result<(), PacketError> {
    let authdata_len: usize = authdata.iter().map(|part| part.len()).sum();
    let packet_len = HEADER_PREFIX_SIZE + authdata_len + message.encoded_len() + GCM_TAG_SIZE;
    if packet_len > MAX_PACKET_SIZE {
        return Err(PacketError::TooLarge(packet_len))
    }
    let start = out.len();
    out.reserve(packet_len);
    write_header(out, iv, flag, nonce, authdata);
    let header_end = out.len();
    message.encode(out);
    let (header, plaintext) = out[start..].split_at_mut(header_end - start);
    match session.encrypt_in_place(nonce, header, plaintext) {
        Ok(tag) => out.extend_from_slice(&tag),
        Err(err) => {
            out.truncate(start);
            return Err(err.into())
        }
    }
    dest_mask.mask_header(&mut out[start..header_end]);
    Ok(())
}

/// Appends the unmasked `masking-iv || static-header || authdata` to `out`.
///
/// The authdata size fits `u16` because callers bound the packet by [`MAX_PACKET_SIZE`].
fn write_header(
    out: &mut Vec<u8>,
    iv: &[u8; MASKING_IV_SIZE],
    flag: u8,
    nonce: &MessageNonce,
    authdata: &[&[u8]],
) {
    let authdata_len: usize = authdata.iter().map(|part| part.len()).sum();
    out.extend_from_slice(iv);
    out.extend_from_slice(PROTOCOL_ID);
    out.extend_from_slice(&PROTOCOL_VERSION);
    out.push(flag);
    out.extend_from_slice(nonce);
    out.extend_from_slice(&(authdata_len as u16).to_be_bytes());
    for part in authdata {
        out.extend_from_slice(part);
    }
}

/// Reads the `src-id` at the start of message and handshake authdata.
fn node_id(authdata: &[u8]) -> NodeId {
    let mut raw = [0; 32];
    raw.copy_from_slice(&authdata[..32]);
    NodeId::new(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::message::{
        tests::{arb_message, with_decoded_records},
        RequestId,
    };
    use alloy_primitives::hex;
    use proptest::prelude::*;
    use reth_discv4::proto::{Message as Discv4Message, NodeEndpoint, Ping as Discv4Ping};
    use secp256k1::PublicKey;
    use std::{
        net::{IpAddr, Ipv4Addr},
        sync::LazyLock,
    };

    const NODE_A_KEY: [u8; 32] =
        hex!("eef77acb6c6a6eebc5b363a475ac583ec7eccdb42b6481424c60f59aa326547f");
    const NODE_B_KEY: [u8; 32] =
        hex!("66fb62bfbd66b9177a138c1e5cddbe4f7c30c343e94e68df8769459cb1cde628");
    const EPHEMERAL_KEY: [u8; 32] =
        hex!("0288ef00023598499cb6c940146d050d2b1fb914198c327f76aad590bead68b6");
    const VECTOR_NONCE: MessageNonce = [0xff; 12];
    const REQUEST_NONCE: MessageNonce = hex!("0102030405060708090a0b0c");
    const ID_NONCE: IdNonce = hex!("0102030405060708090a0b0c0d0e0f10");

    const PING_MESSAGE: [u8; 95] = hex!(
        "00000000000000000000000000000000088b3d4342774649325f313964a39e55"
        "ea96c005ad52be8c7560413a7008f16c9e6d2f43bbea8814a546b7409ce783d3"
        "4c4f53245d08dab84102ed931f66d1492acb308fa1c6715b9d139b81acbdcc"
    );
    const WHOAREYOU: [u8; 63] = hex!(
        "00000000000000000000000000000000088b3d434277464933a1ccc59f5967ad"
        "1d6035f15e528627dde75cd68292f9e6c27d6b66c8100a873fcbaed4e16b8d"
    );
    const PING_HANDSHAKE: [u8; 194] = hex!(
        "00000000000000000000000000000000088b3d4342774649305f313964a39e55"
        "ea96c005ad521d8c7560413a7008f16c9e6d2f43bbea8814a546b7409ce783d3"
        "4c4f53245d08da4bb252012b2cba3f4f374a90a75cff91f142fa9be3e0a5f3ef"
        "268ccb9065aeecfd67a999e7fdc137e062b2ec4a0eb92947f0d9a74bfbf44dfb"
        "a776b21301f8b65efd5796706adff216ab862a9186875f9494150c4ae06fa4d1"
        "f0396c93f215fa4ef524f1eadf5f0f4126b79336671cbcf7a885b1f8bd2a5d83"
        "9cf8"
    );
    const PING_HANDSHAKE_ENR: [u8; 321] = hex!(
        "00000000000000000000000000000000088b3d4342774649305f313964a39e55"
        "ea96c005ad539c8c7560413a7008f16c9e6d2f43bbea8814a546b7409ce783d3"
        "4c4f53245d08da4bb23698868350aaad22e3ab8dd034f548a1c43cd246be9856"
        "2fafa0a1fa86d8e7a3b95ae78cc2b988ded6a5b59eb83ad58097252188b902b2"
        "1481e30e5e285f19735796706adff216ab862a9186875f9494150c4ae06fa4d1"
        "f0396c93f215fa4ef524e0ed04c3c21e39b1868e1ca8105e585ec17315e755e6"
        "cfc4dd6cb7fd8e1a1f55e49b4b5eb024221482105346f3c82b15fdaae36a3bb1"
        "2a494683b4a3c7f2ae41306252fed84785e2bbff3b022812d0882f06978df84a"
        "80d443972213342d04b9048fc3b1d5fcb1df0f822152eced6da4d3f6df27e70e"
        "4539717307a0208cd208d65093ccab5aa596a34d7511401987662d8cf62b1394"
        "71"
    );

    /// A node identity of the test vectors.
    struct Node {
        key: SecretKey,
        pubkey: PublicKey,
        id: NodeId,
        mask: HeaderMask,
    }

    impl Node {
        fn new(key: SecretKey) -> Self {
            let pubkey = PublicKey::from_secret_key(&key);
            let id = NodeId::from(pubkey);
            Self { key, pubkey, id, mask: HeaderMask::new(&id) }
        }

        fn a() -> Self {
            Self::new(SecretKey::from_secret_bytes(NODE_A_KEY).unwrap())
        }

        fn b() -> Self {
            Self::new(SecretKey::from_secret_bytes(NODE_B_KEY).unwrap())
        }

        fn random() -> Self {
            Self::new(SecretKey::new(&mut rand::rng()))
        }
    }

    fn vector_ping(enr_seq: u64) -> Message<'static> {
        Message::Ping { request_id: RequestId::new(&[0, 0, 0, 1]).unwrap(), enr_seq }
    }

    /// The challenge of the handshake vectors, WHOAREYOU from B to A with the given `enr-seq`.
    fn vector_challenge(enr_seq: u64) -> ChallengeData {
        encode_whoareyou_packet_with(
            &mut Vec::new(),
            &Node::a().mask,
            &[0; MASKING_IV_SIZE],
            &REQUEST_NONCE,
            &ID_NONCE,
            enr_seq,
        )
    }

    /// Decrypts and decodes the message of a packet, with the records of NODES decoded.
    fn open<'a>(packet: Packet<'a>, session: &Session) -> Message<'a> {
        let plaintext = session
            .decrypt_in_place(&packet.nonce, packet.authenticated_data, packet.ciphertext)
            .unwrap();
        with_decoded_records(Message::decode(plaintext).unwrap())
    }

    #[test]
    fn vector_node_ids() {
        assert_eq!(
            Node::a().id.raw(),
            hex!("aaaa8419e9f49d0083561b48287df592939a8d19947d8c0ef88f2a4856a69fbb")
        );
        assert_eq!(
            Node::b().id.raw(),
            hex!("bbbb9d047f0488c0b5a93c1c3f2d8bafc7c8ff337024a55434a0d0555de64db9")
        );
    }

    #[test]
    fn ping_message_vector() {
        let (a, b) = (Node::a(), Node::b());
        let session = Session::from_keys(&[0; 16], &[0; 16]);

        let mut datagram = PING_MESSAGE;
        let packet = decode_packet(&b.mask, &mut datagram).unwrap();
        assert_eq!(packet.nonce, VECTOR_NONCE);
        assert_eq!(packet.kind, PacketKind::Message { src_id: a.id });
        assert_eq!(open(packet, &session), vector_ping(2));

        let mut out = Vec::new();
        encode_encrypted_packet(
            &mut out,
            &b.mask,
            &[0; MASKING_IV_SIZE],
            FLAG_MESSAGE,
            &VECTOR_NONCE,
            &[&a.id.raw()],
            &session,
            &vector_ping(2),
        )
        .unwrap();
        assert_eq!(out, PING_MESSAGE);
    }

    #[test]
    fn whoareyou_vector() {
        let b = Node::b();
        let mut out = Vec::new();
        let challenge = encode_whoareyou_packet_with(
            &mut out,
            &b.mask,
            &[0; MASKING_IV_SIZE],
            &REQUEST_NONCE,
            &ID_NONCE,
            0,
        );
        assert_eq!(out, WHOAREYOU);
        assert_eq!(
            challenge.as_bytes(),
            &hex!(
                "000000000000000000000000000000006469736376350001010102030405060708090a0b0c00180102030405060708090a0b0c0d0e0f100000000000000000"
            )
        );

        let mut datagram = WHOAREYOU;
        let packet = decode_packet(&b.mask, &mut datagram).unwrap();
        assert_eq!(packet.nonce, REQUEST_NONCE);
        assert_eq!(
            packet.kind,
            PacketKind::WhoAreYou { id_nonce: ID_NONCE, enr_seq: 0, challenge_data: challenge }
        );
        assert_eq!(packet.authenticated_data, challenge.as_bytes());
        assert!(packet.ciphertext.is_empty());
    }

    /// Checks a handshake vector in both directions: B decodes and opens the vector, A re-encodes
    /// it byte for byte.
    fn check_handshake_vector(
        vector: &[u8],
        challenge_seq: u64,
        read_key: [u8; 16],
        with_record: bool,
    ) {
        let (a, b) = (Node::a(), Node::b());
        let challenge = vector_challenge(challenge_seq);

        let mut datagram = vector.to_vec();
        let packet = decode_packet(&b.mask, &mut datagram).unwrap();
        assert_eq!(packet.nonce, VECTOR_NONCE);
        let PacketKind::Handshake { src_id, id_signature, ephemeral_pubkey, record } = packet.kind
        else {
            panic!("expected handshake packet, got {:?}", packet.kind)
        };
        assert_eq!(src_id, a.id);
        assert_eq!(
            ephemeral_pubkey,
            hex!("039a003ba6517b473fa0cd74aefe99dadfdb34627f90fec6362df85803908f53a5")
        );
        let record =
            record.map(|record| alloy_rlp::decode_exact::<Enr<SecretKey>>(record).unwrap());
        assert_eq!(record.is_some(), with_record);
        if let Some(record) = &record {
            assert_eq!(record.node_id(), a.id);
            assert_eq!(record.public_key(), a.pubkey);
        }
        let recipient = Session::recipient(
            &b.key,
            &b.id,
            &a.id,
            &a.pubkey,
            &challenge,
            id_signature,
            ephemeral_pubkey,
        )
        .unwrap();
        assert_eq!(open(packet, &recipient), vector_ping(1));
        assert_eq!(open_with_key(vector, &b.mask, read_key), vector_ping(1));

        let (initiator, proof) = Session::initiator_with_ephemeral_key(
            &a.key,
            &a.id,
            &b.id,
            &b.pubkey,
            &challenge,
            &SecretKey::from_secret_bytes(EPHEMERAL_KEY).unwrap(),
        );
        let mut out = Vec::new();
        encode_handshake_packet_with(
            &mut out,
            &b.mask,
            &[0; MASKING_IV_SIZE],
            &VECTOR_NONCE,
            &a.id,
            &initiator,
            &proof,
            record.as_ref(),
            &vector_ping(1),
        )
        .unwrap();
        assert_eq!(out, vector);
    }

    /// Opens a packet with the raw `read-key` given by the vector.
    fn open_with_key(vector: &[u8], mask: &HeaderMask, read_key: [u8; 16]) -> Message<'static> {
        let mut datagram = vector.to_vec();
        let packet = decode_packet(mask, &mut datagram).unwrap();
        let message = open(packet, &Session::from_keys(&[0; 16], &read_key));
        match message {
            Message::Ping { request_id, enr_seq } => Message::Ping { request_id, enr_seq },
            other => panic!("expected PING, got {other:?}"),
        }
    }

    #[test]
    fn ping_handshake_vector() {
        check_handshake_vector(&PING_HANDSHAKE, 1, hex!("4f9fac6de7567d1e3b1241dffe90f662"), false);
    }

    #[test]
    fn ping_handshake_enr_vector() {
        check_handshake_vector(
            &PING_HANDSHAKE_ENR,
            0,
            hex!("53b1c075f41876423154e157470c2f48"),
            true,
        );
    }

    #[test]
    fn handshake_over_packets() {
        let (a, b) = (Node::random(), Node::random());
        let mut buf = Vec::new();

        // A has no session and sends a random packet.
        let nonce = encode_random_packet(&mut buf, &b.mask, &a.id);
        let packet = decode_packet(&b.mask, &mut buf).unwrap();
        assert_eq!(packet.kind, PacketKind::Message { src_id: a.id });
        assert_eq!(packet.nonce, nonce);
        assert_eq!(packet.ciphertext.len(), RANDOM_PAYLOAD_SIZE);

        // B challenges A.
        buf.clear();
        let sent_challenge = encode_whoareyou_packet(&mut buf, &a.mask, &nonce, 0);
        let packet = decode_packet(&a.mask, &mut buf).unwrap();
        assert_eq!(packet.nonce, nonce);
        let PacketKind::WhoAreYou { challenge_data, enr_seq: 0, .. } = packet.kind else {
            panic!("expected WHOAREYOU, got {:?}", packet.kind)
        };
        assert_eq!(challenge_data, sent_challenge);

        // A answers with a handshake packet carrying its record.
        let record = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30303).build(&a.key).unwrap();
        let (mut a_session, proof) =
            Session::initiator(&a.key, &a.id, &b.id, &b.pubkey, &challenge_data);
        let ping = Message::Ping { request_id: RequestId::random(), enr_seq: 1 };
        buf.clear();
        let nonce = encode_handshake_packet(
            &mut buf,
            &b.mask,
            &a.id,
            &mut a_session,
            &proof,
            Some(&record),
            &ping,
        )
        .unwrap();
        let packet = decode_packet(&b.mask, &mut buf).unwrap();
        assert_eq!(packet.nonce, nonce);
        let PacketKind::Handshake { src_id, id_signature, ephemeral_pubkey, record: Some(raw) } =
            packet.kind
        else {
            panic!("expected handshake with record, got {:?}", packet.kind)
        };
        assert_eq!(src_id, a.id);
        let remote_record = alloy_rlp::decode_exact::<Enr<SecretKey>>(raw).unwrap();
        assert_eq!(remote_record, record);
        let mut b_session = Session::recipient(
            &b.key,
            &b.id,
            &a.id,
            &remote_record.public_key(),
            &sent_challenge,
            id_signature,
            ephemeral_pubkey,
        )
        .unwrap();
        assert_eq!(open(packet, &b_session), ping);

        // Both directions work with ordinary message packets.
        let pong = Message::Pong {
            request_id: ping.request_id(),
            enr_seq: 1,
            recipient_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            recipient_port: 30303,
        };
        buf.clear();
        encode_message_packet(&mut buf, &a.mask, &b.id, &mut b_session, &pong).unwrap();
        let packet = decode_packet(&a.mask, &mut buf).unwrap();
        assert_eq!(packet.kind, PacketKind::Message { src_id: b.id });
        assert_eq!(open(packet, &a_session), pong);

        buf.clear();
        encode_message_packet(&mut buf, &b.mask, &a.id, &mut a_session, &ping).unwrap();
        let packet = decode_packet(&b.mask, &mut buf).unwrap();
        assert_eq!(open(packet, &b_session), ping);
    }

    #[test]
    fn encode_rejects_oversized_packets() {
        let (a, b) = (Node::random(), Node::random());
        let mut session = Session::from_keys(&[1; 16], &[2; 16]);
        let payload = [0; MAX_MESSAGE_SIZE];
        let fits = |len: usize| Message::TalkResp {
            request_id: RequestId::default(),
            response: &payload[..len - 4],
        };
        // TALKRESP overhead: type byte, list header (3), empty request id (1), string header (3).
        assert_eq!(fits(MAX_MESSAGE_SIZE - 4).encoded_len(), MAX_MESSAGE_SIZE);

        let mut out = vec![0xaa];
        encode_message_packet(&mut out, &b.mask, &a.id, &mut session, &fits(MAX_MESSAGE_SIZE - 4))
            .unwrap();
        assert_eq!(out.len(), 1 + MAX_PACKET_SIZE);

        let mut out = vec![0xaa];
        assert_eq!(
            encode_message_packet(
                &mut out,
                &b.mask,
                &a.id,
                &mut session,
                &fits(MAX_MESSAGE_SIZE - 3)
            ),
            Err(PacketError::TooLarge(MAX_PACKET_SIZE + 1))
        );
        assert_eq!(out, [0xaa]);

        let proof = HandshakeProof { id_signature: [1; 64], ephemeral_pubkey: [2; 33] };
        assert_eq!(
            encode_handshake_packet(
                &mut out,
                &b.mask,
                &a.id,
                &mut session,
                &proof,
                None,
                &fits(MAX_MESSAGE_SIZE - 4)
            ),
            Err(PacketError::TooLarge(MAX_PACKET_SIZE + 64 + 33 + 2))
        );
        assert_eq!(out, [0xaa]);
    }

    /// Builds a masked packet with arbitrary header fields.
    fn raw_packet(
        mask: &HeaderMask,
        flag: u8,
        authdata_size: u16,
        authdata: &[u8],
        payload: &[u8],
    ) -> Vec<u8> {
        let mut out = vec![0; MASKING_IV_SIZE];
        out.extend_from_slice(PROTOCOL_ID);
        out.extend_from_slice(&PROTOCOL_VERSION);
        out.push(flag);
        out.extend_from_slice(&[7; 12]);
        out.extend_from_slice(&authdata_size.to_be_bytes());
        out.extend_from_slice(authdata);
        let header_len = out.len();
        mask.mask_header(&mut out[..header_len]);
        out.extend_from_slice(payload);
        out
    }

    fn decode_err(mask: &HeaderMask, mut datagram: Vec<u8>) -> PacketError {
        decode_packet(mask, &mut datagram).unwrap_err()
    }

    #[test]
    fn rejects_invalid_headers() {
        let mask = Node::random().mask;
        let tag = [0; GCM_TAG_SIZE];
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, 3, 32, &[0; 32], &tag)),
            PacketError::InvalidFlag(3)
        );
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, FLAG_MESSAGE, 33, &[0; 33], &tag)),
            PacketError::InvalidAuthDataSize { flag: FLAG_MESSAGE, size: 33 }
        );
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, FLAG_MESSAGE, 32, &[0; 32], &tag[..15])),
            PacketError::MessageTooShort
        );
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, FLAG_WHOAREYOU, 23, &[0; 24], &[])),
            PacketError::InvalidAuthDataSize { flag: FLAG_WHOAREYOU, size: 23 }
        );
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, FLAG_WHOAREYOU, 24, &[0; 24], &[0])),
            PacketError::UnexpectedMessage
        );
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, FLAG_HANDSHAKE, 33, &[0; 33], &tag)),
            PacketError::InvalidAuthDataSize { flag: FLAG_HANDSHAKE, size: 33 }
        );
        // Authdata size beyond the datagram.
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, FLAG_HANDSHAKE, 1000, &[0; 34], &tag)),
            PacketError::InvalidAuthDataSize { flag: FLAG_HANDSHAKE, size: 1000 }
        );
        let mut authdata = [0; 34 + 97];
        authdata[32] = 64;
        authdata[33] = 34;
        assert_eq!(
            decode_err(&mask, raw_packet(&mask, FLAG_HANDSHAKE, 131, &authdata, &tag)),
            PacketError::InvalidHandshakeSizes { sig_size: 64, key_size: 34 }
        );
        authdata[33] = 33;
        let mut datagram = raw_packet(&mask, FLAG_HANDSHAKE, 131, &authdata, &tag);
        let packet = decode_packet(&mask, &mut datagram).unwrap();
        assert!(matches!(packet.kind, PacketKind::Handshake { record: None, .. }));

        let mut oversized = raw_packet(&mask, FLAG_MESSAGE, 32, &[0; 32], &[0; 2000]);
        oversized.truncate(MAX_PACKET_SIZE + 1);
        let original = oversized.clone();
        assert_eq!(
            decode_packet(&mask, &mut oversized).unwrap_err(),
            PacketError::TooLarge(MAX_PACKET_SIZE + 1)
        );
        assert_eq!(oversized, original);
    }

    /// Asserts that `datagram` is not recognized and left unmodified.
    fn assert_unrecognized(mask: &HeaderMask, datagram: &[u8]) {
        let mut buf = datagram.to_vec();
        assert_eq!(decode_packet(mask, &mut buf).unwrap_err(), PacketError::Unrecognized);
        assert_eq!(buf, datagram);
    }

    #[test]
    fn unrecognized_datagrams_are_untouched() {
        let b = Node::b();
        assert_unrecognized(&b.mask, &[]);
        assert_unrecognized(&b.mask, &[0; MIN_PACKET_SIZE - 1]);
        assert_unrecognized(&b.mask, &[0; MIN_PACKET_SIZE]);
        assert_unrecognized(&b.mask, &[0; 2000]);
        // A valid packet for another node.
        assert_unrecognized(&Node::a().mask, &PING_HANDSHAKE_ENR);

        // Wrong version.
        let mut datagram = raw_packet(&b.mask, FLAG_MESSAGE, 32, &[0; 32], &[0; 16]);
        let mut iv = [0; MASKING_IV_SIZE];
        iv.copy_from_slice(&datagram[..MASKING_IV_SIZE]);
        b.mask.keystream(&iv).apply_keystream(&mut datagram[MASKING_IV_SIZE..HEADER_PREFIX_SIZE]);
        datagram[MASKING_IV_SIZE + 7] = 2;
        b.mask.keystream(&iv).apply_keystream(&mut datagram[MASKING_IV_SIZE..HEADER_PREFIX_SIZE]);
        assert_unrecognized(&b.mask, &datagram);

        // Real discv4 packets.
        let endpoint = NodeEndpoint {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            udp_port: 30303,
            tcp_port: 30303,
        };
        let ping = Discv4Message::Ping(Discv4Ping {
            from: endpoint,
            to: endpoint,
            expire: u64::MAX,
            enr_sq: Some(1),
        });
        for _ in 0..100 {
            let (datagram, _) = ping.encode(&SecretKey::new(&mut rand::rng()));
            assert_unrecognized(&b.mask, &datagram);
        }
    }

    static TALK_BYTES: [u8; 1300] = [0x42; 1300];

    static SESSION_KEYS: LazyLock<(Node, Node)> =
        LazyLock::new(|| (Node::random(), Node::random()));

    /// Strategy for a valid encoded packet of each kind addressed to the second node of
    /// [`SESSION_KEYS`], with the session used to encrypt it.
    fn arb_packet() -> impl Strategy<Value = (Vec<u8>, Option<Message<'static>>)> {
        let message = arb_message(&TALK_BYTES[..200]);
        prop_oneof![
            message.clone().prop_map(|message| {
                let (a, b) = &*SESSION_KEYS;
                let mut out = Vec::new();
                encode_message_packet(&mut out, &b.mask, &a.id, &mut session(), &message).unwrap();
                (out, Some(message))
            }),
            (any::<MessageNonce>(), any::<u64>()).prop_map(|(nonce, enr_seq)| {
                let mut out = Vec::new();
                encode_whoareyou_packet(&mut out, &SESSION_KEYS.1.mask, &nonce, enr_seq);
                (out, None)
            }),
            (message, any::<[u8; 64]>(), any::<[u8; 33]>()).prop_map(
                |(message, id_signature, ephemeral_pubkey)| {
                    let (a, b) = &*SESSION_KEYS;
                    let proof = HandshakeProof { id_signature, ephemeral_pubkey };
                    let mut out = Vec::new();
                    encode_handshake_packet(
                        &mut out,
                        &b.mask,
                        &a.id,
                        &mut session(),
                        &proof,
                        None,
                        &message,
                    )
                    .unwrap();
                    (out, Some(message))
                }
            ),
        ]
    }

    fn session() -> Session {
        Session::from_keys(&[3; 16], &[3; 16])
    }

    /// Decodes a datagram addressed to the second node of [`SESSION_KEYS`] as far as it goes, the
    /// records of NODES included.
    fn decode_fully(mut datagram: Vec<u8>) {
        let mask = &SESSION_KEYS.1.mask;
        if let Ok(packet) = decode_packet(mask, &mut datagram) &&
            let Ok(plaintext) = session().decrypt_in_place(
                &packet.nonce,
                packet.authenticated_data,
                packet.ciphertext,
            )
        {
            let _ = Message::decode(plaintext).map(with_decoded_records);
        }
    }

    proptest! {
        #[test]
        fn packet_round_trip((datagram, message) in arb_packet()) {
            let (a, b) = &*SESSION_KEYS;
            let mut buf = datagram;
            let packet = decode_packet(&b.mask, &mut buf).unwrap();
            match (&packet.kind, message) {
                (PacketKind::WhoAreYou { challenge_data, .. }, None) => {
                    prop_assert_eq!(packet.authenticated_data, challenge_data.as_bytes());
                }
                (PacketKind::Message { src_id } | PacketKind::Handshake { src_id, .. }, Some(message)) => {
                    prop_assert_eq!(src_id, &a.id);
                    prop_assert_eq!(open(packet, &session()), message);
                }
                (kind, message) => prop_assert!(false, "unexpected {kind:?} for {message:?}"),
            }
        }

        #[test]
        fn decode_arbitrary_bytes_never_panics(
            datagram in proptest::collection::vec(any::<u8>(), 0..1400),
        ) {
            decode_fully(datagram);
        }

        #[test]
        fn decode_mutated_packet_never_panics(
            (datagram, _) in arb_packet(),
            index in any::<prop::sample::Index>(),
            bit in 0..8u8,
            cut in any::<prop::sample::Index>(),
            extension in proptest::collection::vec(any::<u8>(), 1..64),
        ) {
            let mut flipped = datagram.clone();
            flipped[index.index(datagram.len())] ^= 1 << bit;
            decode_fully(flipped);
            decode_fully(datagram[..cut.index(datagram.len())].to_vec());
            let mut extended = datagram;
            extended.extend_from_slice(&extension);
            decode_fully(extended);
        }

        #[test]
        fn unrecognized_leaves_datagram_untouched(
            local_id in any::<[u8; 32]>(),
            datagram in proptest::collection::vec(any::<u8>(), 0..1400),
        ) {
            let mask = HeaderMask::new(&NodeId::new(&local_id));
            let mut buf = datagram.clone();
            if matches!(decode_packet(&mask, &mut buf), Err(PacketError::Unrecognized)) {
                prop_assert_eq!(buf, datagram);
            }
        }
    }
}
