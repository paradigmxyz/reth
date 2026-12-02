//! Types related to sparse trie nodes and masks.

use crate::Nibbles;
use alloc::vec::Vec;
use alloy_primitives::{map::HashMap, B256};
use alloy_trie::{nodes::TrieNode, TrieMask};

/// Branch node masks containing `hash_mask` and `tree_mask`.
///
/// Consolidates `hash_mask` and `tree_mask` into a single struct, reducing `HashMap` overhead
/// when storing masks by path. Instead of two separate `HashMap<Nibbles, TrieMask>`,
/// we use a single `HashMap<Nibbles, BranchNodeMasks>`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BranchNodeMasks {
    /// Hash mask indicating which children are stored as hashes.
    pub hash_mask: TrieMask,
    /// Tree mask indicating which children are complete subtrees.
    pub tree_mask: TrieMask,
}

impl BranchNodeMasks {
    /// Creates masks from optional hash and tree masks.
    ///
    /// Returns `None` if both masks are `None`, otherwise defaults missing masks to empty.
    pub fn from_optional(hash_mask: Option<TrieMask>, tree_mask: Option<TrieMask>) -> Option<Self> {
        match (hash_mask, tree_mask) {
            (Some(h), Some(t)) => Some(Self { hash_mask: h, tree_mask: t }),
            (Some(h), None) => Some(Self { hash_mask: h, tree_mask: TrieMask::default() }),
            (None, Some(t)) => Some(Self { hash_mask: TrieMask::default(), tree_mask: t }),
            (None, None) => None,
        }
    }

    /// Returns true if both interior masks are empty.
    pub const fn is_empty(&self) -> bool {
        self.hash_mask.is_empty() && self.tree_mask.is_empty()
    }

    /// Updates this set of masks for `nibble` based on that child's mask bits.
    pub const fn set_child_bits(&mut self, nibble: u8, hash_mask_bit: bool, tree_mask_bit: bool) {
        if hash_mask_bit {
            self.hash_mask.set_bit(nibble);
        } else {
            self.hash_mask.unset_bit(nibble);
        }
        if tree_mask_bit {
            self.tree_mask.set_bit(nibble);
        } else {
            self.tree_mask.unset_bit(nibble);
        }
    }
}

/// Map from nibble path to branch node masks.
pub type BranchNodeMasksMap = HashMap<Nibbles, BranchNodeMasks>;

/// Carries all information needed by a sparse trie to reveal a particular node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofTrieNode {
    /// Path of the node.
    pub path: Nibbles,
    /// The node itself.
    pub node: TrieNode,
    /// Tree and hash masks for the node, if known.
    /// Both masks are always set together (from database branch nodes).
    pub masks: Option<BranchNodeMasks>,
}

impl ProofTrieNode {
    /// Creates a placeholder containing an empty root at the empty path.
    pub fn empty() -> Self {
        Self { path: Nibbles::default(), node: TrieNode::EmptyRoot, masks: None }
    }
}

/// Decoded masks and optional root hash of a [`alloy_trie::BranchNodeCompact`], without owning
/// its heap-allocated hash list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BranchNodeHeader {
    /// Bitmask indicating which child nibbles exist in the trie.
    pub state_mask: TrieMask,
    /// Bitmask indicating which child nibbles have persisted subtrie nodes.
    pub tree_mask: TrieMask,
    /// Bitmask indicating which child nibbles have cached hashes.
    pub hash_mask: TrieMask,
    /// Cached root hash when stored at the root path.
    pub root_hash: Option<B256>,
}

/// Decodes a compact-encoded `BranchNodeCompact` directly into a [`BranchNodeHeader`] and a
/// caller-owned `hashes_out` buffer (cleared first), avoiding per-node `Vec` and `Arc`
/// allocations.
#[inline]
pub fn decode_branch_node_compact_into(buf: &[u8], hashes_out: &mut Vec<B256>) -> BranchNodeHeader {
    const HASH_LEN: usize = B256::len_bytes();

    assert_eq!(buf.len() % HASH_LEN, 6);

    let state_mask = TrieMask::new(u16::from_be_bytes([buf[0], buf[1]]));
    let tree_mask = TrieMask::new(u16::from_be_bytes([buf[2], buf[3]]));
    let hash_mask = TrieMask::new(u16::from_be_bytes([buf[4], buf[5]]));

    let mut rest = &buf[6..];
    let mut num_hashes = rest.len() / HASH_LEN;
    let root_hash = (hash_mask.count_ones() as usize + 1 == num_hashes).then(|| {
        let hash = B256::from_slice(&rest[..HASH_LEN]);
        rest = &rest[HASH_LEN..];
        num_hashes -= 1;
        hash
    });

    hashes_out.clear();
    hashes_out.reserve(num_hashes);
    let hashes_bytes = HASH_LEN * num_hashes;
    // SAFETY: `hashes_out` was cleared and reserved for at least `num_hashes` elements,
    // `rest.len() == hashes_bytes`, and `B256` is `#[repr(transparent)]` over `[u8; 32]`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            rest.as_ptr(),
            hashes_out.as_mut_ptr().cast::<u8>(),
            hashes_bytes,
        );
        hashes_out.set_len(num_hashes);
    }

    BranchNodeHeader { state_mask, tree_mask, hash_mask, root_hash }
}
