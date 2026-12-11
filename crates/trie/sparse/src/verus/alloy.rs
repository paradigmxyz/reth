//! The trusted boundary to `alloy-trie`.
//!
//! Each declaration states, in terms of [`super::mpt`], what an `alloy-trie` function returns.
//! Verus takes them on trust. They are backed by tests in `arena::reference`, which compare
//! `alloy-trie`'s encoders with an executable encoder that Verus proves equal to [`super::mpt`].
//!
//! `RlpNode` and `Nibbles` are opaque; verified code sees them only through [`rlp_node_bytes`]
//! and [`nibbles`].

use super::mpt::*;
use alloc::vec::Vec;
use core::ops::Deref;
use reth_trie_common::{ExtensionNodeRef, LeafNodeRef, Nibbles, RlpNode};
use vstd::prelude::*;

verus! {

/// Opaque: alloy-trie's encoded node reference.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExRlpNode(RlpNode);

/// Opaque: a nibble path.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExNibbles(Nibbles);

/// The bytes an `RlpNode` holds: an inline node encoding, or `0xa0` followed by a hash.
pub uninterp spec fn rlp_node_bytes(n: RlpNode) -> Seq<u8>;

/// The nibbles of a path.
pub uninterp spec fn nibbles(n: Nibbles) -> Seq<u8>;

/// TRUSTED: a `Nibbles` value holds at most 64 nibbles.
pub broadcast axiom fn axiom_nibbles(n: Nibbles)
    ensures
        is_nibbles(#[trigger] nibbles(n)),
        nibbles(n).len() <= 64,
;

/// TRUSTED: `RlpNode`'s `Clone` is a bitwise copy.
pub assume_specification[ <RlpNode as Clone>::clone ](n: &RlpNode) -> (r: RlpNode)
    ensures
        r == *n,
;

/// TRUSTED: an `RlpNode` derefs to its bytes.
pub assume_specification[ <RlpNode as Deref>::deref ](n: &RlpNode) -> (r: &<RlpNode as Deref>::Target)
    ensures
        r@ == rlp_node_bytes(*n),
;

/// Transparent: a borrowed leaf node.
#[verifier::external_type_specification]
pub struct ExLeafNodeRef<'a>(LeafNodeRef<'a>);

/// Transparent: a borrowed extension node.
#[verifier::external_type_specification]
pub struct ExExtensionNodeRef<'a>(ExtensionNodeRef<'a>);

/// TRUSTED: `ExtensionNodeRef::new` borrows its fields.
pub assume_specification<'a>[ ExtensionNodeRef::<'a>::new ](
    key: &'a Nibbles,
    child: &'a [u8],
) -> (r: ExtensionNodeRef<'a>)
    ensures
        r.key == key,
        r.child == child,
;

/// TRUSTED: `LeafNodeRef::rlp` appends the leaf's RLP encoding to `buf` and returns the reference
/// to everything `buf` then holds (`RlpNode::from_rlp`). Callers clear `buf` first.
pub assume_specification<'a>[ LeafNodeRef::<'a>::rlp ](node: &LeafNodeRef<'a>, buf: &mut Vec<u8>) -> (r: RlpNode)
    ensures
        final(buf)@ == old(buf)@ + leaf_rlp(nibbles(*node.key), node.value@),
        rlp_node_bytes(r) == node_ref(final(buf)@),
;

/// TRUSTED: `ExtensionNodeRef::rlp` appends the extension's RLP encoding to `buf` and returns the
/// reference to everything `buf` then holds. Callers clear `buf` first.
pub assume_specification<'a>[ ExtensionNodeRef::<'a>::rlp ](
    node: &ExtensionNodeRef<'a>,
    buf: &mut Vec<u8>,
) -> (r: RlpNode)
    ensures
        final(buf)@ == old(buf)@ + extension_rlp(nibbles(*node.key), node.child@),
        rlp_node_bytes(r) == node_ref(final(buf)@),
;

} // verus!
