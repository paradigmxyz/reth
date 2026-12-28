//! Handshake cryptography and session keys for the "v4" identity scheme.
//!
//! See the [handshake section](https://github.com/ethereum/devp2p/blob/master/discv5/discv5-theory.md#handshake-steps)
//! of the specification.

use super::packet::{ChallengeData, MessageNonce};
use aes_gcm::{
    aead::{AeadInOut, KeyInit},
    Aes128Gcm,
};
use enr::NodeId;
use hmac::{
    digest::{Key, Output},
    Hmac, Mac,
};
use secp256k1::{ecdsa::Signature, PublicKey, SecretKey};
use sha2::{Digest, Sha256};
use std::fmt;

/// Size of the AES-GCM authentication tag appended to every encrypted message.
pub const GCM_TAG_SIZE: usize = 16;

/// Size of an `id-signature` for the "v4" identity scheme: the compact `r || s` encoding.
pub const ID_SIGNATURE_SIZE: usize = 64;

/// Size of an ephemeral public key for the "v4" identity scheme: a compressed secp256k1 key.
pub const EPHEMERAL_PUBKEY_SIZE: usize = 33;

/// Size of an AES-128 session key.
const SESSION_KEY_SIZE: usize = 16;

/// Size of the ECDH output: a compressed secp256k1 point.
const SHARED_SECRET_SIZE: usize = 33;

/// Block size of SHA-256, the largest HMAC key that is used without hashing it first.
const HMAC_BLOCK_SIZE: usize = 64;

/// Prefix of the HKDF `info` input.
const KEY_AGREEMENT_TEXT: &[u8] = b"discovery v5 key agreement";

/// Prefix of the hashed `id-signature` input.
const ID_SIGNATURE_TEXT: &[u8] = b"discovery v5 identity proof";

/// Symmetric state of an established discv5 session with one remote node.
///
/// Holds the expanded AES-128-GCM ciphers for both directions, so the key schedule runs once per
/// session rather than once per packet, and the nonce generator for outgoing messages.
///
/// A session is created by the handshake: [`Session::initiator`] on the node that answers a
/// WHOAREYOU challenge, [`Session::recipient`] on the node that sent it.
pub struct Session {
    /// Cipher for outgoing messages.
    encrypt: Aes128Gcm,
    /// Cipher for incoming messages.
    decrypt: Aes128Gcm,
    /// Number of nonces handed out so far, the first 8 bytes of every outgoing nonce.
    nonce_counter: u64,
}

impl Session {
    /// Completes the handshake on the initiator side, after receiving a WHOAREYOU challenge.
    ///
    /// Generates an ephemeral key, derives the session keys from it and the remote node's static
    /// public key, and signs the challenge with the local static key. The returned
    /// [`HandshakeProof`] goes into the handshake packet, see
    /// [`encode_handshake_packet`](super::encode_handshake_packet).
    ///
    /// `challenge` is the challenge data of the received WHOAREYOU packet.
    pub fn initiator(
        local_key: &SecretKey,
        local_id: &NodeId,
        remote_id: &NodeId,
        remote_pubkey: &PublicKey,
        challenge: &ChallengeData,
    ) -> (Self, HandshakeProof) {
        let ephemeral_key = SecretKey::new(&mut rand::rng());
        Self::initiator_with_ephemeral_key(
            local_key,
            local_id,
            remote_id,
            remote_pubkey,
            challenge,
            &ephemeral_key,
        )
    }

    /// Completes the handshake on the recipient side, after receiving a handshake packet in
    /// response to the WHOAREYOU challenge it sent.
    ///
    /// `remote_pubkey` is the remote node's static public key, taken from the record in the
    /// handshake packet or from the locally known record. `challenge` is the challenge data of the
    /// WHOAREYOU packet that was sent to the remote node. `id_signature` and `ephemeral_pubkey`
    /// are the raw fields of the handshake packet.
    ///
    /// The signature is verified before any key derivation. Returns
    /// [`CryptoError::MalformedSignature`] if the signature is not a valid 64 byte compact
    /// signature, [`CryptoError::InvalidEphemeralKey`] if the ephemeral key is not a valid
    /// compressed secp256k1 key, and [`CryptoError::InvalidSignature`] if the signature was not
    /// made by `remote_pubkey` over this challenge, ephemeral key and local node id.
    pub fn recipient(
        local_key: &SecretKey,
        local_id: &NodeId,
        remote_id: &NodeId,
        remote_pubkey: &PublicKey,
        challenge: &ChallengeData,
        id_signature: &[u8],
        ephemeral_pubkey: &[u8],
    ) -> Result<Self, CryptoError> {
        let signature = <&[u8; ID_SIGNATURE_SIZE]>::try_from(id_signature)
            .ok()
            .and_then(|signature| Signature::from_compact(signature).ok())
            .ok_or(CryptoError::MalformedSignature)?;
        let ephemeral_bytes = <&[u8; EPHEMERAL_PUBKEY_SIZE]>::try_from(ephemeral_pubkey)
            .map_err(|_| CryptoError::InvalidEphemeralKey)?;

        let hash = id_signature_hash(challenge, ephemeral_bytes, local_id);
        signature
            .verify(secp256k1::Message::from_digest(hash), remote_pubkey)
            .map_err(|_| CryptoError::InvalidSignature)?;

        let ephemeral_key =
            PublicKey::from_slice(ephemeral_bytes).map_err(|_| CryptoError::InvalidEphemeralKey)?;
        let (initiator_key, recipient_key) =
            derive_keys(&ecdh(&ephemeral_key, local_key), remote_id, local_id, challenge);
        Ok(Self::from_keys(&recipient_key, &initiator_key))
    }

    /// Decrypts and authenticates a message in place.
    ///
    /// `nonce` and `authenticated_data` are the packet's message nonce and authenticated data,
    /// `ciphertext` is the encrypted message including the trailing authentication tag. Returns
    /// the plaintext, a prefix of `ciphertext`.
    ///
    /// Returns [`CryptoError::Decrypt`] if authentication fails, in which case `ciphertext` is left
    /// unchanged so that decryption can be retried with another session.
    pub fn decrypt_in_place<'a>(
        &self,
        nonce: &MessageNonce,
        authenticated_data: &[u8],
        ciphertext: &'a mut [u8],
    ) -> Result<&'a mut [u8], CryptoError> {
        let plaintext_len =
            ciphertext.len().checked_sub(GCM_TAG_SIZE).ok_or(CryptoError::Decrypt)?;
        let (plaintext, tag) = ciphertext.split_at_mut(plaintext_len);
        let tag = <&[u8; GCM_TAG_SIZE]>::try_from(&*tag).map_err(|_| CryptoError::Decrypt)?;
        self.decrypt
            .decrypt_inout_detached(nonce.into(), authenticated_data, plaintext.into(), tag.into())
            .map_err(|_| CryptoError::Decrypt)?;
        Ok(plaintext)
    }

    /// Initiator side of the handshake with a caller-chosen ephemeral key.
    pub(crate) fn initiator_with_ephemeral_key(
        local_key: &SecretKey,
        local_id: &NodeId,
        remote_id: &NodeId,
        remote_pubkey: &PublicKey,
        challenge: &ChallengeData,
        ephemeral_key: &SecretKey,
    ) -> (Self, HandshakeProof) {
        let ephemeral_pubkey = PublicKey::from_secret_key(ephemeral_key).serialize();
        let hash = id_signature_hash(challenge, &ephemeral_pubkey, remote_id);
        let id_signature = secp256k1::ecdsa::sign(secp256k1::Message::from_digest(hash), local_key)
            .serialize_compact();
        let (initiator_key, recipient_key) =
            derive_keys(&ecdh(remote_pubkey, ephemeral_key), local_id, remote_id, challenge);
        let session = Self::from_keys(&initiator_key, &recipient_key);
        (session, HandshakeProof { id_signature, ephemeral_pubkey })
    }

    /// Creates a session from raw keys.
    pub(crate) fn from_keys(
        encrypt_key: &[u8; SESSION_KEY_SIZE],
        decrypt_key: &[u8; SESSION_KEY_SIZE],
    ) -> Self {
        Self {
            encrypt: Aes128Gcm::new(encrypt_key.into()),
            decrypt: Aes128Gcm::new(decrypt_key.into()),
            nonce_counter: 0,
        }
    }

    /// Returns a fresh nonce for an outgoing message.
    ///
    /// The nonce is a 64-bit big-endian counter followed by 32 random bits. The counter makes
    /// nonces unique within the session: wrapping it would take 2^64 messages.
    pub(crate) fn next_nonce(&mut self) -> MessageNonce {
        self.nonce_counter = self.nonce_counter.wrapping_add(1);
        let mut nonce = MessageNonce::default();
        nonce[..8].copy_from_slice(&self.nonce_counter.to_be_bytes());
        nonce[8..].copy_from_slice(&rand::random::<[u8; 4]>());
        nonce
    }

    /// Encrypts a message in place and returns its authentication tag.
    ///
    /// Crate-private so that nonces only come from [`Session::next_nonce`] via the packet
    /// encoders, which rules out nonce reuse.
    pub(crate) fn encrypt_in_place(
        &self,
        nonce: &MessageNonce,
        authenticated_data: &[u8],
        plaintext: &mut [u8],
    ) -> Result<[u8; GCM_TAG_SIZE], CryptoError> {
        self.encrypt
            .encrypt_inout_detached(nonce.into(), authenticated_data, plaintext.into())
            .map(Into::into)
            .map_err(|_| CryptoError::Encrypt)
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("nonce_counter", &self.nonce_counter)
            .finish_non_exhaustive()
    }
}

/// The initiator's proof of identity, sent in the handshake packet.
///
/// Created by [`Session::initiator`] and consumed by
/// [`encode_handshake_packet`](super::encode_handshake_packet).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HandshakeProof {
    /// Signature over the challenge, the ephemeral public key and the recipient's node id.
    pub(crate) id_signature: [u8; ID_SIGNATURE_SIZE],
    /// Compressed ephemeral public key used for the key agreement.
    pub(crate) ephemeral_pubkey: [u8; EPHEMERAL_PUBKEY_SIZE],
}

/// Errors of the handshake and of message encryption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    /// The `id-signature` is not a valid 64 byte compact secp256k1 signature.
    #[error("malformed id signature")]
    MalformedSignature,
    /// The `id-signature` does not verify against the remote node's static public key.
    #[error("invalid id signature")]
    InvalidSignature,
    /// The ephemeral public key is not a valid 33 byte compressed secp256k1 public key.
    #[error("invalid ephemeral public key")]
    InvalidEphemeralKey,
    /// The message failed AES-GCM authentication.
    #[error("message decryption failed")]
    Decrypt,
    /// AES-GCM refused to encrypt the message because it exceeds the cipher's length limit.
    #[error("message encryption failed")]
    Encrypt,
}

/// Computes the ECDH shared secret: the compressed encoding of `public_key * secret_key`.
fn ecdh(public_key: &PublicKey, secret_key: &SecretKey) -> [u8; SHARED_SECRET_SIZE] {
    let point = secp256k1::ecdh::shared_secret_point(public_key, secret_key);
    let mut secret = [0; SHARED_SECRET_SIZE];
    // Compressed point prefix: 0x02 for even y, 0x03 for odd y.
    secret[0] = 0x02 | (point[63] & 1);
    secret[1..].copy_from_slice(&point[..32]);
    secret
}

/// Derives the `(initiator-key, recipient-key)` pair from the ECDH secret.
///
/// `prk = HKDF-Extract(salt = challenge-data, ikm = secret)` and
/// `key-data = HKDF-Expand(prk, "discovery v5 key agreement" || node-id-A || node-id-B)`, where A
/// is the initiator and B the recipient of the handshake.
fn derive_keys(
    secret: &[u8; SHARED_SECRET_SIZE],
    initiator_id: &NodeId,
    recipient_id: &NodeId,
    challenge: &ChallengeData,
) -> ([u8; SESSION_KEY_SIZE], [u8; SESSION_KEY_SIZE]) {
    let prk = hmac_sha256(challenge.as_bytes()).chain_update(secret).finalize().into_bytes();
    // The 32 byte output is a single SHA-256 block, so HKDF-Expand is one HMAC invocation:
    // `T(1) = HMAC(prk, info || 0x01)`.
    let key_data = hmac_sha256(&prk)
        .chain_update(KEY_AGREEMENT_TEXT)
        .chain_update(initiator_id.raw())
        .chain_update(recipient_id.raw())
        .chain_update([1])
        .finalize()
        .into_bytes();
    let mut initiator_key = [0; SESSION_KEY_SIZE];
    let mut recipient_key = [0; SESSION_KEY_SIZE];
    initiator_key.copy_from_slice(&key_data[..SESSION_KEY_SIZE]);
    recipient_key.copy_from_slice(&key_data[SESSION_KEY_SIZE..]);
    (initiator_key, recipient_key)
}

/// Creates an HMAC-SHA256 instance keyed with `key`, which must not exceed the block size.
///
/// HMAC zero-pads keys up to the block size, so padding here is equivalent and infallible.
fn hmac_sha256(key: &[u8]) -> Hmac<Sha256> {
    let mut padded = [0; HMAC_BLOCK_SIZE];
    padded[..key.len()].copy_from_slice(key);
    Hmac::new(Key::<Hmac<Sha256>>::from_slice(&padded))
}

/// Computes `sha256("discovery v5 identity proof" || challenge-data || ephemeral-pubkey ||
/// node-id-B)`, the digest signed by the `id-signature`.
fn id_signature_hash(
    challenge: &ChallengeData,
    ephemeral_pubkey: &[u8; EPHEMERAL_PUBKEY_SIZE],
    recipient_id: &NodeId,
) -> [u8; 32] {
    let hash: Output<Sha256> = Sha256::new()
        .chain_update(ID_SIGNATURE_TEXT)
        .chain_update(challenge.as_bytes())
        .chain_update(ephemeral_pubkey)
        .chain_update(recipient_id.raw())
        .finalize();
    hash.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{encode_whoareyou_packet, HeaderMask};
    use alloy_primitives::hex;

    /// Challenge data of the spec's key derivation and id signature vectors.
    const CHALLENGE: [u8; 63] = hex!(
        "000000000000000000000000000000006469736376350001010102030405060708090a0b0c00180102030405060708090a0b0c0d0e0f100000000000000000"
    );

    /// Node id A of the spec's test vectors.
    const NODE_ID_A: [u8; 32] =
        hex!("aaaa8419e9f49d0083561b48287df592939a8d19947d8c0ef88f2a4856a69fbb");

    /// Node id B of the spec's test vectors.
    const NODE_ID_B: [u8; 32] =
        hex!("bbbb9d047f0488c0b5a93c1c3f2d8bafc7c8ff337024a55434a0d0555de64db9");

    fn secret_key(bytes: [u8; 32]) -> SecretKey {
        SecretKey::from_secret_bytes(bytes).unwrap()
    }

    /// A node identity: static key, public key and node id.
    struct Node {
        key: SecretKey,
        pubkey: PublicKey,
        id: NodeId,
    }

    impl Node {
        fn random() -> Self {
            let key = SecretKey::new(&mut rand::rng());
            let pubkey = PublicKey::from_secret_key(&key);
            Self { key, pubkey, id: NodeId::from(pubkey) }
        }
    }

    /// Runs the handshake between initiator `a` and recipient `b`.
    fn handshake(a: &Node, b: &Node) -> (Session, Session, ChallengeData, HandshakeProof) {
        let challenge =
            encode_whoareyou_packet(&mut Vec::new(), &HeaderMask::new(&a.id), &[7; 12], 0);
        let (initiator, proof) = Session::initiator(&a.key, &a.id, &b.id, &b.pubkey, &challenge);
        let recipient = Session::recipient(
            &b.key,
            &b.id,
            &a.id,
            &a.pubkey,
            &challenge,
            &proof.id_signature,
            &proof.ephemeral_pubkey,
        )
        .unwrap();
        (initiator, recipient, challenge, proof)
    }

    /// Encrypts `plaintext` with `sender` and decrypts it with `receiver`.
    fn transfer(sender: &mut Session, receiver: &Session, plaintext: &[u8]) -> Vec<u8> {
        let nonce = sender.next_nonce();
        let mut buf = plaintext.to_vec();
        let tag = sender.encrypt_in_place(&nonce, b"ad", &mut buf).unwrap();
        buf.extend_from_slice(&tag);
        receiver.decrypt_in_place(&nonce, b"ad", &mut buf).unwrap().to_vec()
    }

    #[test]
    fn ecdh_vector() {
        let public_key = PublicKey::from_slice(&hex!(
            "039961e4c2356d61bedb83052c115d311acb3a96f5777296dcf297351130266231"
        ))
        .unwrap();
        let secret_key =
            secret_key(hex!("fb757dc581730490a1d7a00deea65e9b1936924caaea8f44d476014856b68736"));
        assert_eq!(
            ecdh(&public_key, &secret_key),
            hex!("033b11a2a1f214567e1537ce5e509ffd9b21373247f2a3ff6841f4976f53165e7e")
        );
    }

    #[test]
    fn key_derivation_vector() {
        let ephemeral_key =
            secret_key(hex!("fb757dc581730490a1d7a00deea65e9b1936924caaea8f44d476014856b68736"));
        let dest_pubkey = PublicKey::from_slice(&hex!(
            "0317931e6e0840220642f230037d285d122bc59063221ef3226b1f403ddc69ca91"
        ))
        .unwrap();
        let (initiator_key, recipient_key) = derive_keys(
            &ecdh(&dest_pubkey, &ephemeral_key),
            &NodeId::new(&NODE_ID_A),
            &NodeId::new(&NODE_ID_B),
            &ChallengeData(CHALLENGE),
        );
        assert_eq!(initiator_key, hex!("dccc82d81bd610f4f76d3ebe97a40571"));
        assert_eq!(recipient_key, hex!("ac74bb8773749920b0d3a8881c173ec5"));
    }

    #[test]
    fn id_signature_vector() {
        let static_key =
            secret_key(hex!("fb757dc581730490a1d7a00deea65e9b1936924caaea8f44d476014856b68736"));
        let ephemeral_pubkey =
            hex!("039961e4c2356d61bedb83052c115d311acb3a96f5777296dcf297351130266231");
        let expected = hex!(
            "94852a1e2318c4e5e9d422c98eaf19d1d90d876b29cd06ca7cb7546d0fff7b484fe86c09a064fe72bdbef73ba8e9c34df0cd2b53e9d65528c2c7f336d5dfc6e6"
        );
        let hash = id_signature_hash(
            &ChallengeData(CHALLENGE),
            &ephemeral_pubkey,
            &NodeId::new(&NODE_ID_B),
        );
        let signature = secp256k1::ecdsa::sign(secp256k1::Message::from_digest(hash), &static_key);
        assert_eq!(signature.serialize_compact(), expected);

        // The recipient accepts the vector signature, then derives keys from the ephemeral key.
        Session::recipient(
            &SecretKey::new(&mut rand::rng()),
            &NodeId::new(&NODE_ID_B),
            &NodeId::new(&NODE_ID_A),
            &PublicKey::from_secret_key(&static_key),
            &ChallengeData(CHALLENGE),
            &expected,
            &ephemeral_pubkey,
        )
        .unwrap();
    }

    #[test]
    fn aes_gcm_vector() {
        let key = hex!("9f2d77db7004bf8a1a85107ac686990b");
        let nonce = hex!("27b5af763c446acd2749fe8e");
        let ad = hex!("93a7400fa0d6a694ebc24d5cf570f65d04215b6ac00757875e3f3a5f42107903");
        let session = Session::from_keys(&key, &key);

        let mut buf = hex!("01c20101").to_vec();
        let tag = session.encrypt_in_place(&nonce, &ad, &mut buf).unwrap();
        buf.extend_from_slice(&tag);
        assert_eq!(buf, hex!("a5d12a2d94b8ccb3ba55558229867dc13bfa3648"));

        assert_eq!(session.decrypt_in_place(&nonce, &ad, &mut buf).unwrap(), hex!("01c20101"));
    }

    #[test]
    fn handshake_round_trip() {
        let (a, b) = (Node::random(), Node::random());
        let (mut initiator, mut recipient, ..) = handshake(&a, &b);
        assert_eq!(transfer(&mut initiator, &recipient, b"ping"), b"ping");
        assert_eq!(transfer(&mut recipient, &initiator, b"pong"), b"pong");
        assert_eq!(transfer(&mut initiator, &recipient, b""), b"");
    }

    #[test]
    fn handshake_rejects_wrong_inputs() {
        let (a, b) = (Node::random(), Node::random());
        let (_, _, challenge, proof) = handshake(&a, &b);
        let recipient = |remote_pubkey: &PublicKey,
                         challenge: &ChallengeData,
                         id_signature: &[u8],
                         ephemeral_pubkey: &[u8]| {
            Session::recipient(
                &b.key,
                &b.id,
                &a.id,
                remote_pubkey,
                challenge,
                id_signature,
                ephemeral_pubkey,
            )
            .map(|_| ())
        };

        let mut other_challenge = challenge;
        other_challenge.0[40] ^= 1;
        assert_eq!(
            recipient(&a.pubkey, &other_challenge, &proof.id_signature, &proof.ephemeral_pubkey),
            Err(CryptoError::InvalidSignature)
        );

        let mut signature = proof.id_signature;
        signature[63] ^= 1;
        assert_eq!(
            recipient(&a.pubkey, &challenge, &signature, &proof.ephemeral_pubkey),
            Err(CryptoError::InvalidSignature)
        );

        assert_eq!(
            recipient(
                &Node::random().pubkey,
                &challenge,
                &proof.id_signature,
                &proof.ephemeral_pubkey
            ),
            Err(CryptoError::InvalidSignature)
        );

        assert_eq!(
            recipient(&a.pubkey, &challenge, &proof.id_signature[..63], &proof.ephemeral_pubkey),
            Err(CryptoError::MalformedSignature)
        );
        assert_eq!(
            recipient(&a.pubkey, &challenge, &[0xff; 64], &proof.ephemeral_pubkey),
            Err(CryptoError::MalformedSignature)
        );

        assert_eq!(
            recipient(&a.pubkey, &challenge, &proof.id_signature, &proof.ephemeral_pubkey[..32]),
            Err(CryptoError::InvalidEphemeralKey)
        );

        // A correctly signed ephemeral key that is not a curve point.
        let bad_ephemeral = [0x05; EPHEMERAL_PUBKEY_SIZE];
        let hash = id_signature_hash(&challenge, &bad_ephemeral, &b.id);
        let signature = secp256k1::ecdsa::sign(secp256k1::Message::from_digest(hash), &a.key);
        assert_eq!(
            recipient(&a.pubkey, &challenge, &signature.serialize_compact(), &bad_ephemeral),
            Err(CryptoError::InvalidEphemeralKey)
        );
    }

    #[test]
    fn decrypt_failure_leaves_ciphertext_unchanged() {
        let (a, b) = (Node::random(), Node::random());
        let (mut initiator, ..) = handshake(&a, &b);
        let (_, other_recipient, ..) = handshake(&a, &b);

        let nonce = initiator.next_nonce();
        let mut buf = b"message".to_vec();
        let tag = initiator.encrypt_in_place(&nonce, b"ad", &mut buf).unwrap();
        buf.extend_from_slice(&tag);
        let ciphertext = buf.clone();

        assert_eq!(
            other_recipient.decrypt_in_place(&nonce, b"ad", &mut buf),
            Err(CryptoError::Decrypt)
        );
        assert_eq!(buf, ciphertext);
        assert_eq!(
            other_recipient.decrypt_in_place(&nonce, b"ad", &mut buf[..GCM_TAG_SIZE - 1]),
            Err(CryptoError::Decrypt)
        );
    }

    #[test]
    fn nonces_are_unique() {
        let mut session = Session::from_keys(&[0; 16], &[0; 16]);
        let first = session.next_nonce();
        let second = session.next_nonce();
        assert_eq!(first[..8], 1u64.to_be_bytes());
        assert_eq!(second[..8], 2u64.to_be_bytes());
    }
}
