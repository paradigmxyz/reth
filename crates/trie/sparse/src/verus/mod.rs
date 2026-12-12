//! Formal verification of this crate with [Verus](https://github.com/verus-lang/verus).
//!
//! Compiled only when Verus verifies the crate, which sets `cfg(verus_keep_ghost)`:
//!
//! ```sh
//! cargo verus verify -p reth-trie-sparse --features verus
//! ```
//!
//! Ordinary builds never see these modules or the `vstd` dependency, and the `verus_spec`
//! annotations on verified functions compile to nothing.
//!
//! The Merkle-Patricia trie node encoding spec (`alloy_trie::verus::mpt`) and the specs of
//! `alloy-trie`'s node encoders come from `alloy-trie` itself, which proves the leaf, extension and
//! branch encoders against that spec.
//!
//! What is verified so far, in `arena`:
//!
//! - `NodeArena`: inserting, removing, draining and indexing nodes, and the side table of blinded
//!   children, against a map-based model with a free-list invariant; no panics on the verified
//!   paths. `adopt_blinded` is verified; `sweep_blinded` and the iterators are not yet.
//! - `Index` and `BranchChild`: the tag-bit packing.
//! - Branch child bookkeeping: `set_child`, `remove_child`, `sibling_child` and `BranchChildIdx`.
//! - Hashing: the node encoders and the cursor walk in `update_cached_rlp` (`hash_trie`), which
//!   returns the MPT reference of the trie and leaves every cached node holding its own reference.
//!   The walk ends: each step caches a node that was not cached.
//! - Leaf updates: `split_and_insert_leaf`, `collapse_branch`, the removal of a revealed leaf, and
//!   inserting or updating a leaf, against specs of the nodes they leave behind.
//! - The leaf-update loop: `ArenaCursor::seek`, `pop`, `drain` and each step of a subtrie's
//!   `update_leaves` (`apply_leaf_update`) keep `upd_inv`: the revealed nodes form a labelled tree
//!   and every cached node holds its MPT reference, except nodes on the cursor's stack below a
//!   dirty entry. `drain` then leaves the cache coherent, which is what `hash_trie` requires, so
//!   the root it computes after any sequence of updates is the MPT reference of the updated trie.
//! - A subtrie's `update_leaves` (`apply_leaf_updates`) and hashing keep `sub_inv`: the subtrie is
//!   a labelled tree rooted at its path, every leaf is complete and the cache is coherent. So the
//!   update → hash cycle can repeat any number of times. Trusted around it: the
//!   key and parent of each proof request, the runtime room check `assert_room`, and the caller's
//!   promise that every update path is 64 nibbles long and starts with the subtrie's path.
//!   `sub_inv` is assumed, not proven, for new subtries and after the sweep that ends a prune;
//!   revealing keeps it (below). The upper trie's wrapping and unwrapping of subtries is not
//!   covered (see below).
//! - What the updates do to the keys (`kv_proofs`): `look(arena, node, key)` follows a key down the
//!   revealed trie to a leaf's value, to no leaf, or to a blinded node that hides the answer. After
//!   `apply_leaf_update` the updated key looks up the new value (nothing, for a removal; what it
//!   did, for a touched leaf), every other key looks up what it did, and a step that asks for a
//!   proof changes no lookup. Across `apply_leaf_updates`, keys that no update names keep their
//!   lookup. This rests on `seek` keeping the stack on the path (`on_path`): the extension keys of
//!   the entries spell out the path down to the head.
//! - The root as the MPT root of the key/value map (`root_proofs`): `mpt_ref(m, l)` is the
//!   reference of the canonical MPT holding a map of `l`-nibble keys, written from the map alone.
//!   `view` is the map a subtrie holds: its revealed leaves, plus, below each node that is not
//!   revealed, the keys of an outside map `n`. When the trie is in canonical form (`canon`: every
//!   branch has two children, every extension a key) and every hidden node holds the reference of
//!   `n`'s keys below it (`hid_ok`), the reference the trie computes is `mpt_ref(view)`, so the
//!   root `hash_trie` returns is the MPT root of that map. `sub_inv` now includes `canon`: every
//!   update step keeps it (a split makes a two-child branch and nonempty extension keys, and a
//!   removal that leaves one child collapses the branch). Each update changes `view` by exactly its
//!   key, and `apply_leaf_updates` keeps `hid_ok`.
//! - What a batch does (`apply_leaf_updates`): each update is either applied or deferred. A
//!   deferred update changes no lookup and pushes a proof request carrying its own index, so the
//!   new entries of `required_proofs` are exactly the deferred indices, in increasing order.
//!   `batch_look` says what every key looks up afterwards: the last applied update naming it
//!   decides (its value, nothing for an empty value, and for a touched leaf what the key looked up
//!   before), and a key no applied update names looks up what it did. This holds for any batch,
//!   including several updates to one key. `batch_view` lifts it to the map: the subtrie's `view`
//!   afterwards is the old one with the applied updates applied in order. `LeafUpdate` is no longer
//!   opaque, so `leaf_update_value` is verified, and the proof-request helpers are verified to push
//!   `(idx, proof)`; only computing the request itself stays external.
//! - The upper trie's update routing (`arena::upper_update::route_updates`, the loop of
//!   `ArenaParallelSparseTrie::update_leaves`): every sorted update is routed exactly once
//!   (`routed`). It is deferred to the caller, applied in the upper arena, or forwarded to a
//!   revealed subtrie as part of a run that is exactly the consecutive updates whose paths start
//!   with the subtrie's path. Subtries taken for parallel processing hold their forwarded runs,
//!   which are disjoint, in order and in bounds, and keys, paths and every update that is not
//!   deferred stay as they were, so the taken subtries see their updates unchanged. The arena work
//!   behind each route (seeking, upserting, removing, wrapping and unwrapping subtries) and the
//!   caller's map and proof callback sit behind helpers that promise nothing, so the routing holds
//!   whatever they do; what they do to the upper arena and to the keys is not proved, nor is the
//!   loop's termination.
//! - The upper trie's leaf changes: `upd_inv` admits revealed subtries (`up_nodes`), which the
//!   upper arena holds as opaque children whose reference is their cached root reference; `sub_inv`
//!   still rules them out, and every step keeps a subtrie-free arena subtrie-free. So `seek`,
//!   `pop`, `drain`, `upsert_leaf_at` and `remove_leaf_at` (the bodies of the upper trie's
//!   `upsert_leaf` and `remove_leaf`) keep the invariant on the upper arena too, change the lookups
//!   by exactly the updated key, and change nothing when a removal asks for a proof.
//! - The upper trie's sibling layout (`layout_inv::sib_homog`): no branch mixes subtrie children
//!   with leaf, extension or branch children, which follows from subtries sitting only at depth 2.
//!   An arena without subtries has it, cursor moves keep it (`lemma_homog_shape`), and
//!   `remove_leaf_at` requires and keeps it through the removal and the collapse that may follow
//!   (`lemma_homog_remove`). It rules out collapsing a branch onto a subtrie
//!   (`lemma_homog_no_sibling`), which was a precondition before. Upserts break it until the new
//!   child is wrapped in a subtrie, and wrapping is not verified, so the routing loop does not
//!   carry it yet. The placeholder a taken subtrie leaves behind is outside `upd_inv`, so this
//!   covers the upper arena until a subtrie is taken out. Wrapping, unwrapping and collapsing
//!   subtries, the inline subtrie update and taking subtries out reach inside subtries, which Verus
//!   treats as opaque, so the upper trie's invariant across the whole loop, and its combined
//!   key/value view, are not proved.
//! - The leaf counters (`count_proofs`): `leaf_count` and `dirty_count` count the leaves and the
//!   dirty leaves in the arena's occupied slots. Each leaf-update step's `SubtrieCounterDeltas`
//!   (empty-root fill, value update, split, child insert, removal with or without a collapse) is
//!   how these counts move, cursor moves change no leaf, and `add_counter_deltas` cannot wrap, so
//!   `apply_leaf_updates` keeps `num_leaves` and `num_dirty_leaves` equal to the counts. Hashing
//!   leaves `dirty_count` at 0, matching `num_dirty_leaves = 0`, when every node hangs below the
//!   root and every dirty node's parent is dirty; `apply_leaf_updates` and `hash_trie` keep both.
//!   Not covered: the counter updates in reveal and prune, and these two properties for new,
//!   revealed or pruned subtries.
//! - Revealing proof nodes in a subtrie (`reveal`, `reveal_proofs`): `reveal_subtrie_nodes`, the
//!   loop of a subtrie's `reveal_nodes`, keeps `sub_inv` and, for every outside map `n` the batch
//!   proves (`batch_ok`), keeps `hid_ok` and leaves `view` unchanged. Each step,
//!   `reveal_proof_node`, swaps the blinded node the seek lands on (a blinded child of the head's
//!   branch, or an extension's blinded branch) for the node `from_proof_node` builds, cached with
//!   the reference the blinded node held; a node whose seek lands anywhere else is skipped and
//!   changes nothing. The proof is the trusted boundary: a proof node at a position the trie hid at
//!   the start, or below one in `n`'s canonical MPT (`p0`, `npos`), is that MPT's node there
//!   (`node_ok`), and the node for every such position above a proof node comes before it. With
//!   that, a revealed node holds the blinded node's reference and keys (`lemma_new_ref`,
//!   `lemma_new_look`), its own blinded children hold the references of the keys below them, and
//!   the seek only lands on a blinded node at the proof node's own position (`lemma_stuck`). Also
//!   trusted around it: no two branch children share a blinded slot (`blinded_unique`; reveal keeps
//!   it, the other operations are not yet proven to), room for two nodes and 16 blinded children
//!   per proof node, and proof node paths that start with the subtrie's path. `seek` accepts paths
//!   of any length for this. The leaf counter and the upper trie's `reveal_nodes` are not covered.
//! - Pruning (`prune_inv`): `copy_retained`, the walk inside `ArenaSparseSubtrie::prune`, copies
//!   the retained nodes into a fresh arena and turns each pruned node into a blinded stub holding
//!   its cached `RlpNode`. From `sub_inv` with every node cached, the copy keeps `sub_inv` (so
//!   `canon`). It also keeps the key/value map: for an outside map `n` with `hid_ok` and `m =
//!   view(old, root, n)`, `hid_ok(new, new_root, m)` holds and `view(new, new_root, m) == m`. A
//!   stub holds the MPT reference of the keys below it because a cached node holds its own
//!   reference (`coherent`), which is `mpt_ref` of its view (`lemma_ref_mpt`). The view is stated
//!   for `m` rather than `n`: `n` need not agree with the revealed leaves that a stub now hides.
//!   Blinded children keep their stored references, every blinded child of the copy is marked for
//!   the sweep, and the walk ends. Trusted: the side table has room for a stub per node. Not
//!   verified: `sweep_blinded` (which may renumber the side table), `shrink_nodes_to_fit`, the leaf
//!   recount, and `prune` itself, which calls them and `adopt_blinded` around the copy.
//! - This module holds the remaining trusted declarations: opaque types that verified code passes
//!   around without looking inside, specs for `core::mem`, `SmallVec` and `Nibbles` methods that
//!   `vstd` lacks, and bit-vector facts. `SmallVec`, `Nibbles` and `RlpNode` are declared by
//!   `alloy-trie`.

// External specs must be as visible as the items they describe.
#![allow(unreachable_pub)]

use alloy_trie::verus::rlp::{nibbles, small_items};
use reth_trie_common::{BranchNodeMasks, Nibbles};
use smallvec::SmallVec;
use vstd::prelude::*;

/// TRUSTED: under Verus, `trace!` compiles to nothing. Log statements only format their arguments,
/// so they cannot change what verified code computes.
macro_rules! trace {
    ($($t:tt)*) => {};
}
pub(crate) use trace;

verus! {

/// Opaque: a branch's tree and hash masks, used only when persisting trie updates.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExBranchNodeMasks(BranchNodeMasks);

/// Opaque: fixed-size byte strings such as `B256` keys, which verified code only passes on.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExFixedBytes<const N: usize>(alloy_primitives::FixedBytes<N>);

/// A leaf update: a new value (empty to remove the leaf), or a touched leaf.
#[verifier::external_type_specification]
pub struct ExLeafUpdate(crate::LeafUpdate);

/// Opaque: the revealed parent of a proof target, which verified code only passes on.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExProofV2TargetParent(reth_trie_common::ProofV2TargetParent);

/// Opaque: the hasher of maps keyed by fixed-size byte strings, such as the caller's map of leaf
/// updates, which verified code only passes on.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExFbBuildHasher<const N: usize>(alloy_primitives::map::FbBuildHasher<N>);

/// A proof node: its path, the node and its optional trie-update masks. Verified code reads the
/// fields directly.
#[verifier::external_type_specification]
pub struct ExProofTrieNode(reth_trie_common::ProofTrieNode);

/// An MPT node from a proof, with its fields visible.
#[verifier::external_type_specification]
pub struct ExTrieNode(alloy_trie::nodes::TrieNode);

/// A proof branch: the references of its children in nibble order and its child mask.
#[verifier::external_type_specification]
pub struct ExBranchNode(alloy_trie::nodes::BranchNode);

/// A proof extension: its key and the reference of its branch.
#[verifier::external_type_specification]
pub struct ExExtensionNode(alloy_trie::nodes::ExtensionNode);

/// A proof leaf: its key and value.
#[verifier::external_type_specification]
pub struct ExLeafNode(alloy_trie::nodes::LeafNode);

/// Opaque: the trie updates recorded while hashing.
#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExSparseTrieUpdates(crate::SparseTrieUpdates);

/// TRUSTED: `SmallVec::insert` shifts the items from `index` on up by one and puts `element` at
/// `index`; an index past the end panics.
pub assume_specification<A: smallvec::Array>[ SmallVec::<A>::insert ](
    v: &mut SmallVec<A>,
    index: usize,
    element: A::Item,
)
    requires
        index <= small_items(*old(v)).len(),
    ensures
        small_items(*final(v)) == small_items(*old(v)).insert(index as int, element),
;

/// TRUSTED: `SmallVec::remove` takes the item at `index` out and shifts the rest down by one; an
/// index past the end panics.
pub assume_specification<A: smallvec::Array>[ SmallVec::<A>::remove ](
    v: &mut SmallVec<A>,
    index: usize,
) -> (r: A::Item)
    requires
        index < small_items(*old(v)).len(),
    ensures
        r == small_items(*old(v))[index as int],
        small_items(*final(v)) == small_items(*old(v)).remove(index as int),
;

/// TRUSTED: `SmallVec::len` is the number of items.
pub assume_specification<A: smallvec::Array>[ SmallVec::<A>::len ](v: &SmallVec<A>) -> (r: usize)
    ensures
        r == small_items(*v).len(),
;

/// TRUSTED: the default path is empty.
pub assume_specification[ <Nibbles as Default>::default ]() -> (r: Nibbles)
    ensures
        nibbles(r).len() == 0,
;

/// TRUSTED: `Nibbles::truncate` keeps the first `new_len` nibbles; a longer length panics.
pub assume_specification[ Nibbles::truncate ](n: &mut Nibbles, new_len: usize)
    requires
        new_len <= nibbles(*old(n)).len(),
    ensures
        nibbles(*final(n)) == nibbles(*old(n)).take(new_len as int),
;

/// TRUSTED: `Nibbles::extend` appends `other`; a result longer than 64 nibbles panics.
pub assume_specification[ Nibbles::extend ](n: &mut Nibbles, other: &Nibbles)
    requires
        nibbles(*old(n)).len() + nibbles(*other).len() <= 64,
    ensures
        nibbles(*final(n)) == nibbles(*old(n)) + nibbles(*other),
;

/// TRUSTED: `Nibbles::push_unchecked` appends a nibble to a path shorter than 64 nibbles. A full
/// path breaks `Nibbles`' length invariant, so verified callers must rule it out.
pub assume_specification[ Nibbles::push_unchecked ](n: &mut Nibbles, nibble: u8)
    requires
        nibbles(*old(n)).len() < 64,
        nibble < 16,
    ensures
        nibbles(*final(n)) == nibbles(*old(n)).push(nibble),
;

/// TRUSTED: `Nibbles::get_unchecked` reads the nibble at `i`; an index past the end panics.
pub assume_specification[ Nibbles::get_unchecked ](n: &Nibbles, i: usize) -> (r: u8)
    requires
        i < nibbles(*n).len(),
    ensures
        r == nibbles(*n)[i as int],
;

/// The length of the longest common prefix of `x` and `y`.
pub open spec fn cpl(x: Seq<u8>, y: Seq<u8>) -> nat
    decreases x.len(),
{
    if x.len() == 0 || y.len() == 0 || x[0] != y[0] {
        0
    } else {
        1 + cpl(x.drop_first(), y.drop_first())
    }
}

/// [`cpl`] is a common prefix, and the next nibbles differ.
pub proof fn lemma_cpl(x: Seq<u8>, y: Seq<u8>)
    ensures
        cpl(x, y) <= x.len(),
        cpl(x, y) <= y.len(),
        x.take(cpl(x, y) as int) == y.take(cpl(x, y) as int),
        cpl(x, y) < x.len() && cpl(x, y) < y.len() ==> x[cpl(x, y) as int] != y[cpl(x, y) as int],
    decreases x.len(),
{
    if !(x.len() == 0 || y.len() == 0 || x[0] != y[0]) {
        lemma_cpl(x.drop_first(), y.drop_first());
        let c = cpl(x, y) as int;
        assert(x.take(c) =~= seq![x[0]] + x.drop_first().take(c - 1));
        assert(y.take(c) =~= seq![y[0]] + y.drop_first().take(c - 1));
    }
}

/// TRUSTED: `Nibbles::common_prefix_length` is the length of the longest common prefix.
pub assume_specification[ Nibbles::common_prefix_length ](n: &Nibbles, other: &Nibbles) -> (r: usize)
    ensures
        r == cpl(nibbles(*n), nibbles(*other)),
;

/// TRUSTED: `SmallVec::new` is empty.
pub assume_specification<A: smallvec::Array>[ SmallVec::<A>::new ]() -> (r: SmallVec<A>)
    ensures
        small_items(r) == Seq::<A::Item>::empty(),
;

/// TRUSTED: `SmallVec::push` appends an item.
pub assume_specification<A: smallvec::Array>[ SmallVec::<A>::push ](v: &mut SmallVec<A>, value: A::Item)
    ensures
        small_items(*final(v)) == small_items(*old(v)).push(value),
;

/// TRUSTED: `SmallVec::as_mut_slice` borrows the items it holds.
pub assume_specification<A: smallvec::Array>[ SmallVec::<A>::as_mut_slice ](v: &mut SmallVec<A>) -> (r: &mut [A::Item])
    ensures
        r@ == small_items(*old(v)),
        final(r)@ == small_items(*final(v)),
;

/// TRUSTED: the default trie-update masks. Verified code does not look at them.
pub assume_specification[ <BranchNodeMasks as Default>::default ]() -> (r: BranchNodeMasks);

/// TRUSTED: `Nibbles::slice_unchecked` returns the nibbles from `start` up to `end`; it only
/// checks the bounds in debug builds.
pub assume_specification[ Nibbles::slice_unchecked ](n: &Nibbles, start: usize, end: usize) -> (r: Nibbles)
    requires
        start <= end <= nibbles(*n).len(),
    ensures
        nibbles(r) == nibbles(*n).subrange(start as int, end as int),
;

/// TRUSTED: two paths are equal when they hold the same nibbles.
pub assume_specification[ <Nibbles as PartialEq>::eq ](a: &Nibbles, b: &Nibbles) -> (r: bool)
    ensures
        r == (nibbles(*a) == nibbles(*b)),
;

/// TRUSTED: `Nibbles::is_empty` tests for the empty path.
pub assume_specification[ Nibbles::is_empty ](n: &Nibbles) -> (r: bool)
    ensures
        r == (nibbles(*n).len() == 0),
;

/// TRUSTED: `core::mem::replace` moves `src` into `*dest` and returns the old value.
pub assume_specification<T>[ core::mem::replace::<T> ](dest: &mut T, src: T) -> (r: T)
    ensures
        r == *old(dest),
        *final(dest) == src,
    opens_invariants none
    no_unwind
;

/// TRUSTED: `core::mem::take` returns `*dest` and leaves a default value behind. What that value
/// is stays unspecified, so callers must not depend on it.
pub assume_specification<T: Default>[ core::mem::take::<T> ](dest: &mut T) -> (r: T)
    ensures
        r == *old(dest),
    opens_invariants none
    no_unwind
;

// Bit 31 tags an arena `BranchChild` as blinded. These facts let the SMT solver read the tag
// arithmetically; each is checked by Verus's bit-vector solver.

/// The tag bit reads as "at least 2^31".
pub broadcast proof fn lemma_tag_bit_and(x: u32)
    ensures
        (#[trigger] (x & 0x8000_0000u32) != 0) == (x >= 0x8000_0000u32),
{
    assert((x & 0x8000_0000u32 != 0) == (x >= 0x8000_0000u32)) by (bit_vector);
}

/// Clearing the tag bit of a tagged value subtracts 2^31.
pub broadcast proof fn lemma_tag_bit_clear(x: u32)
    ensures
        x >= 0x8000_0000u32 ==> #[trigger] (x & !0x8000_0000u32) == x - 0x8000_0000u32,
{
    assert(x >= 0x8000_0000u32 ==> x & !0x8000_0000u32 == x - 0x8000_0000u32) by (bit_vector);
}

/// Setting the tag bit of an untagged value adds 2^31.
pub broadcast proof fn lemma_tag_bit_set(x: u32)
    ensures
        x < 0x8000_0000u32 ==> #[trigger] (x | 0x8000_0000u32) == x + 0x8000_0000u32,
{
    assert(x < 0x8000_0000u32 ==> (x | 0x8000_0000u32) == x + 0x8000_0000u32) by (bit_vector);
}

/// The tag-bit facts.
pub broadcast group group_tag_bit {
    lemma_tag_bit_and,
    lemma_tag_bit_clear,
    lemma_tag_bit_set,
}

} // verus!
