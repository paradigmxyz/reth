use crate::proof_v2::DeferredValueEncoder;
use alloy_rlp::Encodable;
use reth_execution_errors::trie::StateProofError;
use reth_trie_common::{
    BranchNode, BranchNodeMasks, ExtensionNode, LeafNode, LeafNodeRef, Nibbles, ProofTrieNode,
    RlpNode, TrieMask, TrieNode,
};

/// A trie node which is the child of a branch in the trie.
#[derive(Debug)]
pub(crate) enum ProofTrieBranchChild<RF> {
    /// A leaf node whose value has yet to be calculated and encoded.
    Leaf {
        /// The short key of the leaf.
        short_key: Nibbles,
        /// The [`DeferredValueEncoder`] which will encode the leaf's value.
        value: RF,
    },
    /// A branch node whose children have already been flattened into [`RlpNode`]s.
    Branch {
        /// The node itself, for use during RLP encoding.
        node: BranchNode,
        /// Short key of the separate parent extension, if any.
        short_key: Nibbles,
        /// Bitmasks carried over from cached `BranchNodeCompact` values, if any.
        masks: Option<BranchNodeMasks>,
    },
    /// A node whose type is not known, as it has already been converted to an [`RlpNode`].
    RlpNode {
        /// The RLP-encoded node.
        node: RlpNode,
        /// The path from the parent branch's child nibble to the encoded node. This field can only
        /// be set if `node` was sourced from the hashes of a cached branch, and therefore we know
        /// that it is a blinded branch.
        short_key: Nibbles,
        /// Whether this node contributes to its parent's hash mask when it is a direct child.
        hash_mask_bit: bool,
        /// Whether this node contributes to its parent's tree mask.
        tree_mask_bit: bool,
    },
    /// A node that has already been pushed to `ProofCalculator::retained_proofs` at `proof_idx`
    /// and whose RLP/Keccak encoding is deferred to `pop_branch` for SIMD batching.
    RetainedNode {
        /// Index into `ProofCalculator::retained_proofs`.
        proof_idx: usize,
        /// Whether this node contributes to its parent's hash mask when it is a direct child.
        hash_mask_bit: bool,
        /// Whether this node contributes to its parent's tree mask.
        tree_mask_bit: bool,
    },
}

impl<RF: DeferredValueEncoder> ProofTrieBranchChild<RF> {
    /// Converts this child into its RLP node representation.
    ///
    /// This potentially also returns an `RlpNode` buffer which can be re-used for other
    /// [`ProofTrieBranchChild`]s.
    #[cfg(test)]
    pub(crate) fn into_rlp(
        self,
        buf: &mut Vec<u8>,
    ) -> Result<(RlpNode, Option<Vec<RlpNode>>), StateProofError> {
        match self {
            Self::Leaf { short_key, value } => {
                // RLP encode the value itself
                value.encode(buf)?;
                let value_enc_len = buf.len();

                // Determine the required buffer size for the encoded leaf
                let leaf_enc_len = LeafNodeRef::new(&short_key, buf).length();

                // We want to re-use buf for the encoding of the leaf node as well. To do this we
                // will keep appending to it, leaving the already encoded value in-place. First we
                // must ensure the buffer is big enough, then we'll split.
                buf.resize(value_enc_len + leaf_enc_len, 0);

                // SAFETY we have just resized the above to be greater than `value_enc_len`, so it
                // must be in-bounds.
                let (value_buf, mut leaf_buf) =
                    unsafe { buf.split_at_mut_unchecked(value_enc_len) };

                // Encode the leaf into the right side of the split buffer, and return the RlpNode.
                LeafNodeRef::new(&short_key, value_buf).encode(&mut leaf_buf);
                Ok((RlpNode::from_rlp(&buf[value_enc_len..]), None))
            }
            Self::Branch { node, short_key, .. } => {
                encode_branch_node_into(&node.stack, node.state_mask, buf);
                let branch_rlp = RlpNode::from_rlp(buf);
                if short_key.is_empty() {
                    return Ok((branch_rlp, Some(node.stack)));
                }
                buf.clear();
                encode_extension_node_into(short_key, branch_rlp.as_slice(), buf);
                Ok((RlpNode::from_rlp(buf), Some(node.stack)))
            }
            Self::RlpNode { node, short_key, hash_mask_bit, .. } => {
                if short_key.is_empty() {
                    return Ok((node, None))
                }

                // Only branch hashes sourced from a cached hash mask can have an external short
                // key. Other committed nodes already encode their key internally.
                debug_assert!(hash_mask_bit);
                encode_extension_node_into(short_key, node.as_slice(), buf);
                Ok((RlpNode::from_rlp(buf), None))
            }
            Self::RetainedNode { .. } => Err(StateProofError::TrieInconsistency(
                "into_rlp called on deferred retained node".to_string(),
            )),
        }
    }

    /// Converts this child into a proof node and its separate child branch, if any.
    ///
    /// The optional branch precedes the returned extension in depth-first order.
    ///
    /// # Errors
    ///
    /// Returns [`StateProofError::TrieInconsistency`] if called on a [`Self::RlpNode`].
    pub(crate) fn into_proof_trie_node(
        self,
        path: Nibbles,
        buf: &mut Vec<u8>,
    ) -> Result<(ProofTrieNode, Option<ProofTrieNode>), StateProofError> {
        let (node, masks) = match self {
            Self::Leaf { short_key, value } => {
                value.encode(buf)?;
                // Counter-intuitively a clone is better here than a `core::mem::take`. If we take
                // the buffer then future RLP-encodes will need to re-allocate a new one, and
                // RLP-encodes after those may need a bigger buffer and therefore re-alloc again.
                //
                // By cloning here we do a single allocation of exactly the size we need to take
                // this value, and the passed in buffer can remain with whatever large capacity it
                // already has.
                let rlp_val = buf.clone();
                (TrieNode::Leaf(LeafNode::new(short_key, rlp_val)), None)
            }
            Self::Branch { node, short_key, masks } => {
                if short_key.is_empty() {
                    (TrieNode::Branch(node), masks)
                } else {
                    encode_branch_node_into(&node.stack, node.state_mask, buf);
                    let child = RlpNode::from_rlp(buf);
                    let branch = ProofTrieNode {
                        path: path.join(&short_key),
                        node: TrieNode::Branch(node),
                        masks,
                    };
                    let extension = ProofTrieNode {
                        path,
                        node: TrieNode::Extension(ExtensionNode::new(short_key, child)),
                        masks: None,
                    };
                    return Ok((extension, Some(branch)));
                }
            }
            // Cached hashes cannot be retained as proof nodes: targeted children are recalculated,
            // while untargeted children are either combined into a branch or discarded. Reaching
            // this arm means inconsistent cached trie data left a blinded node as the local root.
            Self::RlpNode { .. } | Self::RetainedNode { .. } => {
                return Err(StateProofError::TrieInconsistency(
                    "cannot convert RLP node to proof node".to_string(),
                ))
            }
        };

        Ok((ProofTrieNode { node, path, masks }, None))
    }

    /// Returns the child's short key.
    pub(crate) const fn short_key(&self) -> &Nibbles {
        static EMPTY: Nibbles = Nibbles::new();
        match self {
            Self::Leaf { short_key, .. } |
            Self::Branch { short_key, .. } |
            Self::RlpNode { short_key, .. } => short_key,
            Self::RetainedNode { .. } => &EMPTY,
        }
    }

    /// Returns this child's hash and tree mask contributions.
    pub(crate) fn mask_bits(&self) -> (bool, bool) {
        match self {
            Self::Leaf { .. } => (false, false),
            Self::Branch { node, short_key, masks } => (
                short_key.is_empty() && node.length() >= 32,
                masks.is_some_and(|masks| !masks.is_empty()),
            ),
            Self::RlpNode { short_key, hash_mask_bit, tree_mask_bit, .. } => {
                (*hash_mask_bit && short_key.is_empty(), *tree_mask_bit)
            }
            Self::RetainedNode { hash_mask_bit, tree_mask_bit, .. } => {
                (*hash_mask_bit, *tree_mask_bit)
            }
        }
    }

    /// Trims the given number of nibbles off the head of the short key.
    ///
    /// # Panics
    ///
    /// - If the given len is longer than the short key
    pub(crate) fn trim_short_key_prefix(&mut self, len: usize) {
        match self {
            Self::Leaf { short_key, .. } |
            Self::Branch { short_key, .. } |
            Self::RlpNode { short_key, .. } => {
                *short_key = trim_nibbles_prefix(short_key, len);
            }
            Self::RetainedNode { .. } => {
                debug_assert_eq!(len, 0);
            }
        }
    }
}

/// Encodes a branch node directly into `out` with a single capacity reservation, avoiding
/// per-slot dynamic dispatch and capacity checks.
#[inline]
pub(crate) fn encode_branch_node_into(stack: &[RlpNode], state_mask: TrieMask, out: &mut Vec<u8>) {
    debug_assert_eq!(stack.len(), state_mask.count_ones() as usize);
    let mut payload_len = (16 - stack.len()) + 1;
    for node in stack {
        payload_len += node.len();
    }
    let header_len = if payload_len < 56 {
        1
    } else if payload_len < 256 {
        2
    } else {
        3
    };
    let total_len = header_len + payload_len;
    let base = out.len();
    out.reserve(total_len);

    // SAFETY: `out` has reserved at least `total_len` additional bytes starting at `base`.
    // Each write stays strictly within `[base, base + total_len)` and `dst` advances by exactly
    // `total_len` bytes before `set_len`.
    unsafe {
        let mut dst = out.as_mut_ptr().add(base);
        if payload_len < 56 {
            *dst = 0xc0 + payload_len as u8;
            dst = dst.add(1);
        } else if payload_len < 256 {
            *dst = 0xf8;
            *dst.add(1) = payload_len as u8;
            dst = dst.add(2);
        } else {
            *dst = 0xf9;
            *dst.add(1) = (payload_len >> 8) as u8;
            *dst.add(2) = payload_len as u8;
            dst = dst.add(3);
        }

        let mask = state_mask.get();
        let mut idx = 0usize;
        for nibble in 0u8..16 {
            if (mask & (1u16 << nibble)) != 0 {
                let child = stack.get_unchecked(idx).as_slice();
                core::ptr::copy_nonoverlapping(child.as_ptr(), dst, child.len());
                dst = dst.add(child.len());
                idx += 1;
            } else {
                *dst = alloy_rlp::EMPTY_STRING_CODE;
                dst = dst.add(1);
            }
        }
        *dst = alloy_rlp::EMPTY_STRING_CODE;
        dst = dst.add(1);
        debug_assert_eq!(dst.offset_from(out.as_ptr().add(base)) as usize, total_len);
        out.set_len(base + total_len);
    }
}

/// Hex-prefix encodes `key` directly from `Nibbles`' packed `U256` without a per-nibble loop.
#[inline(always)]
fn encode_hp_path(mut key: Nibbles, is_leaf: bool) -> ([u8; 33], usize) {
    let len = key.len();
    let out_len = (len >> 1) + 1;
    let mut out = [0u8; 33];
    let u = *key.as_mut_uint_unchecked();
    if (len & 1) == 0 {
        out[0] = if is_leaf { 0x20 } else { 0x00 };
        if len > 0 {
            let be = u.to_be_bytes::<32>();
            // SAFETY: `len <= 64` so `len >> 1 <= 32` and `out_len <= 33`.
            unsafe {
                core::ptr::copy_nonoverlapping(be.as_ptr(), out.as_mut_ptr().add(1), len >> 1);
            }
        }
    } else {
        let be = (u >> 4usize).to_be_bytes::<32>();
        // SAFETY: `len <= 63` so `out_len <= 32`.
        unsafe {
            core::ptr::copy_nonoverlapping(be.as_ptr(), out.as_mut_ptr(), out_len);
        }
        out[0] |= if is_leaf { 0x30 } else { 0x10 };
    }
    (out, out_len)
}

/// Encodes a leaf node directly into `out` with a single capacity reservation.
#[inline]
pub(crate) fn encode_leaf_node_into(key: Nibbles, value: &[u8], out: &mut Vec<u8>) {
    let (hp, hp_len) = encode_hp_path(key, true);
    let key_rlp_len = if hp_len == 1 { 1 } else { 1 + hp_len };
    let val_len = value.len();
    let val_hdr_len = if val_len == 1 && value[0] < 0x80 {
        0
    } else if val_len < 56 {
        1
    } else if val_len < 256 {
        2
    } else {
        // Rare large value: fall back to standard encoder.
        LeafNodeRef::new(&key, value).encode(out);
        return;
    };
    let val_rlp_len = val_hdr_len + val_len;
    let payload_len = key_rlp_len + val_rlp_len;
    let list_hdr_len = if payload_len < 56 {
        1
    } else if payload_len < 256 {
        2
    } else {
        3
    };
    let total_len = list_hdr_len + payload_len;
    let base = out.len();
    out.reserve(total_len);

    // SAFETY: `out` reserved `total_len` bytes past `base`, and each write stays in-bounds.
    unsafe {
        let mut dst = out.as_mut_ptr().add(base);
        if payload_len < 56 {
            *dst = 0xc0 + payload_len as u8;
            dst = dst.add(1);
        } else if payload_len < 256 {
            *dst = 0xf8;
            *dst.add(1) = payload_len as u8;
            dst = dst.add(2);
        } else {
            *dst = 0xf9;
            *dst.add(1) = (payload_len >> 8) as u8;
            *dst.add(2) = payload_len as u8;
            dst = dst.add(3);
        }

        if hp_len == 1 {
            *dst = hp[0];
            dst = dst.add(1);
        } else {
            *dst = 0x80 + hp_len as u8;
            core::ptr::copy_nonoverlapping(hp.as_ptr(), dst.add(1), hp_len);
            dst = dst.add(1 + hp_len);
        }

        match val_hdr_len {
            0 => {
                *dst = value[0];
                dst = dst.add(1);
            }
            1 => {
                *dst = 0x80 + val_len as u8;
                core::ptr::copy_nonoverlapping(value.as_ptr(), dst.add(1), val_len);
                dst = dst.add(1 + val_len);
            }
            _ => {
                *dst = 0xb8;
                *dst.add(1) = val_len as u8;
                core::ptr::copy_nonoverlapping(value.as_ptr(), dst.add(2), val_len);
                dst = dst.add(2 + val_len);
            }
        }
        debug_assert_eq!(dst.offset_from(out.as_ptr().add(base)) as usize, total_len);
        out.set_len(base + total_len);
    }
}

/// Encodes an extension node directly into `out` with a single capacity reservation.
#[inline]
pub(crate) fn encode_extension_node_into(key: Nibbles, child_rlp: &[u8], out: &mut Vec<u8>) {
    let (hp, hp_len) = encode_hp_path(key, false);
    let key_rlp_len = if hp_len == 1 { 1 } else { 1 + hp_len };
    let payload_len = key_rlp_len + child_rlp.len();
    let list_hdr_len = if payload_len < 56 { 1 } else { 2 };
    let total_len = list_hdr_len + payload_len;
    let base = out.len();
    out.reserve(total_len);

    // SAFETY: `out` reserved `total_len` bytes past `base`, and `payload_len <= 34 + 33 < 256`.
    unsafe {
        let mut dst = out.as_mut_ptr().add(base);
        if payload_len < 56 {
            *dst = 0xc0 + payload_len as u8;
            dst = dst.add(1);
        } else {
            *dst = 0xf8;
            *dst.add(1) = payload_len as u8;
            dst = dst.add(2);
        }

        if hp_len == 1 {
            *dst = hp[0];
            dst = dst.add(1);
        } else {
            *dst = 0x80 + hp_len as u8;
            core::ptr::copy_nonoverlapping(hp.as_ptr(), dst.add(1), hp_len);
            dst = dst.add(1 + hp_len);
        }

        core::ptr::copy_nonoverlapping(child_rlp.as_ptr(), dst, child_rlp.len());
        dst = dst.add(child_rlp.len());
        debug_assert_eq!(dst.offset_from(out.as_ptr().add(base)) as usize, total_len);
        out.set_len(base + total_len);
    }
}

/// A single branch in the trie which is under construction. The actual child nodes of the branch
/// will be tracked as [`ProofTrieBranchChild`]s on a stack.
#[derive(Debug)]
pub(crate) struct ProofTrieBranch {
    /// The length of the parent extension node's short key. If zero then the branch's parent is
    /// not an extension but instead another branch.
    pub(crate) ext_len: u8,
    /// A mask tracking which child nibbles are set on the branch so far. There will be a single
    /// child on the stack for each set bit.
    pub(crate) state_mask: TrieMask,
}

/// Trims the first `len` nibbles from the head of the given `Nibbles`.
///
/// # Panics
///
/// Panics if the given `len` is greater than the length of the `Nibbles`.
pub(crate) fn trim_nibbles_prefix(n: &Nibbles, len: usize) -> Nibbles {
    debug_assert!(n.len() >= len);
    n.slice_unchecked(len, n.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proof_v2::value::StorageDeferredValueEncoder;
    use alloy_primitives::B256;

    #[test]
    fn branch_proofs_keep_extensions_separate() {
        for stack in [
            vec![RlpNode::from_rlp(&[0xc2, 0x20, 0x01]); 2],
            vec![RlpNode::word_rlp(&B256::repeat_byte(0x11)); 2],
        ] {
            let node = BranchNode::new(stack, TrieMask::new(0b11));
            let encoded_branch = alloy_rlp::encode(&node);
            let branch_rlp = RlpNode::from_rlp(&encoded_branch);
            let key = Nibbles::from_nibbles([2, 3]);
            let extension = ExtensionNode::new(key, branch_rlp);
            let masks =
                Some(BranchNodeMasks { hash_mask: TrieMask::new(1), tree_mask: TrieMask::new(2) });
            let child = ProofTrieBranchChild::<StorageDeferredValueEncoder>::Branch {
                node: node.clone(),
                short_key: key,
                masks,
            };
            let path = Nibbles::from_nibbles([1]);
            let (proof, branch) = child.into_proof_trie_node(path, &mut Vec::new()).unwrap();

            assert_eq!(
                proof,
                ProofTrieNode { path, node: TrieNode::Extension(extension.clone()), masks: None }
            );
            assert_eq!(
                branch,
                Some(ProofTrieNode {
                    path: path.join(&key),
                    node: TrieNode::Branch(node.clone()),
                    masks,
                })
            );
            let child = ProofTrieBranchChild::<StorageDeferredValueEncoder>::Branch {
                node,
                short_key: key,
                masks,
            };
            let (rlp, freed) = child.into_rlp(&mut Vec::new()).unwrap();
            assert_eq!(rlp, RlpNode::from_rlp(&alloy_rlp::encode(extension)));
            assert_eq!(freed.unwrap().len(), 2);
        }
    }

    #[test]
    fn test_trim_nibbles_prefix_basic() {
        // Create nibbles [1, 2, 3, 4, 5, 6]
        let nibbles = Nibbles::from_nibbles([1, 2, 3, 4, 5, 6]);

        // Trim first 2 nibbles
        let trimmed = trim_nibbles_prefix(&nibbles, 2);
        assert_eq!(trimmed.len(), 4);

        // Verify the remaining nibbles are [3, 4, 5, 6]
        assert_eq!(trimmed.get(0), Some(3));
        assert_eq!(trimmed.get(1), Some(4));
        assert_eq!(trimmed.get(2), Some(5));
        assert_eq!(trimmed.get(3), Some(6));
    }

    #[test]
    fn test_trim_nibbles_prefix_zero() {
        // Create nibbles [10, 11, 12, 13]
        let nibbles = Nibbles::from_nibbles([10, 11, 12, 13]);

        // Trim zero nibbles - should return identical nibbles
        let trimmed = trim_nibbles_prefix(&nibbles, 0);
        assert_eq!(trimmed, nibbles);
    }

    #[test]
    fn test_trim_nibbles_prefix_all() {
        // Create nibbles [1, 2, 3, 4]
        let nibbles = Nibbles::from_nibbles([1, 2, 3, 4]);

        // Trim all nibbles - should return empty
        let trimmed = trim_nibbles_prefix(&nibbles, 4);
        assert!(trimmed.is_empty());
    }

    #[test]
    fn test_trim_nibbles_prefix_empty() {
        // Create empty nibbles
        let nibbles = Nibbles::new();

        // Trim zero from empty - should return empty
        let trimmed = trim_nibbles_prefix(&nibbles, 0);
        assert!(trimmed.is_empty());
    }
}
