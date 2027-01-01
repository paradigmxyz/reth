//! Protocol messages: the plaintext of message and handshake packets.
//!
//! See the [protocol messages section](https://github.com/ethereum/devp2p/blob/master/discv5/discv5-wire.md#protocol-messages)
//! of the specification. Only the base messages PING to TALKRESP are supported.

use alloy_primitives::hex;
use alloy_rlp::{Decodable, Encodable, Header};
use enr::Enr;
use secp256k1::SecretKey;
use std::{
    borrow::Cow,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// Message type of PING.
const PING: u8 = 0x01;

/// Message type of PONG.
const PONG: u8 = 0x02;

/// Message type of FINDNODE.
const FINDNODE: u8 = 0x03;

/// Message type of NODES.
const NODES: u8 = 0x04;

/// Message type of TALKREQ.
const TALKREQ: u8 = 0x05;

/// Message type of TALKRESP.
const TALKRESP: u8 = 0x06;

/// Largest valid log2 distance between two node ids.
const MAX_DISTANCE: u64 = 256;

/// A discv5 protocol message.
///
/// Decoding borrows byte strings and the record list of NODES from the plaintext and does not
/// allocate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message<'a> {
    /// PING request, checks whether the recipient is alive.
    Ping {
        /// Request id, chosen by the requester.
        request_id: RequestId,
        /// ENR sequence number of the sender.
        enr_seq: u64,
    },
    /// PONG response to PING.
    Pong {
        /// Request id of the PING.
        request_id: RequestId,
        /// ENR sequence number of the sender.
        enr_seq: u64,
        /// IP address the PING was received from.
        recipient_ip: IpAddr,
        /// UDP port the PING was received from.
        recipient_port: u16,
    },
    /// FINDNODE request for the nodes at the given log2 distances from the recipient.
    FindNode {
        /// Request id, chosen by the requester.
        request_id: RequestId,
        /// Requested log2 distances.
        distances: Distances,
    },
    /// NODES response to FINDNODE, one of `total` messages.
    Nodes {
        /// Request id of the FINDNODE.
        request_id: RequestId,
        /// Total number of NODES messages sent in response to the request.
        total: u8,
        /// Node records, left undecoded by [`Message::decode`].
        records: Records<'a>,
    },
    /// TALKREQ application-level request.
    TalkReq {
        /// Request id, chosen by the requester.
        request_id: RequestId,
        /// Application protocol identifier.
        protocol: &'a [u8],
        /// Request payload.
        request: &'a [u8],
    },
    /// TALKRESP response to TALKREQ.
    TalkResp {
        /// Request id of the TALKREQ.
        request_id: RequestId,
        /// Response payload, empty if the protocol is unknown to the responder.
        response: &'a [u8],
    },
}

impl<'a> Message<'a> {
    /// Decodes a message plaintext: the message type byte followed by exactly one RLP list.
    ///
    /// Rejects unknown message types, non-canonical RLP, missing, extra or trailing data and
    /// out-of-range fields. The records of NODES are checked for their framing only, see
    /// [`Records::Encoded`].
    pub fn decode(plaintext: &'a [u8]) -> Result<Self, MessageError> {
        let (&message_type, mut buf) = plaintext.split_first().ok_or(MessageError::Empty)?;
        if !(PING..=TALKRESP).contains(&message_type) {
            return Err(MessageError::UnknownType(message_type))
        }
        let mut payload = Header::decode_bytes(&mut buf, true)?;
        if !buf.is_empty() {
            return Err(MessageError::TrailingBytes)
        }

        let request_id = RequestId::decode(&mut payload)?;
        let message = match message_type {
            PING => Self::Ping { request_id, enr_seq: u64::decode(&mut payload)? },
            PONG => {
                let enr_seq = u64::decode(&mut payload)?;
                let recipient_ip = decode_ip(&mut payload)?;
                let recipient_port = u16::decode(&mut payload)?;
                // No packet is sent from port zero or from the unspecified address, so no PING was
                // received from either.
                if recipient_port == 0 {
                    return Err(MessageError::ZeroRecipientPort)
                }
                if recipient_ip.to_canonical().is_unspecified() {
                    return Err(MessageError::UnspecifiedRecipientIp)
                }
                Self::Pong { request_id, enr_seq, recipient_ip, recipient_port }
            }
            FINDNODE => {
                let mut list = Header::decode_bytes(&mut payload, true)?;
                let mut distances = Distances::default();
                while !list.is_empty() {
                    distances.insert(u64::decode(&mut list)?)?;
                }
                Self::FindNode { request_id, distances }
            }
            NODES => {
                let total = u8::decode(&mut payload)?;
                let list = Header::decode_bytes(&mut payload, true)?;
                let mut items = list;
                while !items.is_empty() {
                    split_item(&mut items)?;
                }
                Self::Nodes { request_id, total, records: Records::Encoded(list) }
            }
            TALKREQ => Self::TalkReq {
                request_id,
                protocol: Header::decode_bytes(&mut payload, false)?,
                request: Header::decode_bytes(&mut payload, false)?,
            },
            _ => {
                Self::TalkResp { request_id, response: Header::decode_bytes(&mut payload, false)? }
            }
        };
        if !payload.is_empty() {
            return Err(MessageError::TrailingBytes)
        }
        Ok(message)
    }

    /// Returns the request id of the message.
    pub const fn request_id(&self) -> RequestId {
        match self {
            Self::Ping { request_id, .. } |
            Self::Pong { request_id, .. } |
            Self::FindNode { request_id, .. } |
            Self::Nodes { request_id, .. } |
            Self::TalkReq { request_id, .. } |
            Self::TalkResp { request_id, .. } => *request_id,
        }
    }

    /// Appends the message plaintext, the message type byte followed by the RLP list, to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(self.message_type());
        Header { list: true, payload_length: self.payload_length() }.encode(out);
        self.request_id().as_bytes().encode(out);
        match self {
            Self::Ping { enr_seq, .. } => enr_seq.encode(out),
            Self::Pong { enr_seq, recipient_ip, recipient_port, .. } => {
                enr_seq.encode(out);
                match recipient_ip {
                    IpAddr::V4(ip) => ip.octets().as_slice().encode(out),
                    IpAddr::V6(ip) => ip.octets().as_slice().encode(out),
                }
                recipient_port.encode(out);
            }
            Self::FindNode { distances, .. } => {
                Header { list: true, payload_length: distances.payload_length() }.encode(out);
                for distance in distances.as_slice() {
                    distance.encode(out);
                }
            }
            Self::Nodes { total, records, .. } => {
                total.encode(out);
                Header { list: true, payload_length: records.payload_length() }.encode(out);
                match records {
                    Records::Decoded(records) => {
                        for record in records.iter() {
                            record.encode(out);
                        }
                    }
                    Records::Encoded(list) => out.extend_from_slice(list),
                }
            }
            Self::TalkReq { protocol, request, .. } => {
                protocol.encode(out);
                request.encode(out);
            }
            Self::TalkResp { response, .. } => response.encode(out),
        }
    }

    /// Returns the length of the plaintext written by [`Message::encode`].
    ///
    /// Compare against [`MAX_MESSAGE_SIZE`](super::MAX_MESSAGE_SIZE) to pack NODES responses.
    pub fn encoded_len(&self) -> usize {
        let payload_length = self.payload_length();
        1 + alloy_rlp::length_of_length(payload_length) + payload_length
    }

    /// Returns the message type byte.
    const fn message_type(&self) -> u8 {
        match self {
            Self::Ping { .. } => PING,
            Self::Pong { .. } => PONG,
            Self::FindNode { .. } => FINDNODE,
            Self::Nodes { .. } => NODES,
            Self::TalkReq { .. } => TALKREQ,
            Self::TalkResp { .. } => TALKRESP,
        }
    }

    /// Returns the payload length of the message's RLP list.
    fn payload_length(&self) -> usize {
        let fields = match self {
            Self::Ping { enr_seq, .. } => enr_seq.length(),
            Self::Pong { enr_seq, recipient_ip, recipient_port, .. } => {
                let ip_len = match recipient_ip {
                    IpAddr::V4(ip) => ip.octets().as_slice().length(),
                    IpAddr::V6(ip) => ip.octets().as_slice().length(),
                };
                enr_seq.length() + ip_len + recipient_port.length()
            }
            Self::FindNode { distances, .. } => {
                let payload_length = distances.payload_length();
                alloy_rlp::length_of_length(payload_length) + payload_length
            }
            Self::Nodes { total, records, .. } => {
                let payload_length = records.payload_length();
                total.length() + alloy_rlp::length_of_length(payload_length) + payload_length
            }
            Self::TalkReq { protocol, request, .. } => protocol.length() + request.length(),
            Self::TalkResp { response, .. } => response.length(),
        };
        self.request_id().as_bytes().length() + fields
    }
}

/// A request id: an opaque byte string of at most 8 bytes, chosen by the requester and echoed by
/// the responder.
///
/// It is not an integer: leading zeros and the empty id are preserved exactly.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct RequestId {
    /// Number of used bytes in `bytes`.
    len: u8,
    /// The id, followed by zeros.
    bytes: [u8; Self::MAX_SIZE],
}

impl RequestId {
    /// Maximum size of a request id.
    pub const MAX_SIZE: usize = 8;

    /// Creates a request id from raw bytes.
    ///
    /// Returns [`MessageError::RequestIdTooLong`] if `bytes` exceeds [`RequestId::MAX_SIZE`].
    pub fn new(bytes: &[u8]) -> Result<Self, MessageError> {
        let len = u8::try_from(bytes.len())
            .ok()
            .filter(|len| usize::from(*len) <= Self::MAX_SIZE)
            .ok_or(MessageError::RequestIdTooLong(bytes.len()))?;
        let mut id = Self { len, bytes: [0; Self::MAX_SIZE] };
        id.bytes[..bytes.len()].copy_from_slice(bytes);
        Ok(id)
    }

    /// Creates a random 8 byte request id.
    pub fn random() -> Self {
        Self { len: Self::MAX_SIZE as u8, bytes: rand::random() }
    }

    /// Returns the raw request id.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    /// Decodes a request id from an RLP byte string.
    fn decode(buf: &mut &[u8]) -> Result<Self, MessageError> {
        Self::new(Header::decode_bytes(buf, false)?)
    }
}

impl fmt::Debug for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RequestId(0x{})", hex::encode(self.as_bytes()))
    }
}

/// The distinct log2 distances of a FINDNODE request, at most [`Distances::MAX_LEN`].
///
/// Duplicates are dropped and distances beyond the first [`Distances::MAX_LEN`] distinct ones are
/// ignored, bounding the work a single request can cause. Geth answers at most 3 distances; the
/// recommended result limit is 16 nodes.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Distances {
    /// Number of used entries in `distances`.
    len: u8,
    /// The distances, followed by zeros.
    distances: [u16; Self::MAX_LEN],
}

impl Distances {
    /// Maximum number of distances kept.
    pub const MAX_LEN: usize = 16;

    /// Creates the distances of a FINDNODE request, with the same deduplication and truncation as
    /// decoding.
    ///
    /// Returns [`MessageError::InvalidDistance`] for distances above 256.
    pub fn new(distances: impl IntoIterator<Item = u16>) -> Result<Self, MessageError> {
        let mut this = Self::default();
        for distance in distances {
            this.insert(u64::from(distance))?;
        }
        Ok(this)
    }

    /// Returns the distances in request order.
    pub fn as_slice(&self) -> &[u16] {
        &self.distances[..usize::from(self.len)]
    }

    /// Adds a distance unless it is a duplicate or the list is full.
    fn insert(&mut self, distance: u64) -> Result<(), MessageError> {
        if distance > MAX_DISTANCE {
            return Err(MessageError::InvalidDistance(distance))
        }
        // Bounded by `MAX_DISTANCE` above.
        let distance = distance as u16;
        let len = usize::from(self.len);
        if len < Self::MAX_LEN && !self.as_slice().contains(&distance) {
            self.distances[len] = distance;
            self.len += 1;
        }
        Ok(())
    }

    /// Returns the payload length of the RLP list of distances.
    fn payload_length(&self) -> usize {
        self.as_slice().iter().map(Encodable::length).sum()
    }
}

impl fmt::Debug for Distances {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

/// The node records of a NODES message.
///
/// Decoding a record verifies its signature, so [`Message::decode`] leaves the records of a
/// received message encoded, and [`Records::into_decoded`] decodes them once the message is known
/// to answer a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Records<'a> {
    /// Decoded records, those of a message to send.
    Decoded(Cow<'a, [Enr<SecretKey>]>),
    /// Payload of the RLP list of records of a received message.
    ///
    /// [`Message::decode`] checks everything about a NODES message but its records: the request
    /// id, `total`, the RLP header of the record list and of every item in it, and that nothing
    /// trails the list. Whether an item is a record with a valid signature is left to
    /// [`Records::into_decoded`].
    Encoded(&'a [u8]),
}

impl<'a> Records<'a> {
    /// Returns the decoded records, skipping the items of an encoded list that fail to decode as
    /// a record or to verify.
    ///
    /// Costs up to one signature check per item of an encoded list.
    pub fn into_decoded(self) -> Cow<'a, [Enr<SecretKey>]> {
        match self {
            Self::Decoded(records) => records,
            Self::Encoded(mut list) => {
                let mut records = Vec::new();
                while !list.is_empty() {
                    // Fails only for a list that `Message::decode` rejects.
                    let Ok(item) = split_item(&mut list) else { break };
                    if let Ok(record) = alloy_rlp::decode_exact(item) {
                        records.push(record);
                    }
                }
                Cow::Owned(records)
            }
        }
    }

    /// Returns the payload length of the RLP list of records.
    fn payload_length(&self) -> usize {
        match self {
            Self::Decoded(records) => records.iter().map(Encodable::length).sum(),
            Self::Encoded(list) => list.len(),
        }
    }
}

/// Errors of message decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MessageError {
    /// The plaintext is empty.
    #[error("empty message")]
    Empty,
    /// The message type is not one of PING to TALKRESP.
    #[error("unknown message type {0:#04x}")]
    UnknownType(u8),
    /// The RLP encoding is malformed or a field does not fit its type.
    #[error(transparent)]
    Rlp(#[from] alloy_rlp::Error),
    /// Data follows the last field of the message list or the list itself.
    #[error("trailing bytes after the message")]
    TrailingBytes,
    /// The request id is longer than [`RequestId::MAX_SIZE`].
    #[error("request id of {0} bytes exceeds the maximum")]
    RequestIdTooLong(usize),
    /// The PONG recipient IP is neither 4 nor 16 bytes.
    #[error("invalid ip address length {0}")]
    InvalidIpLength(usize),
    /// The PONG recipient port is zero.
    #[error("recipient port is zero")]
    ZeroRecipientPort,
    /// The PONG recipient IP is the unspecified address.
    #[error("recipient ip is unspecified")]
    UnspecifiedRecipientIp,
    /// A FINDNODE distance is above 256.
    #[error("invalid distance {0}")]
    InvalidDistance(u64),
}

/// Decodes a 4 or 16 byte IP address from an RLP byte string.
fn decode_ip(buf: &mut &[u8]) -> Result<IpAddr, MessageError> {
    let bytes = Header::decode_bytes(buf, false)?;
    if let Ok(octets) = <[u8; 4]>::try_from(bytes) {
        Ok(Ipv4Addr::from(octets).into())
    } else if let Ok(octets) = <[u8; 16]>::try_from(bytes) {
        Ok(Ipv6Addr::from(octets).into())
    } else {
        Err(MessageError::InvalidIpLength(bytes.len()))
    }
}

/// Splits the first RLP item, header included, off `list`.
fn split_item<'a>(list: &mut &'a [u8]) -> Result<&'a [u8], alloy_rlp::Error> {
    let item = *list;
    let header = Header::decode(list)?;
    let item_len = item.len() - list.len() + header.payload_length;
    // `Header::decode` checked that the payload fits the remaining list.
    *list = &list[header.payload_length..];
    Ok(&item[..item_len])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_primitives::{hex, Bytes};
    use proptest::prelude::*;
    use std::sync::LazyLock;

    /// Records used by the property tests, signing is too slow to do per case.
    static RECORDS: LazyLock<Vec<Enr<SecretKey>>> =
        LazyLock::new(|| (0..4).map(|_| max_size_record(&random_key())).collect());

    fn random_key() -> SecretKey {
        SecretKey::new(&mut rand::rng())
    }

    /// Returns a record as close to the 300 byte limit as padding allows.
    pub(crate) fn max_size_record(key: &SecretKey) -> Enr<SecretKey> {
        (0..300)
            .rev()
            .find_map(|pad| {
                Enr::builder()
                    .ip4(Ipv4Addr::LOCALHOST)
                    .udp4(30303)
                    .add_value(b"pad", &Bytes::from(vec![0xab; pad]))
                    .build(key)
                    .ok()
            })
            .unwrap()
    }

    fn arb_request_id() -> impl Strategy<Value = RequestId> {
        proptest::collection::vec(any::<u8>(), 0..=RequestId::MAX_SIZE)
            .prop_map(|bytes| RequestId::new(&bytes).unwrap())
    }

    fn arb_ip() -> impl Strategy<Value = IpAddr> {
        prop_oneof![
            any::<[u8; 4]>().prop_map(|ip| Ipv4Addr::from(ip).into()),
            any::<[u8; 16]>().prop_map(|ip| Ipv6Addr::from(ip).into()),
        ]
        .prop_filter("unspecified address", |ip: &IpAddr| !ip.to_canonical().is_unspecified())
    }

    /// Strategy for messages whose byte strings are borrowed from `bytes`.
    pub(crate) fn arb_message(
        bytes: &'static [u8],
    ) -> impl Strategy<Value = Message<'static>> + Clone {
        let slice = (0..=bytes.len(), 0..=bytes.len())
            .prop_map(move |(start, end)| &bytes[start.min(end)..start.max(end)]);
        prop_oneof![
            (arb_request_id(), any::<u64>())
                .prop_map(|(request_id, enr_seq)| Message::Ping { request_id, enr_seq }),
            (arb_request_id(), any::<u64>(), arb_ip(), 1..=u16::MAX).prop_map(
                |(request_id, enr_seq, recipient_ip, recipient_port)| Message::Pong {
                    request_id,
                    enr_seq,
                    recipient_ip,
                    recipient_port,
                }
            ),
            (arb_request_id(), proptest::collection::vec(0..=256u16, 0..=20)).prop_map(
                |(request_id, distances)| Message::FindNode {
                    request_id,
                    distances: Distances::new(distances).unwrap(),
                }
            ),
            (arb_request_id(), any::<u8>(), proptest::sample::subsequence(RECORDS.clone(), 0..=3))
                .prop_map(|(request_id, total, records)| Message::Nodes {
                    request_id,
                    total,
                    records: Records::Decoded(Cow::Owned(records)),
                }),
            (arb_request_id(), slice.clone(), slice.clone()).prop_map(
                |(request_id, protocol, request)| Message::TalkReq {
                    request_id,
                    protocol,
                    request
                }
            ),
            (arb_request_id(), slice)
                .prop_map(|(request_id, response)| Message::TalkResp { request_id, response }),
        ]
    }

    fn encode(message: &Message<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        message.encode(&mut out);
        out
    }

    /// Returns the message with the records of NODES decoded, as the message that was encoded
    /// holds them.
    pub(crate) fn with_decoded_records(message: Message<'_>) -> Message<'_> {
        match message {
            Message::Nodes { request_id, total, records } => Message::Nodes {
                request_id,
                total,
                records: Records::Decoded(records.into_decoded()),
            },
            message => message,
        }
    }

    /// Returns the encoding of `record` with a flipped bit in its last entry, which invalidates
    /// the signature.
    pub(crate) fn tampered(record: &Enr<SecretKey>) -> Vec<u8> {
        let mut encoded = alloy_rlp::encode(record);
        let last = encoded.len() - 1;
        encoded[last] ^= 1;
        encoded
    }

    static TALK_BYTES: [u8; 200] = [0x42; 200];

    proptest! {
        #[test]
        fn message_round_trip(message in arb_message(&TALK_BYTES)) {
            let encoded = encode(&message);
            prop_assert_eq!(encoded.len(), message.encoded_len());
            let decoded = Message::decode(&encoded).unwrap();
            // The undecoded records of NODES are encoded as they arrived.
            prop_assert_eq!(decoded.encoded_len(), encoded.len());
            prop_assert_eq!(&encode(&decoded), &encoded);
            prop_assert_eq!(with_decoded_records(decoded), message);
        }

        #[test]
        fn request_id_round_trip(id in arb_request_id(), enr_seq in any::<u64>()) {
            let encoded = encode(&Message::Ping { request_id: id, enr_seq });
            let decoded = Message::decode(&encoded).unwrap().request_id();
            prop_assert_eq!(decoded.as_bytes(), id.as_bytes());
        }

        #[test]
        fn decode_arbitrary_bytes_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..1300)) {
            let _ = Message::decode(&bytes).map(with_decoded_records);
        }

        #[test]
        fn decode_mutated_message_never_panics(
            message in arb_message(&TALK_BYTES),
            index in any::<prop::sample::Index>(),
            bit in 0..8u8,
            cut in any::<prop::sample::Index>(),
        ) {
            let mut encoded = encode(&message);
            let i = index.index(encoded.len());
            encoded[i] ^= 1 << bit;
            let _ = Message::decode(&encoded).map(with_decoded_records);
            let _ = Message::decode(&encoded[..cut.index(encoded.len())]).map(with_decoded_records);
            encoded.push(0x80);
            let _ = Message::decode(&encoded).map(with_decoded_records);
        }
    }

    #[test]
    fn ping_vector() {
        // Plaintext of the spec's ping message packet vector.
        let message = Message::decode(&hex!("01c6840000000102")).unwrap();
        assert_eq!(
            message,
            Message::Ping { request_id: RequestId::new(&[0, 0, 0, 1]).unwrap(), enr_seq: 2 }
        );
    }

    #[test]
    fn request_id_is_a_byte_string() {
        for id in [&[][..], &[0], &[0, 0, 0, 1], &[0xff; 8]] {
            let request_id = RequestId::new(id).unwrap();
            let encoded = encode(&Message::TalkResp { request_id, response: &[] });
            assert_eq!(Message::decode(&encoded).unwrap().request_id().as_bytes(), id);
        }
        assert_ne!(RequestId::new(&[0, 1]).unwrap(), RequestId::new(&[1]).unwrap());
        assert_eq!(RequestId::new(&[0; 9]), Err(MessageError::RequestIdTooLong(9)));
        assert_eq!(RequestId::random().as_bytes().len(), RequestId::MAX_SIZE);
        // PING with a 9 byte request id.
        assert_eq!(
            Message::decode(&hex!("01cb8900000000000000000001")),
            Err(MessageError::RequestIdTooLong(9))
        );
    }

    #[test]
    fn rejects_malformed_messages() {
        assert_eq!(Message::decode(&[]), Err(MessageError::Empty));
        assert_eq!(Message::decode(&hex!("07c180")), Err(MessageError::UnknownType(7)));
        assert_eq!(Message::decode(&hex!("00c180")), Err(MessageError::UnknownType(0)));
        // Trailing byte after the list.
        assert_eq!(Message::decode(&hex!("01c2800100")), Err(MessageError::TrailingBytes));
        // Extra list element.
        assert_eq!(Message::decode(&hex!("01c3800101")), Err(MessageError::TrailingBytes));
        // Missing field.
        assert_eq!(
            Message::decode(&hex!("01c180")),
            Err(MessageError::Rlp(alloy_rlp::Error::InputTooShort))
        );
        // Not a list.
        assert_eq!(
            Message::decode(&hex!("018180")),
            Err(MessageError::Rlp(alloy_rlp::Error::UnexpectedString))
        );
        // Non-canonical integers.
        assert_eq!(
            Message::decode(&hex!("01c3808105")),
            Err(MessageError::Rlp(alloy_rlp::Error::NonCanonicalSingleByte))
        );
        assert_eq!(
            Message::decode(&hex!("01c480820001")),
            Err(MessageError::Rlp(alloy_rlp::Error::LeadingZero))
        );
        // PONG with a 5 byte IP.
        assert_eq!(
            Message::decode(&hex!("02c9800185010203040501")),
            Err(MessageError::InvalidIpLength(5))
        );
        // PONG port above u16.
        assert_eq!(
            Message::decode(&hex!("02cb8001840102030483010000")),
            Err(MessageError::Rlp(alloy_rlp::Error::Overflow))
        );
        // FINDNODE distance 257.
        assert_eq!(
            Message::decode(&hex!("03c580c3820101")),
            Err(MessageError::InvalidDistance(257))
        );
        // NODES total 256.
        assert_eq!(
            Message::decode(&hex!("04c580820100c0")),
            Err(MessageError::Rlp(alloy_rlp::Error::Overflow))
        );
    }

    #[test]
    fn pong_ip_round_trip() {
        for recipient_ip in [IpAddr::from([127, 0, 0, 1]), IpAddr::from(Ipv6Addr::LOCALHOST)] {
            let message = Message::Pong {
                request_id: RequestId::default(),
                enr_seq: 1,
                recipient_ip,
                recipient_port: 30303,
            };
            assert_eq!(Message::decode(&encode(&message)).unwrap(), message);
        }
    }

    #[test]
    fn pong_rejects_port_zero() {
        let message = Message::Pong {
            request_id: RequestId::default(),
            enr_seq: 1,
            recipient_ip: Ipv4Addr::LOCALHOST.into(),
            recipient_port: 0,
        };
        assert_eq!(Message::decode(&encode(&message)), Err(MessageError::ZeroRecipientPort));
    }

    #[test]
    fn pong_rejects_unspecified_ip() {
        for recipient_ip in [
            IpAddr::from(Ipv4Addr::UNSPECIFIED),
            IpAddr::from(Ipv6Addr::UNSPECIFIED),
            IpAddr::from(Ipv4Addr::UNSPECIFIED.to_ipv6_mapped()),
        ] {
            let message = Message::Pong {
                request_id: RequestId::default(),
                enr_seq: 1,
                recipient_ip,
                recipient_port: 30303,
            };
            assert_eq!(
                Message::decode(&encode(&message)),
                Err(MessageError::UnspecifiedRecipientIp)
            );
        }
    }

    #[test]
    fn distances_dedup_and_truncate() {
        let distances = Distances::new([256, 255, 256, 0, 255]).unwrap();
        assert_eq!(distances.as_slice(), &[256, 255, 0]);
        assert_eq!(Distances::new([257]), Err(MessageError::InvalidDistance(257)));

        let distances = Distances::new(0..40).unwrap();
        assert_eq!(distances.as_slice(), &(0..16).collect::<Vec<_>>()[..]);

        // Decoding applies the same rules but still rejects invalid distances past the limit.
        let request_id = RequestId::default();
        let findnode = |list: &[u64]| {
            let payload: usize = list.iter().map(Encodable::length).sum();
            let mut encoded = vec![FINDNODE];
            Header {
                list: true,
                payload_length: 1 + alloy_rlp::length_of_length(payload) + payload,
            }
            .encode(&mut encoded);
            request_id.as_bytes().encode(&mut encoded);
            Header { list: true, payload_length: payload }.encode(&mut encoded);
            for distance in list {
                distance.encode(&mut encoded);
            }
            encoded
        };
        let mut list = (0..40).collect::<Vec<_>>();
        assert_eq!(
            Message::decode(&findnode(&list)).unwrap(),
            Message::FindNode { request_id, distances: Distances::new(0..16).unwrap() }
        );
        list.push(300);
        assert_eq!(Message::decode(&findnode(&list)), Err(MessageError::InvalidDistance(300)));
    }

    #[test]
    fn nodes_skips_invalid_records() {
        let valid = RECORDS[0].clone();
        let tampered = tampered(&RECORDS[1]);
        let items: [&[u8]; 4] = [&tampered, &hex!("c0"), &hex!("8180"), &alloy_rlp::encode(&valid)];

        let mut encoded = vec![NODES];
        let payload: usize = items.iter().map(|item| item.len()).sum();
        let fields = 1 + 1 + alloy_rlp::length_of_length(payload) + payload;
        Header { list: true, payload_length: fields }.encode(&mut encoded);
        encoded.push(0x80);
        encoded.push(0x02);
        Header { list: true, payload_length: payload }.encode(&mut encoded);
        for item in items {
            encoded.extend_from_slice(item);
        }
        assert_eq!(
            with_decoded_records(Message::decode(&encoded).unwrap()),
            Message::Nodes {
                request_id: RequestId::default(),
                total: 2,
                records: Records::Decoded(Cow::Owned(vec![valid])),
            }
        );

        // A record list item that overruns the list fails the whole message.
        let encoded = hex!("04c58001c2c201");
        assert_eq!(
            Message::decode(&encoded),
            Err(MessageError::Rlp(alloy_rlp::Error::InputTooShort))
        );
    }

    #[test]
    fn nodes_records_stay_encoded() {
        // Decoding the records would drop the tampered one and verify the other.
        let list = [tampered(&RECORDS[0]), alloy_rlp::encode(&RECORDS[1])].concat();
        let message = Message::Nodes {
            request_id: RequestId::random(),
            total: 1,
            records: Records::Encoded(&list),
        };
        let encoded = encode(&message);
        assert_eq!(encoded.len(), message.encoded_len());
        assert_eq!(Message::decode(&encoded).unwrap(), message);

        let Message::Nodes { records, .. } = message else { unreachable!() };
        assert_eq!(records.into_decoded(), vec![RECORDS[1].clone()]);
    }

    #[test]
    fn nodes_framing_is_checked_without_decoding_records() {
        let nodes = |fields: &[u8]| {
            let mut encoded = vec![NODES];
            Header { list: true, payload_length: fields.len() }.encode(&mut encoded);
            encoded.extend_from_slice(fields);
            encoded
        };
        // Request id, `total` 1 and a record list of two items that are not records.
        assert_eq!(
            Message::decode(&nodes(&hex!("8001c2c080"))).unwrap(),
            Message::Nodes {
                request_id: RequestId::default(),
                total: 1,
                records: Records::Encoded(&hex!("c080")),
            }
        );
        // The record list is a byte string.
        assert_eq!(
            Message::decode(&nodes(&hex!("800182c080"))),
            Err(MessageError::Rlp(alloy_rlp::Error::UnexpectedString))
        );
        // The second item is a non-canonical single byte.
        assert_eq!(
            Message::decode(&nodes(&hex!("8001c3c08105"))),
            Err(MessageError::Rlp(alloy_rlp::Error::NonCanonicalSingleByte))
        );
        // A byte trails the record list.
        assert_eq!(
            Message::decode(&nodes(&hex!("8001c2c08080"))),
            Err(MessageError::TrailingBytes)
        );

        // A hand-built list that `Message::decode` rejects ends at its malformed item.
        let list = [alloy_rlp::encode(&RECORDS[0]), hex!("c201").to_vec()].concat();
        assert_eq!(Records::Encoded(&list).into_decoded(), vec![RECORDS[0].clone()]);
    }

    #[test]
    fn talk_messages_borrow_payload() {
        let message =
            Message::TalkReq { request_id: RequestId::random(), protocol: b"eth", request: b"req" };
        let encoded = encode(&message);
        let Message::TalkReq { protocol, request, .. } = Message::decode(&encoded).unwrap() else {
            panic!("expected TALKREQ")
        };
        assert_eq!((protocol, request), (&b"eth"[..], &b"req"[..]));
        assert!(encoded.as_ptr_range().contains(&protocol.as_ptr()));
    }
}
