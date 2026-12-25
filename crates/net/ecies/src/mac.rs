//! # Ethereum MAC Module
//!
//! This module provides the implementation of the Ethereum MAC (Message Authentication Code)
//! construction, as specified in the Ethereum `RLPx` protocol.
//!
//! The Ethereum MAC is a nonstandard MAC construction that utilizes AES-256 (as a block cipher)
//! and Keccak-256. It is specifically designed for messages of 128 bits in length and is not
//! intended for general MAC use.
//!
//! For more information, refer to the [Ethereum MAC specification](https://github.com/ethereum/devp2p/blob/master/rlpx.md#mac).

use aes::{
    cipher::{BlockCipherEncrypt, KeyInit},
    Aes256Enc,
};
use alloy_primitives::{Keccak256, B128, B256, KECCAK256_EMPTY};

/// [`Ethereum MAC`](https://github.com/ethereum/devp2p/blob/master/rlpx.md#mac) state.
///
/// The ethereum MAC is a cursed MAC construction.
///
/// The ethereum MAC is a nonstandard MAC construction that uses AES-256 (without a mode, as a
/// block cipher) and Keccak-256. However, it only ever encrypts messages that are 128 bits long,
/// and is not defined as a general MAC.
#[derive(Debug)]
pub struct MAC {
    /// AES-256 block cipher keyed with the MAC secret.
    ///
    /// The secret is fixed for the lifetime of the connection, so the key schedule is expanded
    /// once here instead of on every header/body update.
    aes: Aes256Enc,
    hasher: Keccak256,
    /// First 128 bits of the current keccak256 hash.
    ///
    /// Kept because the tag of a frame's body is also an input of the next frame's header tag.
    digest: B128,
}

impl MAC {
    /// Initialize the MAC with the given secret
    pub fn new(secret: B256) -> Self {
        Self {
            aes: Aes256Enc::new((&secret.0).into()),
            hasher: Keccak256::new(),
            digest: B128::from_slice(&KECCAK256_EMPTY[..16]),
        }
    }

    /// Updates the internal keccak256 hasher with the given data and recomputes the digest.
    pub fn update(&mut self, data: &[u8]) {
        self.hasher.update(data);
        self.digest = B128::from_slice(&self.hasher.clone().finalize()[..16]);
    }

    /// Accumulate the given header bytes into the MAC's internal state.
    pub fn update_header(&mut self, data: &[u8; 16]) {
        let mut encrypted = self.digest;

        self.aes.encrypt_block((&mut encrypted.0).into());
        self.update((encrypted ^ B128::from(data)).as_slice());
    }

    /// Accumulate the given message body into the MAC's internal state.
    pub fn update_body(&mut self, data: &[u8]) {
        self.update(data);
        let prev = self.digest;
        let mut encrypted = prev;

        self.aes.encrypt_block((&mut encrypted.0).into());
        self.update((encrypted ^ prev).as_slice());
    }

    /// Returns the first 128 bits of the keccak256 hash over all data so far.
    pub const fn digest(&self) -> B128 {
        self.digest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;

    #[test]
    fn frame_tags_match_spec() {
        let secret = B256::repeat_byte(1);
        let aes = Aes256Enc::new((&secret.0).into());
        let digest = |hashed: &[u8]| B128::from_slice(&keccak256(hashed)[..16]);
        let encrypt = |mut block: B128| {
            aes.encrypt_block((&mut block.0).into());
            block
        };

        let mut mac = MAC::new(secret);
        let mut hashed = Vec::new();
        assert_eq!(mac.digest(), digest(&hashed));
        mac.update(b"init");
        hashed.extend(b"init");
        for byte in 2..5 {
            let header = [byte; 16];
            let seed = encrypt(digest(&hashed)) ^ B128::from(header);
            hashed.extend(seed);
            mac.update_header(&header);
            assert_eq!(mac.digest(), digest(&hashed));

            let body = [byte; 32];
            hashed.extend(body);
            let seed = encrypt(digest(&hashed)) ^ digest(&hashed);
            hashed.extend(seed);
            mac.update_body(&body);
            assert_eq!(mac.digest(), digest(&hashed));
        }
    }
}
