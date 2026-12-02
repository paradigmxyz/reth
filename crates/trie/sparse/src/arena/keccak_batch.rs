//! Direct RLP encoders for the arena sparse trie, and a batch hasher that encodes leaves straight
//! into its Keccak input blocks.
//!
//! The SIMD Keccak-256 hashing itself lives in [`reth_trie_common::keccak_batch`].

use alloc::vec::Vec;
use alloy_primitives::B256;
use alloy_trie::nodes::{ExtensionNode, LeafNode};
use reth_trie_common::{keccak_batch, Nibbles, RlpNode};

/// RLP code for an empty byte string (`0x80`).
const EMPTY_STRING_CODE: u8 = 0x80;

/// [`keccak_batch::KeccakBatcher`] with a fast path that RLP-encodes leaves in place.
pub(super) struct KeccakBatcher<T: Copy>(keccak_batch::KeccakBatcher<T>);

impl<T: Copy> KeccakBatcher<T> {
    /// Creates a new batcher with the runtime-detected SIMD backend.
    #[inline]
    pub(super) fn new() -> Self {
        Self(keccak_batch::KeccakBatcher::new())
    }

    /// Creates a new batcher using an explicit backend.
    #[cfg(test)]
    pub(super) fn with_backend(backend: keccak_batch::KeccakBackend) -> Self {
        Self(keccak_batch::KeccakBatcher::with_backend(backend))
    }

    /// Encodes a leaf node directly into the batcher's one-block input when `value.len() <= 55`
    /// (all storage slots and typical accounts), avoiding an intermediate stack copy.
    ///
    /// Returns `Some(rlp_node)` when the encoded leaf is shorter than 32 bytes (embedded directly),
    /// or `None` once the leaf has been enqueued (and possibly flushed via `on_hash`).
    #[inline]
    pub(super) fn push_leaf_direct(
        &mut self,
        key: &Nibbles,
        value: &[u8],
        tag: T,
        spill_buf: &mut Vec<u8>,
        on_hash: &mut impl FnMut(T, B256),
    ) -> Option<RlpNode> {
        if value.len() <= 55 {
            let mut embedded = None;
            self.0.push_with(
                tag,
                |buf| {
                    // A leaf with `value.len() <= 55` encodes to at most
                    // 2 + 1 + 33 + 1 + 55 = 92 < 136 bytes.
                    let len = encode_leaf_short_into(key, value, buf);
                    if len < 32 {
                        embedded = Some(RlpNode::from_raw(&buf[..len]).expect("rlp len < 32"));
                        None
                    } else {
                        Some(len)
                    }
                },
                on_hash,
            );
            return embedded;
        }

        let mut stack_buf = [0u8; 136];
        let rlp = encode_leaf_rlp(key, value, &mut stack_buf, spill_buf);
        if rlp.len() < 32 {
            Some(RlpNode::from_raw(rlp).expect("rlp len < 32"))
        } else {
            self.0.push(rlp, tag, on_hash);
            None
        }
    }

    /// Enqueues `msg` for Keccak-256 hashing. May immediately invoke `on_hash` for completed
    /// batches.
    #[inline]
    pub(super) fn push(&mut self, msg: &[u8], tag: T, on_hash: &mut impl FnMut(T, B256)) {
        self.0.push(msg, tag, on_hash);
    }

    /// Hashes all remaining queued messages.
    #[inline]
    pub(super) fn flush(&mut self, on_hash: &mut impl FnMut(T, B256)) {
        self.0.flush(on_hash);
    }
}

/// Returns the number of bytes required to encode an RLP length prefix for `payload_len`.
#[inline]
const fn rlp_length_of_length(payload_len: usize) -> usize {
    if payload_len <= 55 {
        1
    } else {
        1 + (usize::BITS as usize / 8 - (payload_len.leading_zeros() as usize / 8))
    }
}

/// Appends an RLP string (`list = false`) or list (`list = true`) header to `out`.
#[inline]
fn push_rlp_header(out: &mut Vec<u8>, list: bool, payload_len: usize) {
    let base: u8 = if list { 0xc0 } else { EMPTY_STRING_CODE };
    if payload_len <= 55 {
        out.push(base + payload_len as u8);
    } else {
        let be = payload_len.to_be_bytes();
        let leading = (payload_len.leading_zeros() as usize) / 8;
        let len_bytes = &be[leading..];
        out.push(base + 55 + len_bytes.len() as u8);
        out.extend_from_slice(len_bytes);
    }
}

/// Writes the compact hex-prefix encoding of `nibbles` directly into `dst`, returning the number
/// of bytes written (`nibbles.len() / 2 + 1`).
///
/// Mirrors `alloy_trie::nodes::encode_path_leaf` without constructing an intermediate `SmallVec`.
#[inline]
fn encode_compact_path(nibbles: &Nibbles, is_leaf: bool, dst: &mut [u8]) -> usize {
    let mut n = *nibbles;
    let len = n.len();
    let out_len = len / 2 + 1;
    let (even_flag, odd_flag) = if is_leaf {
        (LeafNode::EVEN_FLAG, LeafNode::ODD_FLAG)
    } else {
        (ExtensionNode::EVEN_FLAG, ExtensionNode::ODD_FLAG)
    };
    let limbs = *n.as_mut_uint_unchecked().as_limbs();
    let mut tmp = [0u8; 36];
    if len & 1 != 0 {
        let shifted = [
            limbs[3] >> 4,
            (limbs[2] >> 4) | (limbs[3] << 60),
            (limbs[1] >> 4) | (limbs[2] << 60),
            (limbs[0] >> 4) | (limbs[1] << 60),
        ];
        tmp[0..8].copy_from_slice(&shifted[0].to_be_bytes());
        tmp[8..16].copy_from_slice(&shifted[1].to_be_bytes());
        tmp[16..24].copy_from_slice(&shifted[2].to_be_bytes());
        tmp[24..32].copy_from_slice(&shifted[3].to_be_bytes());
        tmp[0] |= odd_flag;
    } else {
        tmp[0] = even_flag;
        tmp[1..9].copy_from_slice(&limbs[3].to_be_bytes());
        tmp[9..17].copy_from_slice(&limbs[2].to_be_bytes());
        tmp[17..25].copy_from_slice(&limbs[1].to_be_bytes());
        tmp[25..33].copy_from_slice(&limbs[0].to_be_bytes());
    }
    dst[..out_len].copy_from_slice(&tmp[..out_len]);
    out_len
}

/// Encodes a leaf node with `value.len() <= 55` directly into `dst` (`dst.len() >= 92`),
/// returning the number of bytes written.
#[inline]
fn encode_leaf_short_into(key: &Nibbles, value: &[u8], dst: &mut [u8]) -> usize {
    let key_bytes_len = key.len() / 2 + 1;
    let rlp_key_len = if key_bytes_len == 1 { 1 } else { 1 + key_bytes_len };
    let val_len = value.len();
    debug_assert!(val_len <= 55);
    let rlp_val_len = if val_len == 1 && value[0] < EMPTY_STRING_CODE { 1 } else { 1 + val_len };
    let payload_len = rlp_key_len + rlp_val_len;
    let mut pos = if payload_len <= 55 {
        dst[0] = 0xc0 + payload_len as u8;
        1
    } else {
        dst[0] = 0xf8;
        dst[1] = payload_len as u8;
        2
    };

    if key_bytes_len > 1 {
        dst[pos] = EMPTY_STRING_CODE + key_bytes_len as u8;
        pos += 1;
    }
    pos += encode_compact_path(key, true, &mut dst[pos..]);

    if val_len == 1 && value[0] < EMPTY_STRING_CODE {
        dst[pos] = value[0];
        pos += 1;
    } else {
        dst[pos] = EMPTY_STRING_CODE + val_len as u8;
        pos += 1;
        dst[pos..pos + val_len].copy_from_slice(value);
        pos += val_len;
    }
    pos
}

/// RLP-encodes a leaf node directly into `stack_buf` when it fits (<= 136 bytes, true for all
/// storage slots and standard accounts), spilling to `spill_buf` only for oversized values.
#[inline]
pub(super) fn encode_leaf_rlp<'a>(
    key: &Nibbles,
    value: &[u8],
    stack_buf: &'a mut [u8; 136],
    spill_buf: &'a mut Vec<u8>,
) -> &'a [u8] {
    let key_bytes_len = key.len() / 2 + 1;
    let rlp_key_len = if key_bytes_len == 1 { 1 } else { 1 + key_bytes_len };
    let val_len = value.len();

    // Fast path: value <= 55 bytes (covers all storage slots and typical accounts).
    if val_len <= 55 {
        let pos = encode_leaf_short_into(key, value, stack_buf);
        return &stack_buf[..pos];
    }

    // General path for large leaf values (> 55 bytes).
    spill_buf.clear();
    let rlp_val_len = val_len + rlp_length_of_length(val_len);
    let payload_len = rlp_key_len + rlp_val_len;
    push_rlp_header(spill_buf, true, payload_len);
    let mut path_buf = [0u8; 33];
    let n = encode_compact_path(key, true, &mut path_buf);
    if n > 1 {
        spill_buf.push(EMPTY_STRING_CODE + n as u8);
    }
    spill_buf.extend_from_slice(&path_buf[..n]);
    push_rlp_header(spill_buf, false, val_len);
    spill_buf.extend_from_slice(value);
    spill_buf.as_slice()
}

/// RLP-encodes an extension node directly into `stack_buf`.
///
/// The maximum encoded extension size is 2 (list header) + 1 (key header) + 33 (key) + 33 (child)
/// = 69 bytes, so it always fits in the 80-byte stack buffer.
#[inline]
pub(super) fn encode_extension_rlp<'a>(
    key: &Nibbles,
    child_rlp: &[u8],
    stack_buf: &'a mut [u8; 80],
) -> &'a [u8] {
    let key_bytes_len = key.len() / 2 + 1;
    let rlp_key_len = if key_bytes_len == 1 { 1 } else { 1 + key_bytes_len };
    let payload_len = rlp_key_len + child_rlp.len();
    let mut pos = if payload_len <= 55 {
        stack_buf[0] = 0xc0 + payload_len as u8;
        1
    } else {
        stack_buf[0] = 0xf8;
        stack_buf[1] = payload_len as u8;
        2
    };

    if key_bytes_len > 1 {
        stack_buf[pos] = EMPTY_STRING_CODE + key_bytes_len as u8;
        pos += 1;
    }
    pos += encode_compact_path(key, false, &mut stack_buf[pos..]);
    stack_buf[pos..pos + child_rlp.len()].copy_from_slice(child_rlp);
    pos += child_rlp.len();
    &stack_buf[..pos]
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;
    use alloy_rlp::Encodable;
    use keccak_batch::KeccakBackend;
    use reth_trie_common::{ExtensionNodeRef, LeafNodeRef};

    #[test]
    fn push_leaf_direct_matches_reference_on_every_backend() {
        let values: Vec<Vec<u8>> = [0usize, 1, 2, 5, 20, 32, 33, 55, 56, 70, 110, 200, 600]
            .into_iter()
            .map(|len| (0..len).map(|i| (i * 7 + len) as u8).collect())
            .collect();
        let mut leaves = Vec::new();
        for key_len in [0usize, 1, 2, 7, 31, 32, 63, 64] {
            let key = Nibbles::from_nibbles_unchecked(
                (0..key_len).map(|i| ((i * 5 + 3) & 0xf) as u8).collect::<Vec<_>>(),
            );
            for value in &values {
                leaves.push((key, value.clone()));
            }
        }

        for backend in KeccakBackend::ALL.into_iter().filter(|backend| backend.is_supported()) {
            let mut batcher = KeccakBatcher::<usize>::with_backend(backend);
            let mut spill = Vec::new();
            let mut results = vec![None; leaves.len()];
            let mut on_hash = |idx: usize, hash: B256| {
                assert!(results[idx].is_none());
                results[idx] = Some(RlpNode::word_rlp(&hash));
            };
            let mut embedded = Vec::new();
            for (i, (key, value)) in leaves.iter().enumerate() {
                if let Some(node) =
                    batcher.push_leaf_direct(key, value, i, &mut spill, &mut on_hash)
                {
                    embedded.push((i, node));
                }
            }
            batcher.flush(&mut on_hash);
            for (i, node) in embedded {
                assert!(results[i].replace(node).is_none());
            }

            let mut rlp = Vec::new();
            for (i, (key, value)) in leaves.iter().enumerate() {
                rlp.clear();
                LeafNodeRef { key, value }.encode(&mut rlp);
                let expected = if rlp.len() < 32 {
                    RlpNode::from_raw(&rlp).unwrap()
                } else {
                    RlpNode::word_rlp(&keccak256(&rlp))
                };
                assert_eq!(results[i].as_ref(), Some(&expected), "{backend:?} leaf {i}");
            }
        }
    }

    #[test]
    fn direct_leaf_and_extension_rlp_match_reference() {
        let mut stack_leaf = [0u8; 136];
        let mut spill = Vec::new();
        let mut stack_ext = [0u8; 80];
        let mut ref_buf = Vec::new();

        for key_len in 0..=64 {
            let raw_nibbles: Vec<u8> = (0..key_len).map(|i| ((i * 5 + 3) & 0xf) as u8).collect();
            let key = Nibbles::from_nibbles_unchecked(raw_nibbles);

            for val in [
                vec![],
                vec![0x00],
                vec![0x7f],
                vec![0x80],
                vec![0xff],
                vec![1, 2, 3, 4],
                vec![0xab; 32],
                vec![0xcd; 55],
                vec![0xef; 56],
                vec![0x42; 200],
            ] {
                ref_buf.clear();
                LeafNodeRef { key: &key, value: &val }.encode(&mut ref_buf);
                let direct = encode_leaf_rlp(&key, &val, &mut stack_leaf, &mut spill);
                assert_eq!(
                    direct,
                    ref_buf.as_slice(),
                    "leaf mismatch key_len={key_len} val_len={}",
                    val.len()
                );
            }

            for child in [
                RlpNode::from_raw(&[0xc2, 0x01, 0x02]).unwrap(),
                RlpNode::word_rlp(&B256::repeat_byte(0x7a)),
            ] {
                ref_buf.clear();
                ExtensionNodeRef::new(&key, &child).encode(&mut ref_buf);
                let direct = encode_extension_rlp(&key, &child, &mut stack_ext);
                assert_eq!(direct, ref_buf.as_slice(), "ext mismatch key_len={key_len}");
            }
        }
    }
}
