//! Discovery v5 wire protocol: packet codec, message codec and handshake cryptography.
//!
//! Implements the [discv5.1 wire protocol](https://github.com/ethereum/devp2p/blob/master/discv5/discv5-wire.md)
//! for the "v4" identity scheme. Session and request state live in the service built on top.
//!
//! Receiving: [`decode_packet`] unmasks the header in place, [`Session::decrypt_in_place`]
//! decrypts the message and [`Message::decode`] decodes it, except for the records of NODES,
//! which [`Records::into_decoded`] decodes. Sending: [`encode_message_packet`],
//! [`encode_handshake_packet`], [`encode_whoareyou_packet`] and [`encode_random_packet`] append a
//! complete packet to a reusable buffer.

mod crypto;
pub(crate) mod message;
mod packet;

pub use crypto::{
    CryptoError, HandshakeProof, Session, EPHEMERAL_PUBKEY_SIZE, GCM_TAG_SIZE, ID_SIGNATURE_SIZE,
};
pub use message::{Distances, Message, MessageError, Records, RequestId};
pub use packet::{
    decode_packet, encode_handshake_packet, encode_message_packet, encode_random_packet,
    encode_whoareyou_packet, ChallengeData, HeaderMask, IdNonce, MessageNonce, Packet, PacketError,
    PacketKind, MASKING_IV_SIZE, MAX_MESSAGE_SIZE, MAX_PACKET_SIZE, MIN_PACKET_SIZE,
    STATIC_HEADER_SIZE,
};
