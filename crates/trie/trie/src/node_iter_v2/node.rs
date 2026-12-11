//! Stack entries and lending views of finalized nodes.

use super::{DeferredValueEncoder, Step};
use alloy_rlp::Encodable;
use reth_execution_errors::trie::TrieTraversalError;
use reth_trie_common::{
    BranchNode, BranchNodeMasks, ExtensionNode, ExtensionNodeRef, LeafNode, LeafNodeRef, Nibbles,
    RlpNode, TrieMask, TrieNode,
};

/// A finalized node. Dropping it leaves hashing deferred. Taking ownership transfers only the
/// buffers needed by this node; the iterator keeps what it needs to construct the parent.
pub(crate) struct VisitedNode<'a, RF> {
    pub(super) descriptor: NodeDescriptor,
    pub(super) children: &'a mut Vec<StackChild<RF>>,
    pub(super) free: &'a mut Vec<Vec<RlpNode>>,
    pub(super) buf: &'a mut Vec<u8>,
    pub(super) step: &'a mut Step,
}

impl<RF: DeferredValueEncoder> VisitedNode<'_, RF> {
    /// Absolute path to the start of this node, before the node's encoded short key.
    pub(crate) const fn path(&self) -> &Nibbles {
        &self.descriptor.path
    }

    /// Whether this is the subtrie's root. Its path can be nonempty, and a branch below a root
    /// extension is not itself the root.
    pub(crate) const fn is_root(&self) -> bool {
        self.descriptor.root
    }

    /// Takes ownership of the node and its masks. An encoding error stops the iterator.
    pub(crate) fn into_node(self) -> Result<OwnedTrieNode, TrieTraversalError> {
        let NodeDescriptor { path, part, root } = self.descriptor;
        if matches!(part, NodePart::EmptyRoot) {
            return Ok(OwnedTrieNode::empty_root())
        }

        let child = self.children.pop().expect("yielded node is on the child stack");
        let (hash_mask_bit, tree_mask_bit) = child.mask_bits();
        let mut remaining_key = Nibbles::new();
        self.buf.clear();
        let (node, masks) = match (part, child) {
            (NodePart::Leaf, StackChild::Leaf { short_key, value }) => {
                if let Err(err) = value.encode(self.buf) {
                    *self.step = Step::Done;
                    return Err(err)
                }
                // Keep the scratch buffer's capacity for encoding subsequent nodes.
                (TrieNode::Leaf(LeafNode::new(short_key, self.buf.clone())), None)
            }
            (NodePart::Branch, StackChild::Branch { node, short_key, masks }) => {
                remaining_key = short_key;
                (TrieNode::Branch(node), masks)
            }
            (NodePart::Extension, StackChild::Branch { node, short_key, .. }) => {
                node.encode(self.buf);
                let branch_rlp = RlpNode::from_rlp(self.buf);
                self.free.push(node.stack);
                (TrieNode::Extension(ExtensionNode::new(short_key, branch_rlp)), None)
            }
            (NodePart::Extension, StackChild::PendingExtension { branch, short_key, .. }) => {
                (TrieNode::Extension(ExtensionNode::new(short_key, branch)), None)
            }
            _ => unreachable!("descriptor corresponds to the top child"),
        };

        if !root {
            self.buf.clear();
            node.encode(self.buf);
            let encoded = RlpNode::from_rlp(self.buf);
            let child = if remaining_key.is_empty() {
                StackChild::RlpNode {
                    node: encoded,
                    short_key: remaining_key,
                    hash_mask_bit,
                    tree_mask_bit,
                }
            } else {
                StackChild::PendingExtension {
                    branch: encoded,
                    short_key: remaining_key,
                    tree_mask_bit,
                }
            };
            self.children.push(child);
        }
        Ok(OwnedTrieNode { path, node, masks })
    }
}

/// A finalized node and its traversal metadata, independent of how the caller uses it.
#[derive(Debug)]
pub(crate) struct OwnedTrieNode {
    /// Absolute path to the node.
    pub(crate) path: Nibbles,
    /// Decoded node at that path.
    pub(crate) node: TrieNode,
    /// Nonempty branch masks, including for a branch at the trie root.
    pub(crate) masks: Option<BranchNodeMasks>,
}

impl OwnedTrieNode {
    /// Returns the empty trie root.
    pub(crate) const fn empty_root() -> Self {
        Self { path: Nibbles::new(), node: TrieNode::EmptyRoot, masks: None }
    }
}

/// A child on the stack awaiting encoding or insertion into its parent.
#[derive(Debug)]
pub(super) enum StackChild<RF> {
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
        /// Hash and tree masks assembled from the children, if nonempty.
        masks: Option<BranchNodeMasks>,
    },
    /// A blinded or already-yielded node. It has no further nodes to yield.
    RlpNode {
        /// The RLP-encoded node.
        node: RlpNode,
        /// The key to the encoded child if it still needs an extension for hashing.
        short_key: Nibbles,
        /// Whether this node contributes to its parent's hash mask when it is a direct child.
        hash_mask_bit: bool,
        /// Whether this node contributes to its parent's tree mask.
        tree_mask_bit: bool,
    },
    /// A yielded branch whose extension is still pending.
    PendingExtension { branch: RlpNode, short_key: Nibbles, tree_mask_bit: bool },
}

impl<RF: DeferredValueEncoder> StackChild<RF> {
    /// Converts this child into its RLP node representation.
    ///
    /// This potentially also returns an `RlpNode` buffer which can be re-used for other
    /// [`StackChild`]s.
    pub(super) fn into_rlp(
        self,
        buf: &mut Vec<u8>,
    ) -> Result<(RlpNode, Option<Vec<RlpNode>>), TrieTraversalError> {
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
                node.encode(buf);
                let branch_rlp = RlpNode::from_rlp(buf);
                if short_key.is_empty() {
                    return Ok((branch_rlp, Some(node.stack)));
                }
                buf.clear();
                ExtensionNodeRef::new(&short_key, branch_rlp.as_slice()).encode(buf);
                Ok((RlpNode::from_rlp(buf), Some(node.stack)))
            }
            Self::RlpNode { node, short_key, .. } |
            Self::PendingExtension { branch: node, short_key, .. } => {
                if short_key.is_empty() {
                    return Ok((node, None))
                }

                ExtensionNodeRef::new(&short_key, node.as_slice()).encode(buf);
                Ok((RlpNode::from_rlp(buf), None))
            }
        }
    }

    /// Returns the child's short key.
    pub(super) const fn short_key(&self) -> &Nibbles {
        match self {
            Self::Leaf { short_key, .. } |
            Self::Branch { short_key, .. } |
            Self::RlpNode { short_key, .. } |
            Self::PendingExtension { short_key, .. } => short_key,
        }
    }

    /// Returns this child's hash and tree mask contributions.
    pub(super) fn mask_bits(&self) -> (bool, bool) {
        match self {
            Self::Leaf { .. } => (false, false),
            Self::Branch { node, short_key, masks } => (
                short_key.is_empty() && node.length() >= 32,
                masks.is_some_and(|masks| !masks.is_empty()),
            ),
            Self::RlpNode { short_key, hash_mask_bit, tree_mask_bit, .. } => {
                (*hash_mask_bit && short_key.is_empty(), *tree_mask_bit)
            }
            Self::PendingExtension { tree_mask_bit, .. } => (false, *tree_mask_bit),
        }
    }

    /// Trims the given number of nibbles off the head of the short key.
    ///
    /// # Panics
    ///
    /// - If the given len is longer than the short key
    pub(super) fn trim_short_key_prefix(&mut self, len: usize) {
        match self {
            Self::Leaf { short_key, .. } |
            Self::Branch { short_key, .. } |
            Self::RlpNode { short_key, .. } => {
                *short_key = trim_nibbles_prefix(short_key, len);
            }
            Self::PendingExtension { .. } => unreachable!("a yielded branch cannot be rebased"),
        }
    }
}

/// A branch under construction. Its children are tracked separately on the child stack.
#[derive(Debug)]
pub(super) struct BranchFrame {
    /// The length of the parent extension node's short key. If zero then the branch's parent is
    /// not an extension but instead another branch.
    pub(super) ext_len: u8,
    /// A mask tracking which child nibbles are set on the branch so far. There will be a single
    /// child on the stack for each set bit.
    pub(super) state_mask: TrieMask,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ChildProgress {
    Fresh,
    Extension,
    Complete,
}

pub(super) struct NodeDescriptor {
    path: Nibbles,
    part: NodePart,
    root: bool,
}

impl NodeDescriptor {
    pub(super) const fn empty_root() -> Self {
        Self { path: Nibbles::new(), part: NodePart::EmptyRoot, root: true }
    }

    #[inline]
    pub(super) fn next_from_child<RF>(
        progress: &mut ChildProgress,
        path: Nibbles,
        child: &StackChild<RF>,
        root: bool,
        include_extension_child: bool,
    ) -> Option<Self> {
        let part = match child {
            _ if *progress == ChildProgress::Complete => return None,
            StackChild::Leaf { .. } => NodePart::Leaf,
            StackChild::Branch { short_key, .. } if short_key.is_empty() => NodePart::Branch,
            StackChild::Branch { short_key, .. }
                if *progress == ChildProgress::Fresh && include_extension_child =>
            {
                *progress = ChildProgress::Extension;
                return Some(Self {
                    path: path.join(short_key),
                    part: NodePart::Branch,
                    root: false,
                })
            }
            StackChild::Branch { .. } | StackChild::PendingExtension { .. } => NodePart::Extension,
            StackChild::RlpNode { .. } => return None,
        };
        *progress = ChildProgress::Complete;
        Some(Self { path, part, root })
    }
}

#[derive(Clone, Copy)]
enum NodePart {
    Leaf,
    Branch,
    Extension,
    EmptyRoot,
}

/// Trims the first `len` nibbles from the head of the given `Nibbles`.
///
/// # Panics
///
/// Panics if the given `len` is greater than the length of the `Nibbles`.
pub(super) fn trim_nibbles_prefix(n: &Nibbles, len: usize) -> Nibbles {
    debug_assert!(n.len() >= len);
    n.slice_unchecked(len, n.len())
}

#[cfg(test)]
mod tests {
    use super::*;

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
