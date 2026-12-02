mod branch_child_idx;
mod cursor;
mod keccak_batch;
mod node_arena;
mod nodes;

// Require a custom cfg as well as `fuzz`: ordinary `--all-features` Clippy, udeps, doctests
// and private docs must not instantiate the 28,674-function coverage bank. Enable explicitly
// with `RUSTFLAGS="--cfg reth_sparse_trie_coverage"` and `--features fuzz`.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
mod sparse_guidance;

use branch_child_idx::BranchChildIdx;
use cursor::{branch_idx, ArenaCursor, SeekResult};
use keccak_batch::{encode_extension_rlp, KeccakBatcher};
use node_arena::{BranchChild, Index, NodeArena};
use nodes::{ArenaSparseNode, ArenaSparseNodeBranch, ArenaSparseNodeState, BranchChildren};

use crate::{
    LeafLookup, LeafLookupError, LeafUpdate, SparseTrie, SparseTrieUpdates, TrieNodeEpoch,
};
use alloc::{borrow::Cow, boxed::Box, vec::Vec};
use alloy_primitives::{keccak256, map::B256Map, B256};
use alloy_trie::{BranchNodeCompact, TrieMask};
use core::mem::{self, MaybeUninit};
use reth_concurrency::sync::rayon::iter::{
    IntoParallelIterator, IntoParallelRefMutIterator, ParallelIterator,
};
use reth_execution_errors::{SparseTrieErrorKind, SparseTrieResult};
use reth_trie_common::{
    BranchNodeMasks, Nibbles, ProofTrieNode, ProofV2TargetParent, RlpNode, TrieNode,
    EMPTY_ROOT_HASH,
};
use smallvec::SmallVec;
use tracing::{instrument, trace};

#[cfg(all(debug_assertions, not(feature = "fuzz")))]
use cursor::NextResult;

const TRACE_TARGET: &str = "trie::arena";

/// The maximum path length (in nibbles) for nodes that live in the upper trie. Nodes at this
/// depth or deeper belong to lower subtries.
const UPPER_TRIE_MAX_DEPTH: usize = 2;

/// Reads revealed and leaf masks from live handles, including lower-subtrie roots.
/// Taken update subtries have not been mutated yet, so their roots retain the observed shape.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
fn coverage_branch_masks(
    arena: &NodeArena,
    branch: &ArenaSparseNodeBranch,
    taken: &[(Index, Box<ArenaSparseSubtrie>, core::ops::Range<usize>)],
) -> (u16, u16) {
    let mut revealed = TrieMask::default();
    let mut leaf = TrieMask::default();
    for (nibble, child) in branch.child_iter() {
        if let Some(child_idx) = child.revealed_index() {
            revealed.set_bit(nibble);
            let mut node = &arena[child_idx];
            if matches!(node, ArenaSparseNode::TakenSubtrie) {
                let (_, subtrie, _) = taken
                    .iter()
                    .find(|(idx, _, _)| *idx == child_idx)
                    .expect("taken child must have a pending update subtrie");
                node = &subtrie.arena[subtrie.root];
            }
            while let ArenaSparseNode::Subtrie(subtrie) = node {
                node = &subtrie.arena[subtrie.root];
            }
            if matches!(node, ArenaSparseNode::Leaf { .. }) {
                leaf.set_bit(nibble);
            }
        }
    }
    (revealed.get(), leaf.get())
}

/// Observes a proof target at emission, before any mutation changes its logical parent.
/// A blinded root has no revealed parent shape. Collapse proof parents contain only the
/// current child and its blinded sibling, so they cannot have any taken sibling to resolve.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
fn observe_proof_target(
    arena: &NodeArena,
    parent: Option<(Index, usize)>,
    target_path: &Nibbles,
    taken: &[(Index, Box<ArenaSparseSubtrie>, core::ops::Range<usize>)],
) {
    if let Some((parent_idx, depth)) = parent {
        let branch = branch_data(arena, parent_idx);
        let (revealed, leaf) = coverage_branch_masks(arena, branch, taken);
        sparse_guidance::observe_proof_target(
            depth,
            true,
            target_path.get_unchecked(depth),
            branch.state_mask.get(),
            revealed,
            leaf,
        );
    } else {
        observe_blind_root_proof_target();
    }
}

/// Observes a proof request for a blind root, which has no revealed parent shape.
#[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
pub(crate) fn observe_blind_root_proof_target() {
    sparse_guidance::observe_proof_target(0, false, 0, 0, 0, 0);
}

/// Returns the branch data for a branch or extension node.
fn branch_data(arena: &NodeArena, idx: Index) -> &ArenaSparseNodeBranch {
    arena[branch_idx(arena, idx).expect("node must be a branch or extension")].branch_ref()
}

/// Returns the cached or dirty state for a node, following extension and subtrie roots.
fn node_state_ref(arena: &NodeArena, idx: Index) -> Option<&ArenaSparseNodeState> {
    match &arena[idx] {
        ArenaSparseNode::Extension { child, .. } => node_state_ref(arena, *child),
        ArenaSparseNode::Subtrie(subtrie) => node_state_ref(&subtrie.arena, subtrie.root),
        node => node.state_ref(),
    }
}

/// Distance, in branches, at which the per-level encoding loop prefetches a pending branch's
/// children while encoding an earlier branch of the same level.
const PREFETCH_CHILDREN_AHEAD: usize = 2;

/// Distance, in branches, at which the per-level encoding loop prefetches a pending branch's own
/// node slot, so that reading its children for [`PREFETCH_CHILDREN_AHEAD`] does not stall.
const PREFETCH_BRANCH_AHEAD: usize = 4;

/// Distance, in leaves, at which leaf hashing prefetches a pending leaf's node slot.
const PREFETCH_LEAF_AHEAD: usize = 4;

/// Hints the CPU to start loading the revealed children of branch `b` in `arena`.
#[inline(always)]
fn prefetch_revealed_children(arena: &NodeArena, b: &ArenaSparseNodeBranch) {
    for child in &b.children {
        if let Some(idx) = child.revealed_index() {
            arena.prefetch_node(idx);
        }
    }
}

/// Hints the CPU to start loading every child (revealed node slot or blinded RLP) of the branch
/// at `branch_idx` in `arena`.
#[inline(always)]
fn prefetch_branch_children(arena: &NodeArena, branch_idx: Index) {
    if let ArenaSparseNode::Branch(b) = &arena.nodes_slice()[branch_idx.get()] {
        for &child in &b.children {
            arena.prefetch_child(child);
        }
    }
}

/// Returns whether a node should contribute a bit in its parent's tree mask.
fn node_tree_mask_bit(arena: &NodeArena, idx: Index) -> bool {
    match &arena[idx] {
        ArenaSparseNode::Branch(branch) => !branch.branch_masks.is_empty(),
        ArenaSparseNode::Extension { child, .. } => {
            !arena[*child].branch_ref().branch_masks.is_empty()
        }
        ArenaSparseNode::Subtrie(subtrie) => node_tree_mask_bit(&subtrie.arena, subtrie.root),
        _ => false,
    }
}

/// Fails hashing when an arena tracks more dirty leaves than are reachable through dirty
/// branches: some change dirtied a node without marking its ancestors, so their cached hashes are
/// stale and the computed root would be wrong.
#[cold]
#[inline(never)]
#[track_caller]
fn unreachable_dirty_leaves(expected: u64, found: u64) -> ! {
    panic!("{expected} dirty leaves tracked but {found} reachable through dirty branches")
}

/// Fails branch encoding when the branch masks give a blinded child a hash bit but its RLP is
/// embedded, so there is no hash to record in the branch's [`BranchNodeCompact`].
///
/// This is the same failure as reading the child with `RlpNode::as_hash`, which the update
/// record cannot be built without.
#[cold]
#[inline(never)]
#[track_caller]
fn blinded_child_not_a_hash() -> ! {
    panic!("blinded child must be a hash")
}

/// Compares two `B256` keys in big-endian byte order using a fast 64-bit prefix comparison.
#[inline]
fn cmp_b256(a: &B256, b: &B256) -> core::cmp::Ordering {
    let a0 = u64::from_be_bytes(a.0[0..8].try_into().unwrap());
    let b0 = u64::from_be_bytes(b.0[0..8].try_into().unwrap());
    a0.cmp(&b0).then_with(|| a.0[8..].cmp(&b.0[8..]))
}

/// Compares two B256 keys that already share byte 0, comparing bytes 1..9 as a big-endian u64.
#[inline]
fn cmp_b256_after_first_byte(a: &B256, b: &B256) -> core::cmp::Ordering {
    let a1 = u64::from_be_bytes(a.0[1..9].try_into().unwrap());
    let b1 = u64::from_be_bytes(b.0[1..9].try_into().unwrap());
    a1.cmp(&b1).then_with(|| a.0[9..].cmp(&b.0[9..]))
}

/// Checks whether two B256 keys share their first nibbles nibbles (1..=64).
#[inline]
fn b256_shares_nibble_prefix(a: &B256, b: &B256, nibbles: usize) -> bool {
    debug_assert!(nibbles > 0 && nibbles <= 64);
    if nibbles <= 16 {
        let a0 = u64::from_be_bytes(a.0[0..8].try_into().unwrap());
        let b0 = u64::from_be_bytes(b.0[0..8].try_into().unwrap());
        return ((a0 ^ b0) >> (64 - (nibbles << 2))) == 0;
    }
    let full_bytes = nibbles >> 1;
    if a.0[..full_bytes] != b.0[..full_bytes] {
        return false;
    }
    if nibbles & 1 != 0 {
        (a.0[full_bytes] ^ b.0[full_bytes]) < 0x10
    } else {
        true
    }
}

/// Sorts a small bucket of leaf updates sharing byte 0 using inline insertion sort for <= 16
/// elements and `sort_unstable_by` for larger buckets.
#[inline]
fn sort_leaf_bucket(bucket: &mut [(B256, LeafUpdate)]) {
    let len = bucket.len();
    if len <= 1 {
        return;
    }
    if len == 2 {
        if cmp_b256_after_first_byte(&bucket[0].0, &bucket[1].0) == core::cmp::Ordering::Greater {
            bucket.swap(0, 1);
        }
        return;
    }
    if len <= 16 {
        for i in 1..len {
            let mut j = i;
            while j > 0 &&
                cmp_b256_after_first_byte(&bucket[j - 1].0, &bucket[j].0) ==
                    core::cmp::Ordering::Greater
            {
                bucket.swap(j - 1, j);
                j -= 1;
            }
        }
        return;
    }
    bucket.sort_unstable_by(|a, b| cmp_b256_after_first_byte(&a.0, &b.0));
}

/// Drains updates into sorted in lexicographical B256 key order (matching unpacked Nibbles order).
///
/// Uses a 12-bit (4096-bucket) counting-sort scatter for large batches (>= 1024) and an 8-bit
/// (256-bucket) scatter for medium batches (>= 64), sorting the tiny buckets in L1 cache.
fn drain_and_sort_leaf_updates(
    updates: &mut B256Map<LeafUpdate>,
    sorted: &mut Vec<(B256, LeafUpdate)>,
) {
    sorted.clear();
    let n = updates.len();
    if n < 64 {
        sorted.extend(updates.drain());
        sorted.sort_unstable_by(|a, b| cmp_b256(&a.0, &b.0));
        return;
    }

    if n >= 1024 {
        let mut counts = [0u32; 4096];
        for key in updates.keys() {
            let b = ((key.0[0] as usize) << 4) | ((key.0[1] >> 4) as usize);
            counts[b] += 1;
        }

        let mut starts = [0u32; 4096];
        let mut off = 0u32;
        for b in 0..4096 {
            starts[b] = off;
            off += counts[b];
        }

        sorted.reserve(n);
        let spare = sorted.spare_capacity_mut();
        let mut write_pos = starts;
        for (key, update) in updates.drain() {
            let b = ((key.0[0] as usize) << 4) | ((key.0[1] >> 4) as usize);
            let dst = write_pos[b] as usize;
            write_pos[b] = (dst + 1) as u32;
            spare[dst].write((key, update));
        }
        // SAFETY: starts[b]..write_pos[b] partitions 0..n with exact size counts[b], and
        // updates.drain() yielded exact counts[b] entries per bucket, initializing all 0..n.
        unsafe {
            sorted.set_len(n);
        }

        for b in 0..4096 {
            let s = starts[b] as usize;
            let e = write_pos[b] as usize;
            if e - s > 1 {
                sort_leaf_bucket(&mut sorted[s..e]);
            }
        }
        return;
    }

    let mut counts = [0usize; 256];
    for key in updates.keys() {
        counts[key.0[0] as usize] += 1;
    }

    let mut starts = [0usize; 256];
    let mut ends = [0usize; 256];
    let mut off = 0usize;
    for b in 0..256 {
        starts[b] = off;
        off += counts[b];
        ends[b] = off;
    }

    sorted.reserve(n);
    let spare = sorted.spare_capacity_mut();
    let mut write_pos = starts;
    for (key, update) in updates.drain() {
        let b = key.0[0] as usize;
        let dst = write_pos[b];
        write_pos[b] = dst + 1;
        spare[dst].write((key, update));
    }
    // SAFETY: starts[b]..ends[b] partitions 0..n with exact size counts[b], and updates.drain()
    // yielded exact counts[b] entries for every bucket b, so every slot in 0..n was initialized.
    unsafe {
        sorted.set_len(n);
    }

    for b in 0..256 {
        let bucket = &mut sorted[starts[b]..ends[b]];
        if bucket.len() > 1 {
            sort_leaf_bucket(bucket);
        }
    }
}

/// Compact 16-byte sort key for ordering `ProofTrieNode` slices without swapping 136-byte nodes.
#[derive(Debug, Clone, Copy)]
struct ProofSortKey {
    /// Top 16 nibbles of path (`limbs[3]` of U256, MSB-first, zero-padded past len).
    prefix: u64,
    /// Index of the node inside the input `ProofTrieNode` slice.
    idx: u32,
    /// Low 7 bits: nibble length of path (0..=64). Bit 7 (0x80): node is `TrieNode::Extension`.
    len_and_ext: u8,
}

const PROOF_LEN_MASK: u8 = 0x7F;
const PROOF_EXT_BIT: u8 = 0x80;

impl ProofSortKey {
    #[inline]
    const fn len(self) -> u8 {
        self.len_and_ext & PROOF_LEN_MASK
    }

    #[inline]
    const fn is_ext(self) -> bool {
        (self.len_and_ext & PROOF_EXT_BIT) != 0
    }
}

#[inline]
const fn nibbles_top_u64(path: &Nibbles) -> u64 {
    let mut n = *path;
    n.as_mut_uint_unchecked().as_limbs()[3]
}

#[inline]
fn cmp_proof_keys(
    a: &ProofSortKey,
    b: &ProofSortKey,
    nodes: &[ProofTrieNode],
) -> core::cmp::Ordering {
    a.prefix.cmp(&b.prefix).then_with(|| {
        let al = a.len();
        let bl = b.len();
        if al <= 16 || bl <= 16 {
            al.cmp(&bl)
        } else {
            nodes[a.idx as usize].path.cmp(&nodes[b.idx as usize].path)
        }
    })
}

#[inline]
fn proof_keys_eq(a: &ProofSortKey, b: &ProofSortKey, nodes: &[ProofTrieNode]) -> bool {
    let al = a.len();
    al == b.len() &&
        a.prefix == b.prefix &&
        (al <= 16 || nodes[a.idx as usize].path == nodes[b.idx as usize].path)
}

/// Builds a sorted, deduplicated index list over nodes without moving 136-byte `ProofTrieNode`s,
/// merging masks on duplicate paths and validating extension-branch pairs.
fn sort_and_validate_proof_indices(
    nodes: &mut [ProofTrieNode],
    order: &mut Vec<ProofSortKey>,
) -> SparseTrieResult<()> {
    order.clear();
    let n = nodes.len();
    if n == 0 {
        return Ok(());
    }
    order.reserve(n);

    let mut is_sorted = true;
    let mut has_dups = false;
    let first_ext = matches!(nodes[0].node, TrieNode::Extension(_));
    let mut any_ext = first_ext;
    let mut prev = ProofSortKey {
        prefix: nibbles_top_u64(&nodes[0].path),
        idx: 0,
        len_and_ext: (nodes[0].path.len() as u8) | if first_ext { PROOF_EXT_BIT } else { 0 },
    };
    order.push(prev);

    for i in 1..n {
        let node = &nodes[i];
        let is_ext = matches!(node.node, TrieNode::Extension(_));
        any_ext |= is_ext;
        let cur = ProofSortKey {
            prefix: nibbles_top_u64(&node.path),
            idx: i as u32,
            len_and_ext: (node.path.len() as u8) | if is_ext { PROOF_EXT_BIT } else { 0 },
        };
        if is_sorted {
            match cmp_proof_keys(&prev, &cur, nodes) {
                core::cmp::Ordering::Less => {}
                core::cmp::Ordering::Equal => has_dups = true,
                core::cmp::Ordering::Greater => is_sorted = false,
            }
        }
        order.push(cur);
        prev = cur;
    }

    if !is_sorted {
        if n >= 128 {
            let mut counts = [0usize; 256];
            for k in order.iter() {
                counts[(k.prefix >> 56) as usize] += 1;
            }
            let mut starts = [0usize; 256];
            let mut ends = [0usize; 256];
            let mut off = 0usize;
            for b in 0..256 {
                starts[b] = off;
                off += counts[b];
                ends[b] = off;
            }
            let mut next = starts;
            for b in 0..256 {
                while next[b] < ends[b] {
                    let idx = next[b];
                    let target = (order[idx].prefix >> 56) as usize;
                    if target == b {
                        next[b] += 1;
                    } else {
                        let dst = next[target];
                        order.swap(idx, dst);
                        next[target] = dst + 1;
                    }
                }
            }
            for b in 0..256 {
                let bucket = &mut order[starts[b]..ends[b]];
                if bucket.len() > 1 {
                    bucket.sort_unstable_by(|a, b| cmp_proof_keys(a, b, nodes));
                }
            }
        } else {
            order.sort_unstable_by(|a, b| cmp_proof_keys(a, b, nodes));
        }
    }

    if !is_sorted || has_dups {
        let mut write = 0usize;
        for read in 0..order.len() {
            let cur = order[read];
            if write > 0 && proof_keys_eq(&cur, &order[write - 1], nodes) {
                let prev_idx = order[write - 1].idx as usize;
                let cur_idx = cur.idx as usize;
                nodes[prev_idx].masks = nodes[cur_idx].masks.or(nodes[prev_idx].masks);
            } else {
                order[write] = cur;
                write += 1;
            }
        }
        order.truncate(write);
    }

    if any_ext {
        for i in 0..order.len() {
            if order[i].is_ext() {
                let idx = order[i].idx as usize;
                validate_extension_child(
                    &nodes[idx],
                    order.get(i + 1).map(|k| &nodes[k.idx as usize]),
                )?;
            }
        }
    }
    Ok(())
}

/// Sorts and compacts proof batches, which may combine overlapping calculator outputs.
/// All records for a path describe the same node; keep any supplied persistence masks.
fn sort_proof_nodes(nodes: &mut [ProofTrieNode]) -> &mut [ProofTrieNode] {
    if nodes.len() <= 1 {
        return nodes;
    }
    let mut is_sorted = true;
    let mut has_dups = false;
    for i in 1..nodes.len() {
        match nodes[i - 1].path.cmp(&nodes[i].path) {
            core::cmp::Ordering::Less => {}
            core::cmp::Ordering::Equal => has_dups = true,
            core::cmp::Ordering::Greater => {
                is_sorted = false;
                break;
            }
        }
    }
    if is_sorted && !has_dups {
        return nodes;
    }
    if !is_sorted {
        nodes.sort_unstable_by_key(|node| node.path);
    }
    let mut len = 0;
    for index in 0..nodes.len() {
        if len > 0 && nodes[index].path == nodes[len - 1].path {
            nodes[len - 1].masks = nodes[index].masks.or(nodes[len - 1].masks);
        } else {
            if len != index {
                nodes.swap(len, index);
            }
            len += 1;
        }
    }
    // Callers can pass the same batch from set_root to reveal_nodes without replaying duplicates.
    for node in &mut nodes[len..] {
        *node = ProofTrieNode::empty();
    }
    &mut nodes[..len]
}

/// Proof calculator v2 emits each retained extension together with its branch child.
/// Reject incomplete pairs before taking subtries or changing the arena.
fn validate_extension_child(
    node: &ProofTrieNode,
    child: Option<&ProofTrieNode>,
) -> SparseTrieResult<()> {
    if let TrieNode::Extension(extension) = &node.node &&
        !child.is_some_and(|child| {
            child.path == node.path.join(&extension.key) &&
                matches!(child.node, TrieNode::Branch(_))
        })
    {
        return Err(SparseTrieErrorKind::Reveal {
            path: node.path,
            node: Box::new(extension.clone()),
        }
        .into());
    }
    Ok(())
}

/// Takes the adjacent branch of a validated extension pair. Sorted calculator proofs have no
/// intermediate node between an extension and its branch.
fn take_extension_child(nodes: &mut [ProofTrieNode], index: usize) -> Option<ProofTrieNode> {
    matches!(nodes[index].node, TrieNode::Extension(_))
        .then(|| mem::replace(&mut nodes[index + 1], ProofTrieNode::empty()))
}

/// Moves a node into another arena, keeping an extension with its branch child.
/// Frees an expired subtree in place inside arena, returning its root's cached `RlpNode` along with
/// the number of removed arena nodes and removed leaves.
fn free_pruned_subtree(arena: &mut NodeArena, root_idx: Index) -> (RlpNode, usize, u64) {
    let root_node = arena.remove(root_idx).expect("pruned root exists");
    let mut pruned_nodes = 1usize;
    let mut pruned_leaves = 0u64;
    let mut stack: SmallVec<[Index; 32]> = SmallVec::new();

    let rlp_node = match root_node {
        ArenaSparseNode::Leaf { state: ArenaSparseNodeState::Cached { rlp_node, .. }, .. } => {
            return (rlp_node, 1, 1);
        }
        ArenaSparseNode::Branch(b) => {
            let ArenaSparseNodeState::Cached { rlp_node, .. } = b.state else {
                panic!("prune must run after hashing");
            };
            for c in &b.children {
                match c.revealed_index() {
                    Some(ci) => stack.push(ci),
                    None => arena.free_blinded(*c),
                }
            }
            rlp_node
        }
        ArenaSparseNode::Extension { child, .. } => {
            pruned_nodes += 1;
            let ArenaSparseNode::Branch(b) = arena.remove(child).expect("extension child exists")
            else {
                panic!("extension child must be Branch");
            };
            let ArenaSparseNodeState::Cached { rlp_node, .. } = b.state else {
                panic!("prune must run after hashing");
            };
            for c in &b.children {
                match c.revealed_index() {
                    Some(ci) => stack.push(ci),
                    None => arena.free_blinded(*c),
                }
            }
            rlp_node
        }
        other => panic!("unexpected pruned node {other:?}"),
    };

    while let Some(idx) = stack.pop() {
        let node = arena.remove(idx).expect("pruned descendant exists");
        pruned_nodes += 1;
        match node {
            ArenaSparseNode::Leaf { .. } => pruned_leaves += 1,
            ArenaSparseNode::Extension { child, .. } => stack.push(child),
            ArenaSparseNode::Branch(b) => {
                for c in &b.children {
                    match c.revealed_index() {
                        Some(ci) => stack.push(ci),
                        None => arena.free_blinded(*c),
                    }
                }
            }
            other => panic!("unexpected pruned descendant {other:?}"),
        }
    }

    (rlp_node, pruned_nodes, pruned_leaves)
}

/// Compacts an arena by BFS-copying all reachable nodes into a fresh arena, dropping
/// unreachable (pruned) slots. Parents are stored before children for cache-friendly top-down
/// traversal.
fn compact_arena(arena: &mut NodeArena, root: &mut Index) {
    let mut new_arena = NodeArena::with_capacity(arena.len());
    let mut marks = new_arena.adopt_blinded(arena);
    let root_node = arena.drain_node(*root);
    let new_root = new_arena.insert(root_node);

    // Nodes append consecutively without removals, so the destination vector is also the BFS
    // queue. Each visited node's children still reference the source arena until rewritten.
    let mut next = 0;
    while next < new_arena.len() {
        let new_idx = Index::new(next);
        next += 1;
        if let ArenaSparseNode::Extension { child, .. } = new_arena[new_idx] {
            let child_node = arena.drain_node(child);
            let new_child_idx = new_arena.insert(child_node);
            let ArenaSparseNode::Extension { child, .. } = &mut new_arena[new_idx] else {
                unreachable!()
            };
            *child = new_child_idx;
            continue;
        }

        let old_children: SmallVec<[(usize, Index); 16]> = match &new_arena[new_idx] {
            ArenaSparseNode::Branch(b) => b
                .children
                .iter()
                .enumerate()
                .filter_map(|(pos, child)| match child.revealed_index() {
                    Some(old_child_idx) => Some((pos, old_child_idx)),
                    // A blinded child needs no rewrite, its slot survived the adoption.
                    None => {
                        marks.mark(*child);
                        None
                    }
                })
                .collect(),
            _ => continue,
        };

        for (child_pos, old_child_idx) in old_children {
            let child_node = arena.drain_node(old_child_idx);
            let new_child_idx = new_arena.insert(child_node);
            debug_assert_eq!(
                new_child_idx.get() + 1,
                new_arena.len(),
                "compaction must append, the destination doubles as the BFS queue",
            );
            new_arena[new_idx].branch_mut().children[child_pos] =
                BranchChild::revealed(new_child_idx);
        }
    }

    debug_assert!(
        arena.iter().next().is_none(),
        "compact_arena: {} orphaned nodes remaining after BFS drain",
        arena.iter().count(),
    );

    new_arena.sweep_blinded(marks);
    *arena = new_arena;
    *root = new_root;
}

/// Reusable traversal state and optional accumulators shared by
/// [`ArenaSparseSubtrie`] and [`ArenaParallelSparseTrie`].
#[derive(Debug, Default, Clone)]
struct ArenaTrieBuffers {
    /// Reusable cursor for trie traversals.
    cursor: ArenaCursor,
    /// Trie updates built up directly during hashing and structural changes. Some when
    /// tracking updates, `None` otherwise. Initialized alongside `updates` in `set_updates`.
    updates: Option<SparseTrieUpdates>,
    /// Reusable buffer for sorted leaf updates during `update_leaves`.
    sorted_updates: Vec<(B256, LeafUpdate)>,
    /// Reusable buffer for sorted proof indices during `reveal_nodes`.
    proof_order: Vec<ProofSortKey>,
}

impl ArenaTrieBuffers {
    fn clear(&mut self) {
        if let Some(updates) = self.updates.as_mut() {
            updates.clear();
        }
    }
}

/// Borrowed arena root and optional update accumulator for batched hashing.
struct HashTarget<'a> {
    arena: &'a mut NodeArena,
    root: Index,
    base_path: Nibbles,
    updates: &'a mut Option<SparseTrieUpdates>,
    /// The number of dirty leaves the arena holds, when it is tracked (subtries track it).
    /// Hashing checks that it reaches exactly that many, which fails if a dirty leaf sits below a
    /// branch that was not marked dirty and would otherwise keep a stale hash.
    dirty_leaves: Option<u64>,
}

/// A subtrie within the arena-based parallel sparse trie.
///
/// Each subtrie owns its own arena, allowing parallel mutations across subtries.
#[derive(Debug, Clone)]
struct ArenaSparseSubtrie {
    /// The arena allocating nodes within this subtrie.
    arena: NodeArena,
    /// The root node of this subtrie.
    root: Index,
    /// The absolute path of this subtrie's root in the full trie.
    path: Nibbles,
    /// Reusable buffers for traversal, RLP encoding, and update actions.
    buffers: ArenaTrieBuffers,
    /// Reusable buffer for collecting required proofs during leaf updates.
    /// Each entry is `(index, proof)` where `index` is the position of the target in the
    /// `sorted_updates` slice passed to [`Self::update_leaves`].
    required_proofs: Vec<(usize, ArenaRequiredProof)>,
    /// Total number of revealed leaves in this subtrie.
    num_leaves: u64,
    /// Number of dirty (modified since last hash) leaves in this subtrie.
    num_dirty_leaves: u64,
}

impl ArenaSparseSubtrie {
    /// Creates a new subtrie with a pre-allocated root slot containing
    /// [`ArenaSparseNode::EmptyRoot`]. The caller must overwrite `subtrie.arena[subtrie.root]`
    /// before use.
    fn new(record_updates: bool) -> Box<Self> {
        let mut arena = NodeArena::new();
        let root =
            arena.insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Revealed });
        let buffers = ArenaTrieBuffers {
            updates: record_updates.then(SparseTrieUpdates::default),
            ..Default::default()
        };
        Box::new(Self {
            arena,
            root,
            path: Nibbles::default(),
            buffers,
            required_proofs: Vec::new(),
            num_leaves: 0,
            num_dirty_leaves: 0,
        })
    }

    /// Asserts that `num_leaves` and `num_dirty_leaves` match the actual counts in the arena.
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn debug_assert_counters(&self) {
        let (actual_leaves, actual_dirty) =
            ArenaParallelSparseTrie::count_leaves_and_dirty(&self.arena, self.root);
        debug_assert_eq!(
            self.num_leaves, actual_leaves,
            "subtrie {:?} num_leaves mismatch: stored {} vs actual {}",
            self.path, self.num_leaves, actual_leaves,
        );
        debug_assert_eq!(
            self.num_dirty_leaves, actual_dirty,
            "subtrie {:?} num_dirty_leaves mismatch: stored {} vs actual {}",
            self.path, self.num_dirty_leaves, actual_dirty,
        );
    }

    /// Collapses nodes last modified before `prune_before` into hash stubs while copying retained
    /// nodes into a compacted arena.
    ///
    /// Expects that all nodes have computed hashes (i.e. `prune` is called after hashing).
    fn prune(&mut self, prune_before: TrieNodeEpoch) -> usize {
        if prune_before == TrieNodeEpoch::UNMODIFIED {
            return 0;
        }
        let Some(root_branch_idx) = branch_idx(&self.arena, self.root) else {
            return 0;
        };

        debug_assert_eq!(self.num_dirty_leaves, 0, "prune must run after hashing");

        let mut pruned = 0usize;
        let mut pruned_leaves = 0u64;
        let mut stack: SmallVec<[Index; 64]> = SmallVec::new();
        stack.push(root_branch_idx);

        while let Some(b_idx) = stack.pop() {
            let mut children = match &self.arena.nodes_slice()[b_idx.get()] {
                ArenaSparseNode::Branch(b) => b.children,
                other => panic!("prune stack entry must be Branch, got {other:?}"),
            };
            let mut modified = false;
            for child in children.as_mut_slice() {
                let Some(old_child_idx) = child.revealed_index() else {
                    continue;
                };

                let (child_epoch, descend_idx) =
                    match &self.arena.nodes_slice()[old_child_idx.get()] {
                        ArenaSparseNode::Leaf { state, .. } => {
                            let ArenaSparseNodeState::Cached { epoch, .. } = *state else {
                                panic!("prune must run after hashing");
                            };
                            (epoch, None)
                        }
                        ArenaSparseNode::Branch(cb) => {
                            let ArenaSparseNodeState::Cached { epoch, .. } = cb.state else {
                                panic!("prune must run after hashing");
                            };
                            (epoch, Some(old_child_idx))
                        }
                        ArenaSparseNode::Extension { child: ext_branch, .. } => {
                            let ext_branch = *ext_branch;
                            let ArenaSparseNodeState::Cached { epoch, .. } =
                                self.arena[ext_branch].branch_ref().state
                            else {
                                panic!("prune must run after hashing");
                            };
                            (epoch, Some(ext_branch))
                        }
                        other => panic!("unexpected node during subtrie prune: {other:?}"),
                    };

                if child_epoch.should_prune(prune_before) {
                    let (rlp_node, p_nodes, p_leaves) =
                        free_pruned_subtree(&mut self.arena, old_child_idx);
                    *child = self.arena.insert_blinded(rlp_node);
                    modified = true;
                    pruned += p_nodes;
                    pruned_leaves += p_leaves;
                } else if let Some(next_b) = descend_idx {
                    stack.push(next_b);
                }
            }
            if modified {
                self.arena[b_idx].branch_mut().children = children;
            }
        }

        self.num_leaves -= pruned_leaves;
        if pruned > 0 && self.arena.should_compact() {
            compact_arena(&mut self.arena, &mut self.root);
            self.arena.shrink_nodes_to_fit();
        }

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();
        pruned
    }

    /// Applies leaf updates within this subtrie. Uses the same walk-down-with-cursor pattern as
    /// [`Self::reveal_nodes`], but checks accessibility for [`LeafUpdate::Touched`] entries.
    ///
    /// `sorted_updates` must be sorted lexicographically by key.
    ///
    /// Any required proofs are appended to `self.required_proofs` and should be drained by the
    /// caller after this method returns.
    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(
            subtrie = ?self.path,
            num_updates = sorted_updates.len(),
        ),
    )]
    fn update_leaves(&mut self, sorted_updates: &mut [(B256, LeafUpdate)]) {
        if sorted_updates.is_empty() {
            return;
        }
        trace!(target: TRACE_TARGET, "Subtrie update_leaves");

        debug_assert!(
            !matches!(self.arena[self.root], ArenaSparseNode::EmptyRoot { .. }),
            "subtrie root must not be EmptyRoot at start of update_leaves"
        );

        self.buffers.cursor.reset(&self.arena, self.root, self.path);

        let mut idx = 0usize;
        while idx < sorted_updates.len() {
            let key = sorted_updates[idx].0;
            let full_path = Nibbles::unpack_array(&key.0);
            let find_result = self.buffers.cursor.seek(&mut self.arena, &full_path);

            // If the path hits a blinded node, request a proof regardless of update type.
            if let SeekResult::Blinded { logical_len, .. } = find_result {
                let logical_len = logical_len as usize;
                let parent = ProofV2TargetParent::new(logical_len);
                let prefix_nibbles = logical_len + 1;
                loop {
                    let cur_key = sorted_updates[idx].0;
                    #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
                    {
                        let cur_full = Nibbles::unpack_array(&cur_key.0);
                        observe_proof_target(
                            &self.arena,
                            self.buffers.cursor.head().map(|entry| (entry.index, logical_len)),
                            &cur_full,
                            &[],
                        );
                    }
                    self.required_proofs.push((idx, ArenaRequiredProof { key: cur_key, parent }));
                    idx += 1;
                    if idx >= sorted_updates.len() ||
                        !b256_shares_nibble_prefix(&key, &sorted_updates[idx].0, prefix_nibbles)
                    {
                        break;
                    }
                }
                continue;
            }

            match &mut sorted_updates[idx].1 {
                LeafUpdate::Changed(value) if !value.is_empty() => {
                    // Upsert: insert or update a leaf with the given value.
                    let (_result, deltas) = ArenaParallelSparseTrie::upsert_leaf(
                        &mut self.arena,
                        &mut self.buffers.cursor,
                        &mut self.root,
                        &full_path,
                        value,
                        find_result,
                    );
                    self.num_leaves = (self.num_leaves as i64 + deltas.num_leaves_delta) as u64;
                    self.num_dirty_leaves =
                        (self.num_dirty_leaves as i64 + deltas.num_dirty_leaves_delta) as u64;
                }
                LeafUpdate::Changed(_) => {
                    let (result, deltas) = ArenaParallelSparseTrie::remove_leaf(
                        &mut self.arena,
                        &mut self.buffers.cursor,
                        &mut self.root,
                        key,
                        &full_path,
                        find_result,
                        &mut self.buffers.updates,
                    );
                    self.num_leaves = (self.num_leaves as i64 + deltas.num_leaves_delta) as u64;
                    self.num_dirty_leaves =
                        (self.num_dirty_leaves as i64 + deltas.num_dirty_leaves_delta) as u64;

                    // The removed leaf is already revealed, so only the blinded sibling needs a
                    // proof. The caller retries the update once that sibling is revealed.
                    if let RemoveLeafResult::NeedsProof { proof_key, parent, .. } = result {
                        self.required_proofs
                            .push((idx, ArenaRequiredProof { key: proof_key, parent }));
                    }
                }
                LeafUpdate::Touched => {}
            }
            idx += 1;
        }

        // Drain remaining cursor entries, propagating dirty state.
        self.buffers.cursor.drain(&mut self.arena);

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();
    }

    /// Reveals nodes inside this subtrie. Uses [`ArenaCursor::seek`] to locate the ancestor
    /// node, then replaces blinded children with the proof nodes.
    fn reveal_nodes(&mut self, nodes: &mut [ProofTrieNode]) -> SparseTrieResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }
        trace!(target: TRACE_TARGET, path = ?self.path, num_nodes = nodes.len(), "Subtrie reveal_nodes");

        debug_assert!(
            !matches!(self.arena[self.root], ArenaSparseNode::EmptyRoot { .. }),
            "subtrie root must not be EmptyRoot in reveal_nodes"
        );

        self.arena.reserve_for_reveal(nodes.len());
        self.buffers.cursor.reset(&self.arena, self.root, self.path);

        let mut node_idx = 0;
        while node_idx < nodes.len() {
            let find_result =
                self.buffers.cursor.seek_for_reveal(&self.arena, &nodes[node_idx].path);
            if let SeekResult::Blinded { logical_len, branch_idx, dense_child_idx } = find_result {
                let is_ext = matches!(nodes[node_idx].node, TrieNode::Extension(_));
                let next_idx = node_idx + 1 + usize::from(is_ext);
                let child_idx = if is_ext {
                    let (left, right) = nodes.split_at_mut(node_idx + 1);
                    ArenaParallelSparseTrie::reveal_node_fast(
                        &mut self.arena,
                        branch_idx,
                        dense_child_idx,
                        &mut left[node_idx],
                        Some(&mut right[0]),
                    )
                } else {
                    ArenaParallelSparseTrie::reveal_node_fast(
                        &mut self.arena,
                        branch_idx,
                        dense_child_idx,
                        &mut nodes[node_idx],
                        None,
                    )
                };
                if let Some(child_idx) = child_idx {
                    match &self.arena.nodes_slice()[child_idx.get()] {
                        ArenaSparseNode::Leaf { .. } => self.num_leaves += 1,
                        ArenaSparseNode::Branch(_) | ArenaSparseNode::Extension { .. } => {
                            self.buffers.cursor.push(
                                &self.arena,
                                child_idx,
                                logical_len as usize + 1,
                            );
                        }
                        _ => {}
                    }
                }
                node_idx = next_idx;
            } else {
                node_idx += 1;
            }
        }

        self.buffers.cursor.drain_clean();

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();

        Ok(())
    }

    /// Reveals proof nodes referenced by sorted order indices without copying `ProofTrieNode`s.
    fn reveal_nodes_indexed(
        &mut self,
        nodes: &mut [ProofTrieNode],
        order: &[ProofSortKey],
    ) -> SparseTrieResult<()> {
        if order.is_empty() {
            return Ok(());
        }
        trace!(target: TRACE_TARGET, path = ?self.path, num_nodes = order.len(), "Subtrie reveal_nodes_indexed");

        debug_assert!(
            !matches!(self.arena[self.root], ArenaSparseNode::EmptyRoot { .. }),
            "subtrie root must not be EmptyRoot in reveal_nodes_indexed"
        );

        self.arena.reserve_for_reveal(order.len());
        self.buffers.cursor.reset(&self.arena, self.root, self.path);

        let mut pos = 0usize;
        while pos < order.len() {
            let entry = order[pos];
            let cur_idx = entry.idx as usize;
            let find_result =
                self.buffers.cursor.seek_for_reveal(&self.arena, &nodes[cur_idx].path);
            if let SeekResult::Blinded { logical_len, branch_idx, dense_child_idx } = find_result {
                let is_ext = entry.is_ext();
                let next_pos = pos + 1 + usize::from(is_ext);
                let child_idx = if is_ext {
                    let ext_idx = order[pos + 1].idx as usize;
                    let (cur_node, ext_node) = if cur_idx < ext_idx {
                        let (left, right) = nodes.split_at_mut(ext_idx);
                        (&mut left[cur_idx], &mut right[0])
                    } else {
                        let (left, right) = nodes.split_at_mut(cur_idx);
                        (&mut right[0], &mut left[ext_idx])
                    };
                    ArenaParallelSparseTrie::reveal_node_fast(
                        &mut self.arena,
                        branch_idx,
                        dense_child_idx,
                        cur_node,
                        Some(ext_node),
                    )
                } else {
                    ArenaParallelSparseTrie::reveal_node_fast(
                        &mut self.arena,
                        branch_idx,
                        dense_child_idx,
                        &mut nodes[cur_idx],
                        None,
                    )
                };
                if let Some(child_idx) = child_idx {
                    match &self.arena.nodes_slice()[child_idx.get()] {
                        ArenaSparseNode::Leaf { .. } => self.num_leaves += 1,
                        ArenaSparseNode::Branch(_) | ArenaSparseNode::Extension { .. } => {
                            self.buffers.cursor.push(
                                &self.arena,
                                child_idx,
                                logical_len as usize + 1,
                            );
                        }
                        _ => {}
                    }
                }
                pos = next_pos;
            } else {
                pos += 1;
            }
        }

        self.buffers.cursor.drain_clean();

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_counters();

        Ok(())
    }
}

/// Tracks the net change in leaf counters caused by a trie mutation (upsert or removal).
/// Returned alongside [`UpsertLeafResult`] / [`RemoveLeafResult`] so the caller can maintain
/// aggregate counters on [`ArenaSparseSubtrie`] without scanning the arena.
#[derive(Debug, Default)]
struct SubtrieCounterDeltas {
    num_leaves_delta: i64,
    num_dirty_leaves_delta: i64,
}

/// Result of `upsert_leaf` indicating whether a new child was created that the caller
/// may need to wrap as a subtrie (in the upper trie).
#[derive(Debug)]
enum UpsertLeafResult {
    /// A leaf was updated in place (no structural change).
    Updated,
    /// A new leaf was created (e.g. EmptyRoot→Leaf, or root-level split).
    NewLeaf,
    /// A new child (branch or leaf) was created or inserted. The child is the cursor head
    /// and its parent is the cursor's parent.
    NewChild,
}

/// Result of `remove_leaf` indicating whether a proof is needed to complete a branch
/// collapse.
#[derive(Debug)]
enum RemoveLeafResult {
    /// No proof needed — the removal (and any collapse) completed fully.
    Removed,
    /// No leaf was found at the given path (no-op).
    NotFound,
    /// The branch collapse requires revealing a blinded sibling. The caller must request a
    /// proof for the given key below the revealed logical parent branch.
    NeedsProof { key: B256, proof_key: B256, parent: ProofV2TargetParent },
}

/// A proof request generated during leaf updates when a blinded node is encountered.
#[derive(Debug, Clone)]
struct ArenaRequiredProof {
    /// The key requiring a proof.
    key: B256,
    /// The revealed logical parent branch.
    parent: ProofV2TargetParent,
}

/// An arena-based parallel sparse trie.
///
/// Configuration for controlling when parallelism is enabled in [`ArenaParallelSparseTrie`]
/// operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArenaParallelismThresholds {
    /// Minimum number of dirty leaves in a subtrie before it is eligible for parallel hash
    /// computation. Subtries with fewer dirty leaves than this are hashed serially during
    /// [`ArenaParallelSparseTrie::update_subtrie_hashes`].
    pub min_dirty_leaves: u64,
    /// Minimum number of nodes to reveal in a subtrie before it is eligible for parallel
    /// reveal. Subtries with fewer nodes to reveal than this are revealed inline during the
    /// upper trie walk.
    pub min_revealed_nodes: usize,
    /// Minimum number of leaf updates targeting a subtrie before it is eligible for parallel
    /// update. Subtries with fewer updates than this are updated inline during the upper trie
    /// walk.
    pub min_updates: usize,
    /// Minimum number of revealed leaves in a subtrie before it is eligible for parallel
    /// pruning. Subtries with fewer leaves than this are pruned inline during the upper trie
    /// walk.
    pub min_leaves_for_prune: u64,
}

impl Default for ArenaParallelismThresholds {
    fn default() -> Self {
        Self {
            min_dirty_leaves: 64,
            min_revealed_nodes: 16,
            min_updates: 128,
            min_leaves_for_prune: 128,
        }
    }
}

/// An arena-based sparse trie whose subtries can be mutated in parallel.
///
/// ## Structure
///
/// Uses arena allocation (`NodeArena`) for node storage with direct index-based child
/// pointers, avoiding the per-node hashing overhead of a `HashMap`-based trie. The trie is split
/// into two tiers:
///
/// - **Upper trie** (`upper_arena`): Contains nodes whose path is shorter than
///   `UPPER_TRIE_MAX_DEPTH` nibbles. These are the root and its immediate children.
/// - **Lower subtries** (`ArenaSparseSubtrie`): Each child of an upper-trie branch at the depth
///   boundary becomes the root of its own subtrie, stored as an `ArenaSparseNode::Subtrie` child in
///   the upper arena. Each subtrie owns its own arena, enabling lock-free parallel mutation.
///
/// Node placement is determined by path length (not counting a branch's short key):
///
/// - Paths with **< `UPPER_TRIE_MAX_DEPTH`** nibbles live in `upper_arena`.
/// - Paths with **≥ `UPPER_TRIE_MAX_DEPTH`** nibbles live in a subtrie.
///
/// ## Node Revealing
///
/// Nodes are lazily revealed from proof data via [`SparseTrie::reveal_nodes`]. Each node is
/// placed into the upper arena or delegated to its subtrie based on path depth. Unrevealed
/// children are stored as blinded `BranchChild`s referencing their RLP encoding.
/// When multiple subtries have pending reveals, they are processed in parallel using rayon
/// (controlled by [`ArenaParallelismThresholds::min_revealed_nodes`]).
///
/// ## Leaf Operations
///
/// Leaf updates and removals are applied via [`SparseTrie::update_leaves`]. The method walks
/// the upper trie to route each update to the correct subtrie, then processes subtries in
/// parallel when the update count exceeds [`ArenaParallelismThresholds::min_updates`].
///
/// After updates, structural changes (branch collapse, subtrie unwrapping) are handled by
/// propagating dirty state back up through the upper trie.
///
/// ## Root Hash Calculation
///
/// Root hash computation follows a bottom-up approach:
///
/// 1. **[`SparseTrie::update_subtrie_hashes`]**: Takes dirty subtries from the upper arena and
///    hashes them in parallel (when dirty leaf count meets
///    [`ArenaParallelismThresholds::min_dirty_leaves`]), then walks the upper trie to restore
///    hashed subtries and inline-hash any remaining dirty nodes.
/// 2. **[`SparseTrie::root`]**: Calls `update_subtrie_hashes`, then RLP-encodes the full upper trie
///    depth-first to produce the root hash.
///
/// Each node tracks its state via `ArenaSparseNodeState` (`Revealed`, `Cached`, or `Dirty`)
/// so only modified subtrees are recomputed.
///
/// ## Pruning
///
/// [`SparseTrie::prune`] replaces nodes older than its epoch cutoff with
/// blinded `BranchChild` entries using their cached RLP, then compacts the
/// arenas. Subtries are pruned in parallel when their leaf count exceeds
/// [`ArenaParallelismThresholds::min_leaves_for_prune`].
#[derive(Debug, Clone)]
pub struct ArenaParallelSparseTrie {
    /// The arena allocating nodes in the upper trie.
    upper_arena: NodeArena,
    /// The root node of the upper trie.
    root: Index,
    /// Reusable buffers for traversal, RLP encoding, and update actions.
    buffers: ArenaTrieBuffers,
    /// Thresholds controlling when parallelism is enabled for different operations.
    parallelism_thresholds: ArenaParallelismThresholds,
}

impl ArenaParallelSparseTrie {
    /// Sets the thresholds that control when parallelism is used during operations.
    pub const fn with_parallelism_thresholds(
        mut self,
        thresholds: ArenaParallelismThresholds,
    ) -> Self {
        self.parallelism_thresholds = thresholds;
        self
    }

    /// Returns `true` if a node at the given path length should be placed in a subtrie rather
    /// than the upper arena.
    const fn should_be_subtrie(path_len: usize) -> bool {
        path_len == UPPER_TRIE_MAX_DEPTH
    }

    /// If the child at the cursor head should be a subtrie based on its depth, wraps it
    /// in [`ArenaSparseNode::Subtrie`].
    ///
    /// The child must be the cursor head and its parent the cursor's parent.
    fn maybe_wrap_in_subtrie(&mut self, child_idx: Index, child_path: &Nibbles) {
        if !Self::should_be_subtrie(child_path.len()) {
            return;
        }

        // Only branch and leaf nodes can become subtrie roots.
        if !matches!(
            self.upper_arena[child_idx],
            ArenaSparseNode::Branch(_) |
                ArenaSparseNode::Extension { .. } |
                ArenaSparseNode::Leaf { .. }
        ) {
            return;
        }

        trace!(target: TRACE_TARGET, ?child_path, "Wrapping child into subtrie");
        let mut subtrie = ArenaSparseSubtrie::new(self.buffers.updates.is_some());
        subtrie.path = *child_path;
        let mut root_node =
            mem::replace(&mut self.upper_arena[child_idx], ArenaSparseNode::TakenSubtrie);

        // Migrate any children from the upper arena into the subtrie arena.
        Self::migrate_children(&mut subtrie.arena, &mut self.upper_arena, &mut root_node);

        subtrie.arena[subtrie.root] = root_node;
        let (leaves, dirty) = Self::count_leaves_and_dirty(&subtrie.arena, subtrie.root);
        subtrie.num_leaves = leaves;
        subtrie.num_dirty_leaves = dirty;
        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        subtrie.debug_assert_counters();
        self.upper_arena[child_idx] = ArenaSparseNode::Subtrie(subtrie);
    }

    /// If the cursor head is a branch, wraps any revealed children that sit at
    /// the subtrie boundary depth (`UPPER_TRIE_MAX_DEPTH`). This is needed after
    /// structural changes like root-level splits or subtrie unwraps that can place
    /// non-subtrie nodes at the boundary depth.
    fn maybe_wrap_branch_children(&mut self, cursor: &ArenaCursor) {
        let head_idx = cursor.head().expect("cursor is non-empty").index;
        let head_path = cursor.head_path();

        let Some(branch_idx) = branch_idx(&self.upper_arena, head_idx) else { return };
        let short_key = self.upper_arena[head_idx].extension_key().copied();
        let b = self.upper_arena[branch_idx].branch_ref();
        let children: SmallVec<[_; 4]> = b
            .child_iter()
            .filter_map(|(nibble, child)| Some((nibble, child.revealed_index()?)))
            .collect();

        for (nibble, child_idx) in children {
            let mut child_path = head_path;
            if let Some(key) = short_key {
                child_path.extend(&key);
            }
            child_path.push_unchecked(nibble);
            self.maybe_wrap_in_subtrie(child_idx, &child_path);
        }
    }

    /// Checks whether the subtrie at the cursor head has become empty after updates.
    /// If the subtrie's root is [`ArenaSparseNode::EmptyRoot`] (all leaves were removed), the
    /// child slot is removed from the parent branch entirely, the subtrie is recycled, and
    /// if the parent is left with a single revealed child, it is collapsed via
    /// `collapse_branch`.
    ///
    /// The subtrie must be the cursor head and its parent the cursor's parent.
    /// Pops the subtrie entry (propagating leaf count deltas) before returning.
    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(subtrie_path = ?cursor.head_path()),
    )]
    fn maybe_unwrap_subtrie(&mut self, cursor: &mut ArenaCursor) {
        let subtrie_idx = cursor.head().expect("cursor is non-empty").index;

        let ArenaSparseNode::Subtrie(subtrie) = &self.upper_arena[subtrie_idx] else {
            return;
        };

        if !matches!(subtrie.arena[subtrie.root], ArenaSparseNode::EmptyRoot { .. }) {
            return;
        }

        let child_nibble =
            cursor.head_last_nibble().expect("subtrie path must have at least one nibble");
        let parent_idx = cursor.parent().expect("cursor has parent").index;

        // Pop the subtrie entry before mutating, so collapse_branch sees the parent as
        // the cursor head.
        cursor.pop(&mut self.upper_arena);

        self.recycle_subtrie_from_idx(subtrie_idx);

        trace!(target: TRACE_TARGET, "Unwrapping empty subtrie, removing child slot");
        debug_assert_eq!(cursor.head().expect("cursor has parent").index, parent_idx);
        // The branch structure changed (child removed), so any cached RLP is stale.
        cursor.remove_head_branch_child(&mut self.upper_arena, child_nibble);

        self.maybe_collapse_or_remove_branch(cursor);
    }

    /// Merges buffered updates from a [`ArenaSparseNode::Subtrie`] and drops it.
    ///
    /// # Panics
    ///
    /// Panics if `node` is not a `Subtrie`.
    fn recycle_subtrie(&mut self, node: ArenaSparseNode) {
        let ArenaSparseNode::Subtrie(mut subtrie) = node else {
            unreachable!("recycle_subtrie called on non-Subtrie node")
        };
        Self::merge_subtrie_updates(&mut self.buffers.updates, &mut subtrie.buffers.updates);
    }

    /// Removes a [`ArenaSparseNode::Subtrie`] from the upper arena at `idx` and recycles it.
    fn recycle_subtrie_from_idx(&mut self, idx: Index) {
        let node = self.upper_arena.remove(idx).expect("subtrie exists in arena");
        self.recycle_subtrie(node);
    }

    /// Puts a subtrie that was taken for parallel processing back into its upper arena slot.
    ///
    /// The slot must still hold the [`ArenaSparseNode::TakenSubtrie`] placeholder: indices carry
    /// no generation, so a slot that was removed and handed out again would silently be
    /// overwritten.
    fn restore_taken_subtrie(&mut self, idx: Index, subtrie: Box<ArenaSparseSubtrie>) {
        debug_assert!(
            matches!(self.upper_arena[idx], ArenaSparseNode::TakenSubtrie),
            "taken subtrie slot {idx:?} was removed or reused before restoration",
        );
        self.upper_arena[idx] = ArenaSparseNode::Subtrie(subtrie);
    }

    /// Handles cascading structural changes on the branch at the cursor head after a child
    /// has been removed.
    ///
    /// Depending on the remaining child count:
    /// - **0 children**: the branch becomes `EmptyRoot` (if root) or is removed from its parent,
    ///   cascading upward.
    /// - **1 child**: collapses the branch into its sole child, unless that child is a
    ///   `TakenSubtrie` (deferred) or blinded. If the remaining child is an empty subtrie, it is
    ///   also removed, reducing to the 0-children case.
    /// - **2+ children**: nothing to do.
    fn maybe_collapse_or_remove_branch(&mut self, cursor: &mut ArenaCursor) {
        loop {
            let branch_node_idx = cursor.head().expect("cursor is non-empty").index;
            let branch_path = cursor.head_path();

            // Read-only phase: extract the count and remaining-child info we need before
            // mutating. All values here are Copy so the borrow is released.
            let Some(branch_child_idx) = branch_idx(&self.upper_arena, branch_node_idx) else {
                return;
            };
            let count = self.upper_arena[branch_child_idx].branch_ref().state_mask.count_bits();

            if count >= 2 {
                return;
            }

            if count == 0 {
                if branch_node_idx == self.root {
                    self.upper_arena[branch_node_idx] =
                        ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Dirty };
                    if branch_child_idx != branch_node_idx {
                        self.upper_arena.remove(branch_child_idx);
                    }
                    cursor.mark_head_dirty();
                    return;
                }
                // Remove the empty branch from its parent.
                let branch_nibble = branch_path.last().expect("non-root branch");
                cursor.pop(&mut self.upper_arena);
                self.upper_arena.remove(branch_node_idx);
                if branch_child_idx != branch_node_idx {
                    self.upper_arena.remove(branch_child_idx);
                }
                cursor.remove_head_branch_child(&mut self.upper_arena, branch_nibble);
                continue; // re-check the parent
            }

            // count == 1 — determine what kind of child remains.
            let (remaining_nibble, remaining_child_idx) = {
                let b = self.upper_arena[branch_child_idx].branch_ref();
                let nibble = b.state_mask.iter().next().expect("branch has at least one child");
                (nibble, b.children[0].revealed_index())
            };

            let Some(child_idx) = remaining_child_idx else {
                debug_assert!(false, "single remaining child is blinded — should have been caught by check_subtrie_collapse_needs_proof");
                return;
            };

            if matches!(self.upper_arena[child_idx], ArenaSparseNode::TakenSubtrie) {
                // Subtrie hasn't been restored yet; collapse is deferred to the
                // post-restore phase.
                return;
            }

            // Check if the remaining child is an empty subtrie that should also be removed.
            let is_empty_subtrie = matches!(
                &self.upper_arena[child_idx],
                ArenaSparseNode::Subtrie(s) if matches!(s.arena[s.root], ArenaSparseNode::EmptyRoot { .. })
            );

            if is_empty_subtrie {
                self.recycle_subtrie_from_idx(child_idx);
                cursor.remove_head_branch_child(&mut self.upper_arena, remaining_nibble);
                continue; // now count == 0, will be handled next iteration
            }

            // Normal collapse: the remaining child is a Leaf, Branch, or non-empty Subtrie.
            Self::collapse_branch(
                &mut self.upper_arena,
                cursor,
                &mut self.root,
                &mut self.buffers.updates,
            );

            // After collapse, the remaining child (now at cursor head) may be a
            // Subtrie whose path was shortened by the collapsed branch's prefix. Since
            // should_be_subtrie requires path_len == UPPER_TRIE_MAX_DEPTH and the collapse
            // made the path shorter, the subtrie is no longer eligible — unwrap it.
            let child_idx = cursor.head().expect("cursor is non-empty").index;
            if let ArenaSparseNode::Subtrie(_) = &self.upper_arena[child_idx] {
                let ArenaSparseNode::Subtrie(mut subtrie) =
                    mem::replace(&mut self.upper_arena[child_idx], ArenaSparseNode::TakenSubtrie)
                else {
                    unreachable!()
                };
                Self::migrate_nodes(
                    &mut self.upper_arena,
                    &mut subtrie.arena,
                    subtrie.root,
                    Some(child_idx),
                );
                Self::merge_subtrie_updates(
                    &mut self.buffers.updates,
                    &mut subtrie.buffers.updates,
                );

                // The migrated subtrie root may be a branch whose children now live in
                // the upper arena at or beyond the subtrie boundary depth. Re-wrap any
                // such children as subtries.
                self.maybe_wrap_branch_children(cursor);
            }
            return;
        }
    }

    /// Merges updates from a subtrie's buffer into the parent's buffer.
    /// Both `dst` and `src` must be `Some` when updates are being tracked.
    ///
    /// Source removals cancel destination insertions (and vice versa) so that
    /// updates accumulated across multiple `root()` calls within a single block
    /// stay consistent.
    fn merge_subtrie_updates(
        dst: &mut Option<SparseTrieUpdates>,
        src: &mut Option<SparseTrieUpdates>,
    ) {
        if let Some(dst_updates) = dst.as_mut() {
            let src_updates = src.as_mut().expect("updates are enabled");

            // Source insertions cancel destination removals.
            if !src_updates.updated_nodes.is_empty() {
                if !dst_updates.removed_nodes.is_empty() {
                    for path in src_updates.updated_nodes.keys() {
                        dst_updates.removed_nodes.remove(path);
                    }
                }
                dst_updates.updated_nodes.extend(src_updates.updated_nodes.drain());
            }

            // Source removals cancel destination insertions.
            if !src_updates.removed_nodes.is_empty() {
                if !dst_updates.updated_nodes.is_empty() {
                    for path in &src_updates.removed_nodes {
                        dst_updates.updated_nodes.remove(path);
                    }
                }
                dst_updates.removed_nodes.extend(src_updates.removed_nodes.drain());
            }
        }
    }

    /// Right-pads a nibble path with zeros and packs it into a [`B256`].
    fn nibbles_to_padded_b256(path: &Nibbles) -> B256 {
        let mut bytes = [0u8; 32];
        path.pack_to(&mut bytes);
        B256::from(bytes)
    }

    /// Computes and caches `RlpNode` for all dirty nodes reachable from `root` in `arena`.
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, fields(base_path = ?base_path), ret)]
    fn update_cached_rlp(
        arena: &mut NodeArena,
        root: Index,
        base_path: Nibbles,
        buffers: &mut ArenaTrieBuffers,
        new_epoch: TrieNodeEpoch,
    ) -> RlpNode {
        let mut targets = [HashTarget {
            arena,
            root,
            base_path,
            updates: &mut buffers.updates,
            dirty_leaves: None,
        }];
        Self::hash_targets_batched(&mut targets, None, new_epoch);

        let Some(ArenaSparseNodeState::Cached { rlp_node, .. }) = node_state_ref(arena, root)
        else {
            panic!("root must be cached after update_cached_rlp");
        };
        rlp_node.clone()
    }

    /// Computes and caches `RlpNode` across a batch of subtries together, sharing SIMD Keccak-256
    /// lanes across all dirty leaves and same-height branches in the batch.
    fn update_subtries_cached_rlp_batch(
        subtries: &mut [(Index, Box<ArenaSparseSubtrie>)],
        shared_updates: Option<&mut SparseTrieUpdates>,
        new_epoch: TrieNodeEpoch,
    ) {
        let mut targets: SmallVec<[HashTarget<'_>; 32]> = SmallVec::with_capacity(subtries.len());
        for (_, subtrie) in subtries.iter_mut() {
            targets.push(HashTarget {
                arena: &mut subtrie.arena,
                root: subtrie.root,
                base_path: subtrie.path,
                updates: &mut subtrie.buffers.updates,
                dirty_leaves: Some(subtrie.num_dirty_leaves),
            });
        }
        Self::hash_targets_batched(&mut targets, shared_updates, new_epoch);
        drop(targets);

        for (_, subtrie) in subtries.iter_mut() {
            subtrie.num_dirty_leaves = 0;
            #[cfg(all(debug_assertions, not(feature = "fuzz")))]
            subtrie.debug_assert_counters();
        }
    }

    /// Level-by-level batched RLP encoding and SIMD Keccak-256 hashing across one or more arenas.
    ///
    /// 1. Discovers all uncached leaves and uncached branches across `targets` in a single
    ///    iterative DFS, tagging each branch with its bottom-up height among dirty branches.
    /// 2. Batch-hashes all discovered uncached leaves together via `KeccakBatcher`.
    /// 3. Processes branches bottom-up by height: within each height all branches are independent,
    ///    so their RLP is assembled directly into a stack buffer and hashed in SIMD batches
    ///    (followed by any wrapping extension nodes at that height).
    fn hash_targets_batched(
        targets: &mut [HashTarget<'_>],
        mut shared_updates: Option<&mut SparseTrieUpdates>,
        new_epoch: TrieNodeEpoch,
    ) {
        #[derive(Clone, Copy)]
        struct HashTag {
            target_idx: u16,
            is_extension: bool,
            node_idx: Index,
            branch_idx: Index,
            epoch: TrieNodeEpoch,
        }

        #[derive(Clone, Copy)]
        struct PendingBranch {
            target_idx: u16,
            node_idx: Index,
            branch_idx: Index,
            logical_path: Nibbles,
            was_dirty: bool,
        }

        struct DfsFrame {
            node_idx: Index,
            branch_idx: Index,
            remaining_mask: u16,
            next_child: u8,
            height: u8,
            logical_path_len: u8,
        }

        debug_assert!(targets.len() <= u16::MAX as usize);

        let mut pending_leaves: SmallVec<[HashTag; 32]> = SmallVec::new();
        let mut raw_branches: SmallVec<[(u8, PendingBranch); 64]> = SmallVec::new();
        let mut dfs_stack: SmallVec<[DfsFrame; 32]> = SmallVec::new();
        let mut level_counts = [0usize; 65];
        let mut max_height = 0usize;
        let mut dirty_branch_count = 0usize;

        // Phase 0: Discover all uncached leaves and branches grouped by bottom-up height.
        for (t_idx, target) in targets.iter_mut().enumerate() {
            let target_idx = t_idx as u16;
            let expected_dirty_leaves = target.dirty_leaves;
            let mut dirty_leaves_found = 0u64;
            'discover: {
                let root = target.root;
                let arena = &mut *target.arena;
                let record_updates = shared_updates.is_some() || target.updates.is_some();

                let (root_branch_idx, root_mask, root_ext_key) = match &arena[root] {
                    ArenaSparseNode::EmptyRoot { state } => {
                        let node_epoch = match state {
                            ArenaSparseNodeState::Cached { epoch, .. } => *epoch,
                            ArenaSparseNodeState::Revealed => TrieNodeEpoch::UNMODIFIED,
                            ArenaSparseNodeState::Dirty => new_epoch,
                        };
                        let rlp_node = RlpNode::word_rlp(&EMPTY_ROOT_HASH);
                        *arena[root].state_mut() =
                            ArenaSparseNodeState::Cached { rlp_node, epoch: node_epoch };
                        break 'discover;
                    }
                    ArenaSparseNode::Leaf { state, .. } => {
                        let epoch = match state {
                            ArenaSparseNodeState::Cached { .. } => break 'discover,
                            ArenaSparseNodeState::Revealed => TrieNodeEpoch::UNMODIFIED,
                            ArenaSparseNodeState::Dirty => {
                                dirty_leaves_found += 1;
                                new_epoch
                            }
                        };
                        pending_leaves.push(HashTag {
                            target_idx,
                            is_extension: false,
                            node_idx: root,
                            branch_idx: root,
                            epoch,
                        });
                        break 'discover;
                    }
                    ArenaSparseNode::Branch(b) => {
                        if matches!(b.state, ArenaSparseNodeState::Cached { .. }) {
                            break 'discover;
                        }
                        (root, b.state_mask.get(), None)
                    }
                    ArenaSparseNode::Extension { key, child } => {
                        let b = arena[*child].branch_ref();
                        if matches!(b.state, ArenaSparseNodeState::Cached { .. }) {
                            break 'discover;
                        }
                        (*child, b.state_mask.get(), Some(*key))
                    }
                    ArenaSparseNode::Subtrie(_) |
                    ArenaSparseNode::TakenSubtrie |
                    ArenaSparseNode::Free => {
                        unreachable!("Subtrie/TakenSubtrie/Free cannot be a subtrie's root");
                    }
                };

                let mut cur_path = target.base_path;
                if let Some(ext_key) = root_ext_key &&
                    record_updates
                {
                    cur_path.extend(&ext_key);
                }
                let root_logical_len =
                    (target.base_path.len() + root_ext_key.map_or(0, |k| k.len())) as u8;

                dfs_stack.clear();
                dfs_stack.push(DfsFrame {
                    node_idx: root,
                    branch_idx: root_branch_idx,
                    remaining_mask: root_mask,
                    next_child: 0,
                    height: 0,
                    logical_path_len: root_logical_len,
                });
                let nodes = arena.nodes_slice();
                if let ArenaSparseNode::Branch(b) = &nodes[root_branch_idx.get()] {
                    prefetch_revealed_children(arena, b);
                }

                while let Some(frame) = dfs_stack.last_mut() {
                    let b = match &nodes[frame.branch_idx.get()] {
                        ArenaSparseNode::Branch(b) => b,
                        other => panic!("frame branch_idx must be Branch, got {other:?}"),
                    };
                    let mut descended = false;

                    while frame.remaining_mask != 0 {
                        let nibble = frame.remaining_mask.trailing_zeros() as u8;
                        frame.remaining_mask &= frame.remaining_mask - 1;
                        let child = b.children[frame.next_child as usize];
                        frame.next_child += 1;

                        let Some(child_idx) = child.revealed_index() else {
                            continue;
                        };

                        match &nodes[child_idx.get()] {
                            ArenaSparseNode::Leaf { state, .. } => match state {
                                ArenaSparseNodeState::Cached { .. } => {}
                                ArenaSparseNodeState::Revealed => {
                                    pending_leaves.push(HashTag {
                                        target_idx,
                                        is_extension: false,
                                        node_idx: child_idx,
                                        branch_idx: child_idx,
                                        epoch: TrieNodeEpoch::UNMODIFIED,
                                    });
                                }
                                ArenaSparseNodeState::Dirty => {
                                    dirty_leaves_found += 1;
                                    pending_leaves.push(HashTag {
                                        target_idx,
                                        is_extension: false,
                                        node_idx: child_idx,
                                        branch_idx: child_idx,
                                        epoch: new_epoch,
                                    });
                                }
                            },
                            ArenaSparseNode::Branch(cb) => {
                                if !matches!(cb.state, ArenaSparseNodeState::Cached { .. }) {
                                    let parent_len = frame.logical_path_len;
                                    let child_len = parent_len + 1;
                                    let child_mask = cb.state_mask.get();
                                    prefetch_revealed_children(arena, cb);
                                    if record_updates {
                                        cur_path.truncate(parent_len as usize);
                                        cur_path.push_unchecked(nibble);
                                    }
                                    dfs_stack.push(DfsFrame {
                                        node_idx: child_idx,
                                        branch_idx: child_idx,
                                        remaining_mask: child_mask,
                                        next_child: 0,
                                        height: 0,
                                        logical_path_len: child_len,
                                    });
                                    descended = true;
                                    break;
                                }
                            }
                            ArenaSparseNode::Extension { key, child: ext_branch_idx } => {
                                let cb = match &nodes[ext_branch_idx.get()] {
                                    ArenaSparseNode::Branch(b) => b,
                                    other => {
                                        panic!("extension child must be Branch, got {other:?}")
                                    }
                                };
                                if !matches!(cb.state, ArenaSparseNodeState::Cached { .. }) {
                                    let parent_len = frame.logical_path_len;
                                    let child_len = parent_len + 1 + key.len() as u8;
                                    let child_mask = cb.state_mask.get();
                                    let ext_branch = *ext_branch_idx;
                                    prefetch_revealed_children(arena, cb);
                                    if record_updates {
                                        cur_path.truncate(parent_len as usize);
                                        cur_path.push_unchecked(nibble);
                                        cur_path.extend(key);
                                    }
                                    dfs_stack.push(DfsFrame {
                                        node_idx: child_idx,
                                        branch_idx: ext_branch,
                                        remaining_mask: child_mask,
                                        next_child: 0,
                                        height: 0,
                                        logical_path_len: child_len,
                                    });
                                    descended = true;
                                    break;
                                }
                            }
                            ArenaSparseNode::Subtrie(_) => {}
                            ArenaSparseNode::TakenSubtrie |
                            ArenaSparseNode::EmptyRoot { .. } |
                            ArenaSparseNode::Free => {
                                unreachable!("Unexpected child {:?}", nodes[child_idx.get()]);
                            }
                        }
                    }

                    if !descended {
                        let finished = dfs_stack.pop().expect("frame exists");
                        let was_dirty = matches!(
                            &nodes[finished.branch_idx.get()],
                            ArenaSparseNode::Branch(b) if matches!(b.state, ArenaSparseNodeState::Dirty)
                        );
                        if was_dirty {
                            dirty_branch_count += 1;
                        }
                        let logical_path = if record_updates && was_dirty {
                            cur_path.slice_unchecked(0, finished.logical_path_len as usize)
                        } else {
                            Nibbles::default()
                        };
                        let h = finished.height as usize;
                        level_counts[h] += 1;
                        if h > max_height {
                            max_height = h;
                        }
                        raw_branches.push((
                            finished.height,
                            PendingBranch {
                                target_idx,
                                node_idx: finished.node_idx,
                                branch_idx: finished.branch_idx,
                                logical_path,
                                was_dirty,
                            },
                        ));
                        if let Some(parent) = dfs_stack.last_mut() {
                            let next_h = finished.height + 1;
                            if next_h > parent.height {
                                parent.height = next_h;
                            }
                        }
                    }
                }
            }
            if let Some(expected) = expected_dirty_leaves &&
                expected != dirty_leaves_found
            {
                unreachable_dirty_leaves(expected, dirty_leaves_found);
            }
        }

        if pending_leaves.is_empty() && raw_branches.is_empty() {
            return;
        }

        let mut batcher = KeccakBatcher::<HashTag>::new();

        // Phase 1: Batch-hash all uncached leaves across all targets.
        if !pending_leaves.is_empty() {
            let mut spill_buf = Vec::new();
            let mut done_batch = [MaybeUninit::<(HashTag, B256)>::uninit(); 8];
            for (i, &leaf) in pending_leaves.iter().enumerate() {
                if let Some(ahead) = pending_leaves.get(i + PREFETCH_LEAF_AHEAD) {
                    targets[ahead.target_idx as usize].arena.prefetch_node(ahead.node_idx);
                }
                let mut n_done = 0usize;
                let embedded = {
                    let target = &targets[leaf.target_idx as usize];
                    let (key, value) = match &target.arena.nodes_slice()[leaf.node_idx.get()] {
                        ArenaSparseNode::Leaf { key, value, .. } => (key, value.as_slice()),
                        _ => unreachable!("pending leaf must be a Leaf"),
                    };
                    batcher.push_leaf_direct(key, value, leaf, &mut spill_buf, &mut |done, hash| {
                        debug_assert!(n_done < 8);
                        done_batch[n_done].write((done, hash));
                        n_done += 1;
                    })
                };
                if let Some(rlp_node) = embedded {
                    *targets[leaf.target_idx as usize].arena.nodes_slice_mut()
                        [leaf.node_idx.get()]
                    .state_mut() = ArenaSparseNodeState::Cached { rlp_node, epoch: leaf.epoch };
                } else if n_done > 0 {
                    for slot in &done_batch[..n_done] {
                        // SAFETY: done_batch[..n_done] was initialized by the flush callback above.
                        let (done, hash) = unsafe { slot.assume_init() };
                        let rlp_node = RlpNode::word_rlp(&hash);
                        *targets[done.target_idx as usize].arena.nodes_slice_mut()
                            [done.node_idx.get()]
                        .state_mut() = ArenaSparseNodeState::Cached { rlp_node, epoch: done.epoch };
                    }
                }
            }
            batcher.flush(&mut |done, hash| {
                let rlp_node = RlpNode::word_rlp(&hash);
                *targets[done.target_idx as usize].arena.nodes_slice_mut()[done.node_idx.get()]
                    .state_mut() = ArenaSparseNodeState::Cached { rlp_node, epoch: done.epoch };
            });
        }

        if raw_branches.is_empty() {
            return;
        }

        // Bucket-sort branches by bottom-up height into a single flat buffer.
        let mut level_offsets = [0usize; 66];
        let mut total_branches = 0usize;
        for h in 0..=max_height {
            level_offsets[h] = total_branches;
            total_branches += level_counts[h];
        }
        level_offsets[max_height + 1] = total_branches;

        let mut ordered: SmallVec<[PendingBranch; 64]> = SmallVec::with_capacity(total_branches);
        if max_height == 0 {
            for (_, pb) in raw_branches {
                ordered.push(pb);
            }
        } else {
            let dst = ordered.as_mut_ptr();
            let mut write_pos = level_offsets;
            for (h, pb) in raw_branches {
                let pos = write_pos[h as usize];
                // SAFETY: ordered has capacity >= total_branches and write_pos[h] stays within
                // level_offsets[h]..level_offsets[h + 1] <= total_branches.
                unsafe {
                    dst.add(pos).write(pb);
                }
                write_pos[h as usize] = pos + 1;
            }
            // SAFETY: level_offsets partitions 0..total_branches according to level_counts, and
            // raw_branches has exact level_counts[h] items at each height h, so every slot in
            // 0..total_branches was written.
            unsafe {
                ordered.set_len(total_branches);
            }
        }

        if dirty_branch_count > 0 {
            if let Some(u) = shared_updates.as_deref_mut() {
                u.updated_nodes.reserve(dirty_branch_count);
            } else if targets.len() == 1 &&
                let Some(u) = targets[0].updates.as_mut()
            {
                u.updated_nodes.reserve(dirty_branch_count);
            }
        }

        // Phase 2: Hash branches bottom-up level by level, then any wrapping extensions.
        let mut pending_exts: SmallVec<[(HashTag, RlpNode); 16]> = SmallVec::new();
        let mut branch_buf = [0u8; 560];
        let mut ext_buf = [0u8; 80];
        const EMPTY_RLP_U64: u64 = 0x8080_8080_8080_8080;

        for h in 0..=max_height {
            let level = &ordered[level_offsets[h]..level_offsets[h + 1]];
            if level.is_empty() {
                continue;
            }

            for ahead in level.iter().take(PREFETCH_BRANCH_AHEAD) {
                let arena = &*targets[ahead.target_idx as usize].arena;
                arena.prefetch_node(ahead.branch_idx);
            }
            for ahead in level.iter().take(PREFETCH_CHILDREN_AHEAD) {
                prefetch_branch_children(
                    targets[ahead.target_idx as usize].arena,
                    ahead.branch_idx,
                );
            }

            for (i, pb) in level.iter().enumerate() {
                if let Some(ahead) = level.get(i + PREFETCH_BRANCH_AHEAD) {
                    targets[ahead.target_idx as usize].arena.prefetch_node(ahead.branch_idx);
                }
                if let Some(ahead) = level.get(i + PREFETCH_CHILDREN_AHEAD) {
                    prefetch_branch_children(
                        targets[ahead.target_idx as usize].arena,
                        ahead.branch_idx,
                    );
                }
                let (branch_rlp_start, branch_rlp_end, node_epoch) = {
                    let target = &mut targets[pb.target_idx as usize];
                    let nodes = target.arena.nodes_slice();
                    let blinded = target.arena.blinded_slice();
                    let b = match &nodes[pb.branch_idx.get()] {
                        ArenaSparseNode::Branch(b) => b,
                        other => panic!("pb.branch_idx must be Branch, got {other:?}"),
                    };
                    let state_mask = b.state_mask;
                    let prev_branch_masks = b.branch_masks;
                    // `logical_path` is only set for dirty branches while recording updates, and
                    // the root (empty path) gets no update record, so only non-root dirty
                    // branches need their children's hashes.
                    let record_compact = !pb.logical_path.is_empty();

                    let mut pos = 3usize;
                    let mut node_epoch =
                        if pb.was_dirty { new_epoch } else { TrieNodeEpoch::UNMODIFIED };
                    let mut hash_mask_bits = 0u16;
                    let mut tree_mask_bits = 0u16;
                    let mut compact_hashes = [MaybeUninit::<B256>::uninit(); 16];
                    let mut num_compact_hashes = 0usize;

                    let mut prev_nibble = 0u8;
                    let mut mask = state_mask.get();
                    let mut dense_idx = 0usize;
                    while mask != 0 {
                        let nibble = mask.trailing_zeros() as u8;
                        mask &= mask - 1;

                        let gap = (nibble - prev_nibble) as usize;
                        if gap > 0 {
                            // SAFETY: gap <= 15 and pos + 16 <= 560 == branch_buf.len().
                            unsafe {
                                let p = branch_buf.as_mut_ptr().add(pos);
                                p.cast::<u64>().write_unaligned(EMPTY_RLP_U64);
                                if gap > 8 {
                                    p.add(8).cast::<u64>().write_unaligned(EMPTY_RLP_U64);
                                }
                            }
                            pos += gap;
                        }
                        prev_nibble = nibble + 1;

                        let child = b.children[dense_idx];
                        dense_idx += 1;

                        let (rlp_slice, child_epoch, hash_bit, tree_bit): (
                            &[u8],
                            TrieNodeEpoch,
                            bool,
                            bool,
                        ) = match child.revealed_index() {
                            None => {
                                let slot = child.blinded_slot().expect("child is blinded") as usize;
                                let rlp = &blinded[slot];
                                (
                                    rlp.as_slice(),
                                    TrieNodeEpoch::UNMODIFIED,
                                    prev_branch_masks.hash_mask.is_bit_set(nibble),
                                    prev_branch_masks.tree_mask.is_bit_set(nibble),
                                )
                            }
                            Some(child_idx) => match &nodes[child_idx.get()] {
                                ArenaSparseNode::Leaf { state, .. } => {
                                    let ArenaSparseNodeState::Cached { rlp_node, epoch } = state
                                    else {
                                        panic!("leaf must be cached before branch encoding");
                                    };
                                    (rlp_node.as_slice(), *epoch, false, false)
                                }
                                ArenaSparseNode::Branch(child_b) => {
                                    let ArenaSparseNodeState::Cached { rlp_node, epoch } =
                                        &child_b.state
                                    else {
                                        panic!("child branch must be cached after lower level");
                                    };
                                    (
                                        rlp_node.as_slice(),
                                        *epoch,
                                        rlp_node.is_hash(),
                                        !child_b.branch_masks.is_empty(),
                                    )
                                }
                                ArenaSparseNode::Extension { child: ext_child, .. } => {
                                    let child_b = match &nodes[ext_child.get()] {
                                        ArenaSparseNode::Branch(b) => b,
                                        other => {
                                            panic!("extension child must be Branch, got {other:?}")
                                        }
                                    };
                                    let ArenaSparseNodeState::Cached { rlp_node, epoch } =
                                        &child_b.state
                                    else {
                                        panic!(
                                            "extension branch child must be cached after lower level"
                                        );
                                    };
                                    (
                                        rlp_node.as_slice(),
                                        *epoch,
                                        false,
                                        !child_b.branch_masks.is_empty(),
                                    )
                                }
                                ArenaSparseNode::Subtrie(subtrie) => {
                                    let Some(ArenaSparseNodeState::Cached { rlp_node, epoch }) =
                                        node_state_ref(&subtrie.arena, subtrie.root)
                                    else {
                                        panic!("subtrie root must be cached");
                                    };
                                    (
                                        rlp_node.as_slice(),
                                        *epoch,
                                        subtrie.arena[subtrie.root].hash_mask_bit(),
                                        node_tree_mask_bit(&subtrie.arena, subtrie.root),
                                    )
                                }
                                ArenaSparseNode::TakenSubtrie |
                                ArenaSparseNode::EmptyRoot { .. } |
                                ArenaSparseNode::Free => {
                                    unreachable!("Unexpected child {:?}", nodes[child_idx.get()]);
                                }
                            },
                        };

                        let rlen = rlp_slice.len();
                        if rlen == 33 {
                            // SAFETY: max branch payload is 3 + 16*33 + 1 = 532 < 560, and
                            // rlp_slice has length 33.
                            unsafe {
                                let src = rlp_slice.as_ptr();
                                let dst = branch_buf.as_mut_ptr().add(pos);
                                *dst = *src;
                                core::ptr::copy_nonoverlapping(src.add(1), dst.add(1), 32);
                            }
                        } else {
                            branch_buf[pos..pos + rlen].copy_from_slice(rlp_slice);
                        }
                        pos += rlen;

                        if child_epoch > node_epoch {
                            node_epoch = child_epoch;
                        }
                        if hash_bit {
                            hash_mask_bits |= 1u16 << nibble;
                            if record_compact {
                                // Revealed children only report a hash bit for 33-byte
                                // hashes, but a blinded child's bit comes from the branch masks
                                // the proof supplied, which may mark an embedded child.
                                if rlen != 33 {
                                    blinded_child_not_a_hash();
                                }
                                // SAFETY: rlen == 33 was checked above and num_compact_hashes <
                                // 16, since each of the at most 16 children adds at most one.
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        rlp_slice.as_ptr().add(1),
                                        compact_hashes[num_compact_hashes]
                                            .as_mut_ptr()
                                            .cast::<u8>(),
                                        32,
                                    );
                                }
                                num_compact_hashes += 1;
                            }
                        }
                        if tree_bit {
                            tree_mask_bits |= 1u16 << nibble;
                        }
                    }

                    // Trailing empty child slots plus the empty branch value slot (0x80).
                    let trailing = (16 - prev_nibble) as usize + 1;
                    // SAFETY: trailing <= 17 and pos + 24 <= 560 (max pos before trailing is
                    // 3 + 16*33 = 531 when trailing == 1, or <= 3 + 15*33 + 1 = 499 when
                    // trailing >= 2; 531 + 24 = 555 <= 560).
                    unsafe {
                        let p = branch_buf.as_mut_ptr().add(pos);
                        p.cast::<u64>().write_unaligned(EMPTY_RLP_U64);
                        if trailing > 8 {
                            p.add(8).cast::<u64>().write_unaligned(EMPTY_RLP_U64);
                            if trailing > 16 {
                                *p.add(16) = 0x80;
                            }
                        }
                    }
                    pos += trailing;

                    let payload_len = pos - 3;
                    let start = if payload_len <= 55 {
                        branch_buf[2] = 0xc0 + payload_len as u8;
                        2
                    } else if payload_len <= 255 {
                        branch_buf[1] = 0xf8;
                        branch_buf[2] = payload_len as u8;
                        1
                    } else {
                        branch_buf[0] = 0xf9;
                        branch_buf[1] = (payload_len >> 8) as u8;
                        branch_buf[2] = payload_len as u8;
                        0
                    };

                    let new_branch_masks = BranchNodeMasks {
                        hash_mask: TrieMask::new(hash_mask_bits),
                        tree_mask: TrieMask::new(tree_mask_bits),
                    };
                    target.arena[pb.branch_idx].branch_mut().branch_masks = new_branch_masks;

                    // Record trie updates for dirty non-root branches.
                    let trie_updates = if pb.was_dirty {
                        match shared_updates.as_deref_mut() {
                            Some(u) => Some(u),
                            None => target.updates.as_mut(),
                        }
                    } else {
                        None
                    };
                    if let Some(trie_updates) = trie_updates &&
                        !pb.logical_path.is_empty()
                    {
                        if !prev_branch_masks.is_empty() && new_branch_masks.is_empty() {
                            if !trie_updates.updated_nodes.is_empty() {
                                trie_updates.updated_nodes.remove(&pb.logical_path);
                            }
                            trie_updates.removed_nodes.insert(pb.logical_path);
                        } else if !new_branch_masks.is_empty() {
                            let hashes = if num_compact_hashes == 0 {
                                Vec::new()
                            } else {
                                let mut v = Vec::with_capacity(num_compact_hashes);
                                // SAFETY: compact_hashes[..num_compact_hashes] were initialized
                                // above and v has capacity num_compact_hashes.
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        compact_hashes.as_ptr().cast::<B256>(),
                                        v.as_mut_ptr(),
                                        num_compact_hashes,
                                    );
                                    v.set_len(num_compact_hashes);
                                }
                                v
                            };
                            let compact = BranchNodeCompact::new(
                                state_mask,
                                new_branch_masks.tree_mask,
                                new_branch_masks.hash_mask,
                                hashes,
                                None,
                            );
                            trie_updates.updated_nodes.insert(pb.logical_path, compact);
                            if !trie_updates.removed_nodes.is_empty() {
                                trie_updates.removed_nodes.remove(&pb.logical_path);
                            }
                        }
                    }

                    (start, pos, node_epoch)
                };

                let branch_rlp = &branch_buf[branch_rlp_start..branch_rlp_end];
                let tag = HashTag {
                    target_idx: pb.target_idx,
                    is_extension: pb.node_idx != pb.branch_idx,
                    node_idx: pb.node_idx,
                    branch_idx: pb.branch_idx,
                    epoch: node_epoch,
                };
                if branch_rlp.len() < 32 {
                    let rlp_node = RlpNode::from_raw(branch_rlp).expect("branch rlp < 32");
                    if tag.is_extension {
                        pending_exts.push((tag, rlp_node));
                    } else {
                        targets[tag.target_idx as usize].arena[tag.branch_idx].branch_mut().state =
                            ArenaSparseNodeState::Cached { rlp_node, epoch: tag.epoch };
                    }
                } else {
                    batcher.push(branch_rlp, tag, &mut |done, hash| {
                        let rlp_node = RlpNode::word_rlp(&hash);
                        if done.is_extension {
                            pending_exts.push((done, rlp_node));
                        } else {
                            targets[done.target_idx as usize].arena[done.branch_idx]
                                .branch_mut()
                                .state =
                                ArenaSparseNodeState::Cached { rlp_node, epoch: done.epoch };
                        }
                    });
                }
            }

            batcher.flush(&mut |done, hash| {
                let rlp_node = RlpNode::word_rlp(&hash);
                if done.is_extension {
                    pending_exts.push((done, rlp_node));
                } else {
                    targets[done.target_idx as usize].arena[done.branch_idx].branch_mut().state =
                        ArenaSparseNodeState::Cached { rlp_node, epoch: done.epoch };
                }
            });

            if !pending_exts.is_empty() {
                for (ext_tag, branch_rlp_node) in pending_exts.drain(..) {
                    let ext_rlp = {
                        let key = targets[ext_tag.target_idx as usize].arena[ext_tag.node_idx]
                            .extension_key()
                            .expect("extension node must have extension key");
                        encode_extension_rlp(key, branch_rlp_node.as_slice(), &mut ext_buf)
                    };
                    if ext_rlp.len() < 32 {
                        let rlp_node = RlpNode::from_raw(ext_rlp).expect("ext rlp < 32");
                        targets[ext_tag.target_idx as usize].arena[ext_tag.branch_idx]
                            .branch_mut()
                            .state =
                            ArenaSparseNodeState::Cached { rlp_node, epoch: ext_tag.epoch };
                    } else {
                        batcher.push(ext_rlp, ext_tag, &mut |done, hash| {
                            let rlp_node = RlpNode::word_rlp(&hash);
                            targets[done.target_idx as usize].arena[done.branch_idx]
                                .branch_mut()
                                .state =
                                ArenaSparseNodeState::Cached { rlp_node, epoch: done.epoch };
                        });
                    }
                }
                batcher.flush(&mut |done, hash| {
                    let rlp_node = RlpNode::word_rlp(&hash);
                    targets[done.target_idx as usize].arena[done.branch_idx].branch_mut().state =
                        ArenaSparseNodeState::Cached { rlp_node, epoch: done.epoch };
                });
            }
        }
    }

    /// Immutable traversal to find a leaf value at `full_path` starting from `root` in `arena`.
    /// `path_offset` is the number of nibbles already consumed from `full_path`.
    fn get_leaf_value_in_arena<'a>(
        arena: &'a NodeArena,
        mut current: Index,
        full_path: &Nibbles,
        mut path_offset: usize,
    ) -> Option<&'a Vec<u8>> {
        loop {
            match &arena[current] {
                ArenaSparseNode::EmptyRoot { .. } |
                ArenaSparseNode::TakenSubtrie |
                ArenaSparseNode::Free => return None,
                ArenaSparseNode::Leaf { key, value, .. } => {
                    let remaining = full_path.slice_unchecked(path_offset, full_path.len());
                    return (remaining == *key).then_some(value);
                }
                ArenaSparseNode::Extension { key, child } => {
                    let logical_end = path_offset + key.len();
                    if full_path.len() <= logical_end ||
                        full_path.slice_unchecked(path_offset, logical_end) != *key
                    {
                        return None;
                    }
                    current = *child;
                    path_offset = logical_end;
                }
                ArenaSparseNode::Branch(b) => {
                    if full_path.len() <= path_offset {
                        return None;
                    }

                    let child_nibble = full_path.get_unchecked(path_offset);
                    let child_idx = BranchChildIdx::new(b.state_mask, child_nibble)?;
                    current = b.children[child_idx].revealed_index()?;
                    path_offset += 1;
                }
                ArenaSparseNode::Subtrie(subtrie) => {
                    return Self::get_leaf_value_in_arena(
                        &subtrie.arena,
                        subtrie.root,
                        full_path,
                        path_offset,
                    );
                }
            }
        }
    }

    /// Immutable traversal from the given root in `arena`, following `full_path` to find a leaf.
    /// Returns whether the leaf exists or not, or an error if a blinded node is encountered or
    /// the value doesn't match.
    fn find_leaf_in_arena(
        arena: &NodeArena,
        mut current: Index,
        full_path: &Nibbles,
        mut path_offset: usize,
        expected_value: Option<&Vec<u8>>,
    ) -> Result<LeafLookup, LeafLookupError> {
        loop {
            match &arena[current] {
                ArenaSparseNode::EmptyRoot { .. } |
                ArenaSparseNode::TakenSubtrie |
                ArenaSparseNode::Free => {
                    return Ok(LeafLookup::NonExistent);
                }
                ArenaSparseNode::Leaf { key, value, .. } => {
                    let remaining = full_path.slice(path_offset..);
                    if remaining != *key {
                        return Ok(LeafLookup::NonExistent);
                    }
                    if let Some(expected) = expected_value &&
                        *expected != *value
                    {
                        return Err(LeafLookupError::ValueMismatch {
                            path: *full_path,
                            expected: Some(expected.clone()),
                            actual: value.clone(),
                        });
                    }
                    return Ok(LeafLookup::Exists);
                }
                ArenaSparseNode::Extension { key, child } => {
                    let logical_end = path_offset + key.len();
                    if full_path.len() <= logical_end ||
                        full_path.slice(path_offset..logical_end) != *key
                    {
                        return Ok(LeafLookup::NonExistent);
                    }
                    current = *child;
                    path_offset = logical_end;
                }
                ArenaSparseNode::Branch(b) => {
                    if full_path.len() <= path_offset {
                        return Ok(LeafLookup::NonExistent);
                    }

                    let child_nibble = full_path.get_unchecked(path_offset);
                    let Some(child_idx) = BranchChildIdx::new(b.state_mask, child_nibble) else {
                        return Ok(LeafLookup::NonExistent);
                    };

                    let child = b.children[child_idx];
                    match child.revealed_index() {
                        None => {
                            let rlp_node = arena.blinded(child);
                            let hash = rlp_node
                                .as_hash()
                                .unwrap_or_else(|| keccak256(rlp_node.as_slice()));
                            let mut blinded_path = full_path.slice(..path_offset);
                            blinded_path.push_unchecked(child_nibble);
                            return Err(LeafLookupError::BlindedNode { path: blinded_path, hash });
                        }
                        Some(child_idx) => {
                            current = child_idx;
                            path_offset += 1;
                        }
                    }
                }
                ArenaSparseNode::Subtrie(subtrie) => {
                    return Self::find_leaf_in_arena(
                        &subtrie.arena,
                        subtrie.root,
                        full_path,
                        path_offset,
                        expected_value,
                    );
                }
            }
        }
    }

    /// Creates a new leaf and a new branch that splits an existing child from the new leaf at
    /// a divergence point. Returns the index of the new branch.
    ///
    /// `new_leaf_path` is the full remaining path for the new leaf (relative to the split
    /// point's parent).
    ///
    /// The old child's key (leaf) or extension key is truncated to the suffix after the
    /// divergence nibble and its state is set to dirty.
    ///
    /// The top of `stack` must be the leaf or branch being split. The top of stack will be the
    /// newly created branch once this returns.
    /// Returns `true` if the existing node was not already dirty (i.e., the split newly dirtied
    /// it).
    fn split_and_insert_leaf(
        arena: &mut NodeArena,
        cursor: &mut ArenaCursor,
        root: &mut Index,
        new_leaf_path: Nibbles,
        value: &mut Vec<u8>,
    ) -> bool {
        let old_child_idx = cursor.head().expect("cursor must have head").index;
        let old_child_short_key = arena[old_child_idx].short_key().expect("top of stack is a leaf");
        let diverge_len = new_leaf_path.common_prefix_length(old_child_short_key);

        trace!(
            target: TRACE_TARGET,
            path = ?cursor.head_path(),
            ?new_leaf_path,
            ?old_child_short_key,
            diverge_len,
            "Splitting node and inserting new leaf",
        );

        let old_child_nibble = old_child_short_key.get_unchecked(diverge_len);
        let old_child_suffix =
            old_child_short_key.slice_unchecked(diverge_len + 1, old_child_short_key.len());

        // Truncate the old child's key/extension key and mark it dirty.
        // Track whether the existing node was not already dirty (a leaf that becomes newly dirty).
        let old_child = mem::replace(&mut arena[old_child_idx], ArenaSparseNode::TakenSubtrie);
        let newly_dirtied_existing = match old_child {
            ArenaSparseNode::Leaf { value, state, .. } => {
                let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
                arena[old_child_idx] = ArenaSparseNode::Leaf {
                    key: old_child_suffix,
                    value,
                    state: ArenaSparseNodeState::Dirty,
                };
                was_clean
            }
            ArenaSparseNode::Extension { child, .. } => {
                if old_child_suffix.is_empty() {
                    let branch = arena.remove(child).expect("extension child exists");
                    arena[old_child_idx] = branch;
                    *arena[old_child_idx].state_mut() = ArenaSparseNodeState::Dirty;
                } else {
                    arena[old_child_idx] =
                        ArenaSparseNode::Extension { key: old_child_suffix, child };
                    *arena[child].state_mut() = ArenaSparseNodeState::Dirty;
                }
                // Branches don't contribute to num_dirty_leaves.
                false
            }
            _ => unreachable!("split_and_insert_leaf called on non-Leaf/Extension node"),
        };

        let short_key = new_leaf_path.slice_unchecked(0, diverge_len);
        let new_leaf_nibble = new_leaf_path.get_unchecked(diverge_len);
        debug_assert_ne!(old_child_nibble, new_leaf_nibble);

        let new_leaf_idx = arena.insert(ArenaSparseNode::Leaf {
            state: ArenaSparseNodeState::Dirty,
            key: new_leaf_path.slice_unchecked(diverge_len + 1, new_leaf_path.len()),
            value: mem::take(value),
        });

        let (first_nibble, first_child, second_nibble, second_child) =
            if old_child_nibble < new_leaf_nibble {
                (old_child_nibble, old_child_idx, new_leaf_nibble, new_leaf_idx)
            } else {
                (new_leaf_nibble, new_leaf_idx, old_child_nibble, old_child_idx)
            };

        let state_mask = TrieMask::from_nibble(first_nibble) | TrieMask::from_nibble(second_nibble);
        let mut children = BranchChildren::new();
        children.push(BranchChild::revealed(first_child));
        children.push(BranchChild::revealed(second_child));

        let branch_child_idx = arena.insert(ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state: ArenaSparseNodeState::Dirty,
            children,
            state_mask,
            branch_masks: BranchNodeMasks::default(),
        }));
        let new_branch_idx = if short_key.is_empty() {
            branch_child_idx
        } else {
            arena.insert(ArenaSparseNode::Extension { key: short_key, child: branch_child_idx })
        };

        cursor.replace_head_index(arena, root, new_branch_idx);
        newly_dirtied_existing
    }

    /// Performs a leaf upsert using a pre-computed [`SeekResult`] from
    /// [`ArenaCursor::seek`].
    ///
    /// Handles three cases based on `find_result`:
    /// 1. `RevealedLeaf` — the cursor head is a leaf; update in place or split into a branch.
    /// 2. Diverged — the path diverges within an extension key, split it.
    /// 3. `NoChild` — the target nibble has no child, insert a new leaf.
    ///
    /// The caller must handle [`SeekResult::Blinded`] and
    /// [`SeekResult::RevealedSubtrie`] before calling this function.
    /// The cursor must be non-empty when called.
    ///
    /// Returns an [`UpsertLeafResult`] and [`SubtrieCounterDeltas`] so the caller can maintain
    /// aggregate counters and decide whether to wrap the result as a subtrie.
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, fields(full_path = ?full_path))]
    fn upsert_leaf(
        arena: &mut NodeArena,
        cursor: &mut ArenaCursor,
        root: &mut Index,
        full_path: &Nibbles,
        value: &mut Vec<u8>,
        find_result: SeekResult,
    ) -> (UpsertLeafResult, SubtrieCounterDeltas) {
        trace!(target: TRACE_TARGET, ?find_result, "Upserting leaf");
        let head = cursor.head().expect("cursor is non-empty");

        match find_result {
            SeekResult::Blinded { .. } => {
                unreachable!("Blinded case must be handled by caller")
            }
            SeekResult::EmptyRoot => {
                let head_idx = head.index;
                arena[head_idx] = ArenaSparseNode::Leaf {
                    state: ArenaSparseNodeState::Dirty,
                    key: full_path.slice_unchecked(cursor.head_path_len(), full_path.len()),
                    value: mem::take(value),
                };
                cursor.mark_head_dirty();
                (
                    UpsertLeafResult::NewLeaf,
                    SubtrieCounterDeltas { num_leaves_delta: 1, num_dirty_leaves_delta: 1 },
                )
            }
            SeekResult::RevealedLeaf => {
                // RevealedLeaf guarantees the leaf's full path matches the target exactly.
                let head_idx = head.index;
                let was_clean =
                    if let ArenaSparseNode::Leaf { value: v, state, .. } = &mut arena[head_idx] {
                        if v.capacity() >= value.len() {
                            v.clear();
                            v.extend_from_slice(value);
                        } else {
                            mem::swap(v, value);
                        }
                        let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
                        *state = ArenaSparseNodeState::Dirty;
                        was_clean
                    } else {
                        unreachable!("RevealedLeaf but cursor head is not a leaf")
                    };
                cursor.mark_head_dirty();
                (
                    UpsertLeafResult::Updated,
                    SubtrieCounterDeltas {
                        num_leaves_delta: 0,
                        num_dirty_leaves_delta: was_clean as i64,
                    },
                )
            }
            SeekResult::Diverged => {
                let full_path_from_head =
                    full_path.slice_unchecked(cursor.head_path_len(), full_path.len());

                let split_dirtied_existing =
                    Self::split_and_insert_leaf(arena, cursor, root, full_path_from_head, value);

                let result = if cursor.depth() >= 1 {
                    UpsertLeafResult::NewChild
                } else {
                    UpsertLeafResult::NewLeaf
                };
                (
                    result,
                    SubtrieCounterDeltas {
                        num_leaves_delta: 1,
                        num_dirty_leaves_delta: 1 + split_dirtied_existing as i64,
                    },
                )
            }
            SeekResult::NoChild { child_nibble } => {
                let child_path_len = cursor.head_logical_branch_path_len(arena) + 1;
                let leaf_key = full_path.slice_unchecked(child_path_len, full_path.len());
                let new_leaf = arena.insert(ArenaSparseNode::Leaf {
                    state: ArenaSparseNodeState::Dirty,
                    key: leaf_key,
                    value: mem::take(value),
                });

                cursor.insert_head_branch_child(
                    arena,
                    child_nibble,
                    BranchChild::revealed(new_leaf),
                );

                // Position the cursor directly on the newly inserted leaf without re-seeking.
                cursor.push(arena, new_leaf, child_path_len);
                cursor.mark_head_dirty();

                (
                    UpsertLeafResult::NewChild,
                    SubtrieCounterDeltas { num_leaves_delta: 1, num_dirty_leaves_delta: 1 },
                )
            }
            SeekResult::RevealedSubtrie => {
                unreachable!("RevealedSubtrie must be handled by caller")
            }
        }
    }

    /// Removes a leaf node from the trie using a pre-computed [`SeekResult`] from
    /// [`ArenaCursor::seek`].
    ///
    /// Only the `RevealedLeaf` case performs a removal — the leaf must exist and its full path
    /// must match `full_path`. All other cases (`Diverged`, `NoChild`) are no-ops since the leaf
    /// doesn't exist at that path.
    ///
    /// When removing a leaf from a branch, if the branch is left with only one remaining child,
    /// the branch is collapsed: the remaining child absorbs the extension key and child's nibble
    /// as a prefix to its own key or extension key, and replaces the branch in the parent.
    /// If the remaining child is blinded, the collapse cannot proceed and a
    /// [`RemoveLeafResult::NeedsProof`] is returned so the caller can request a proof.
    ///
    /// The caller must handle [`SeekResult::Blinded`] and
    /// [`SeekResult::RevealedSubtrie`] before calling this function.
    fn remove_leaf(
        arena: &mut NodeArena,
        cursor: &mut ArenaCursor,
        root: &mut Index,
        key: B256,
        full_path: &Nibbles,
        find_result: SeekResult,
        updates: &mut Option<SparseTrieUpdates>,
    ) -> (RemoveLeafResult, SubtrieCounterDeltas) {
        match find_result {
            SeekResult::Blinded { .. } | SeekResult::RevealedSubtrie => {
                unreachable!("Blinded/RevealedSubtrie must be handled by caller")
            }
            SeekResult::EmptyRoot | SeekResult::Diverged | SeekResult::NoChild { .. } => {
                (RemoveLeafResult::NotFound, SubtrieCounterDeltas::default())
            }
            SeekResult::RevealedLeaf => {
                // RevealedLeaf guarantees the leaf's full path matches the target exactly.
                let head_idx = cursor.head().expect("cursor is non-empty").index;

                trace!(
                    target: TRACE_TARGET,
                    path = ?cursor.head_path(),
                    ?full_path,
                    "Removing leaf",
                );

                // Before mutating, check if removing this leaf would leave the parent
                // branch with a single blinded sibling (requiring a proof to collapse).
                if let Some(parent_entry) = cursor.parent() {
                    let parent_idx = parent_entry.index;
                    let child_nibble = cursor.head_last_nibble().expect("non-root leaf");
                    let parent_branch = branch_data(arena, parent_idx);

                    if parent_branch.state_mask.count_bits() == 2 &&
                        parent_branch.sibling_child(child_nibble).is_blinded()
                    {
                        let sibling_nibble = parent_branch
                            .state_mask
                            .iter()
                            .find(|&n| n != child_nibble)
                            .expect("branch has two children");
                        let mut sibling_path = cursor.parent_logical_branch_path(arena);
                        sibling_path.push_unchecked(sibling_nibble);
                        trace!(target: TRACE_TARGET, ?full_path, ?sibling_path, "Removal would collapse branch onto blinded sibling, requesting proof");
                        #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
                        observe_proof_target(
                            arena,
                            Some((parent_idx, sibling_path.len() - 1)),
                            &sibling_path,
                            &[],
                        );
                        return (
                            RemoveLeafResult::NeedsProof {
                                key,
                                proof_key: Self::nibbles_to_padded_b256(&sibling_path),
                                parent: ProofV2TargetParent::new(
                                    sibling_path
                                        .len()
                                        .checked_sub(1)
                                        .expect("sibling path has a child nibble"),
                                ),
                            },
                            SubtrieCounterDeltas::default(),
                        );
                    }
                }

                // Check if the removed leaf was dirty before removing it.
                let removed_was_dirty =
                    matches!(arena[head_idx].state_ref(), Some(ArenaSparseNodeState::Dirty));

                if cursor.depth() == 0 {
                    // The leaf is the root — replace with EmptyRoot and reset the cursor
                    // so subsequent iterations can call seek normally.
                    let head_path = cursor.head_path();
                    arena.remove(head_idx);
                    *root = arena
                        .insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Dirty });
                    cursor.reset(arena, *root, head_path);
                    return (
                        RemoveLeafResult::Removed,
                        SubtrieCounterDeltas {
                            num_leaves_delta: -1,
                            num_dirty_leaves_delta: -(removed_was_dirty as i64),
                        },
                    );
                }

                // Pop the leaf entry, propagating dirty state to the parent.
                let child_nibble = cursor.head_last_nibble().expect("non-root leaf");
                cursor.pop(arena);

                // The parent must be a branch. Remove the leaf from the arena and from the
                // parent's children.
                arena.remove(head_idx);
                let remaining = cursor.remove_head_branch_child(arena, child_nibble).state_mask;

                // If the branch now has only one child, collapse it. The blinded sibling
                // case was already handled above before any mutations.
                let collapse_dirtied_leaf = if remaining.count_bits() == 1 {
                    Self::collapse_branch(arena, cursor, root, updates)
                } else {
                    false
                };
                (
                    RemoveLeafResult::Removed,
                    SubtrieCounterDeltas {
                        num_leaves_delta: -1,
                        num_dirty_leaves_delta: (collapse_dirtied_leaf as i64) -
                            (removed_was_dirty as i64),
                    },
                )
            }
        }
    }

    /// Checks whether a subtrie receiving only removals would cause its parent branch to collapse
    /// onto a single blinded sibling. If so, returns the proof needed to reveal that blinded
    /// sibling so the caller can request it and skip the subtrie's updates.
    ///
    /// Returns `Some(proof)` for the blinded sibling when the edge-case applies, `None` otherwise.
    fn check_subtrie_collapse_needs_proof(
        arena: &NodeArena,
        cursor: &ArenaCursor,
        subtrie_updates: &[(B256, LeafUpdate)],
    ) -> Option<ArenaRequiredProof> {
        // The subtrie is the cursor head; its parent is the cursor's parent.
        let subtrie_entry = cursor.head()?;
        let subtrie_num_leaves = match &arena[subtrie_entry.index] {
            ArenaSparseNode::Subtrie(s) => s.num_leaves,
            _ => return None,
        };
        if (subtrie_updates.len() as u64) < subtrie_num_leaves {
            return None;
        }

        let mut num_removals = 0u64;
        for (_, u) in subtrie_updates {
            match u {
                LeafUpdate::Changed(v) if v.is_empty() => num_removals += 1,
                LeafUpdate::Changed(_) => return None,
                LeafUpdate::Touched => {}
            }
        }

        if num_removals < subtrie_num_leaves {
            return None;
        }

        let child_nibble =
            cursor.head_last_nibble().expect("subtrie path must have at least one nibble");

        let parent_entry = cursor.parent()?;
        let parent_branch = branch_data(arena, parent_entry.index);
        if parent_branch.state_mask.count_bits() != 2 {
            return None;
        }

        if !parent_branch.sibling_child(child_nibble).is_blinded() {
            return None;
        }

        let sibling_nibble = parent_branch
            .state_mask
            .iter()
            .find(|&n| n != child_nibble)
            .expect("branch has two children");
        let mut sibling_path = cursor.parent_logical_branch_path(arena);
        sibling_path.push_unchecked(sibling_nibble);

        #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
        observe_proof_target(
            arena,
            Some((parent_entry.index, sibling_path.len() - 1)),
            &sibling_path,
            &[],
        );
        Some(ArenaRequiredProof {
            key: Self::nibbles_to_padded_b256(&sibling_path),
            parent: ProofV2TargetParent::new(
                sibling_path.len().checked_sub(1).expect("sibling path has a child nibble"),
            ),
        })
    }

    /// Collapses a branch node that has exactly one remaining revealed child. The branch's
    /// extension key, the remaining child's nibble, and the child's own key or extension key are
    /// concatenated to form the child's new key or extension key. The child then replaces the
    /// branch in the grandparent (or becomes the new root).
    ///
    /// The caller must verify that the remaining child is not blinded before calling this function.
    ///
    /// The branch being collapsed must be the current cursor head. The cursor head will be
    /// replaced with the remaining child which has taken its place.
    /// Returns `true` if the collapse dirtied a surviving leaf that was not already dirty.
    fn collapse_branch(
        arena: &mut NodeArena,
        cursor: &mut ArenaCursor,
        root: &mut Index,
        updates: &mut Option<SparseTrieUpdates>,
    ) -> bool {
        let branch_node_idx = cursor.head().expect("cursor is non-empty").index;
        let branch_child_idx = branch_idx(arena, branch_node_idx).expect("cursor head is a branch");
        let branch = arena[branch_child_idx].branch_ref();
        let remaining_nibble =
            branch.state_mask.iter().next().expect("branch has at least one child");
        let branch_short_key = arena[branch_node_idx].extension_key().copied().unwrap_or_default();

        debug_assert_eq!(
            branch.state_mask.count_bits(),
            1,
            "collapse_branch requires exactly 1 child"
        );
        debug_assert!(
            !branch.children[0].is_blinded(),
            "collapse_branch called with a blinded remaining child"
        );

        trace!(
            target: TRACE_TARGET,
            path = ?cursor.head_path(),
            short_key = ?branch_short_key,
            branch_masks = ?branch.branch_masks,
            ?remaining_nibble,
            "Collapsing single-child branch",
        );

        // Record the collapsed branch's logical path for trie update tracking if it
        // was previously persisted in the DB trie.
        if let Some(trie_updates) = updates.as_mut() &&
            !branch.branch_masks.is_empty()
        {
            let logical_path = cursor.head_logical_branch_path(arena);
            if !logical_path.is_empty() {
                trie_updates.updated_nodes.remove(&logical_path);
                trie_updates.removed_nodes.insert(logical_path);
            }
        }

        // Build the prefix: extension key + remaining child's nibble.
        let mut prefix = branch_short_key;
        prefix.push_unchecked(remaining_nibble);

        let child_idx = branch.children[0].revealed_index().expect("remaining child is revealed");

        // Prepend the prefix to the child's key or extension key and mark dirty.
        // Track whether a leaf was newly dirtied by this collapse.
        let child = mem::replace(&mut arena[child_idx], ArenaSparseNode::TakenSubtrie);
        let (replacement_idx, newly_dirtied_leaf) = match child {
            ArenaSparseNode::Leaf { key, value, state } => {
                let mut new_key = prefix;
                new_key.extend(&key);
                let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
                arena[child_idx] = ArenaSparseNode::Leaf {
                    key: new_key,
                    state: ArenaSparseNodeState::Dirty,
                    value,
                };
                (child_idx, was_clean)
            }
            ArenaSparseNode::Extension { key, child } => {
                let mut new_key = prefix;
                new_key.extend(&key);
                arena[child_idx] = ArenaSparseNode::Extension { key: new_key, child };
                *arena[child].state_mut() = ArenaSparseNodeState::Dirty;
                (child_idx, false)
            }
            ArenaSparseNode::Branch(branch) => {
                let new_branch_idx = arena.insert(ArenaSparseNode::Branch(branch));
                *arena[new_branch_idx].state_mut() = ArenaSparseNodeState::Dirty;
                arena[child_idx] =
                    ArenaSparseNode::Extension { key: prefix, child: new_branch_idx };
                (child_idx, false)
            }
            ArenaSparseNode::Subtrie(mut subtrie) => {
                subtrie.path = cursor.head_path();
                let root = subtrie.root;
                let root_node =
                    mem::replace(&mut subtrie.arena[root], ArenaSparseNode::TakenSubtrie);
                match root_node {
                    ArenaSparseNode::Branch(branch) => {
                        let child = subtrie.arena.insert(ArenaSparseNode::Branch(branch));
                        subtrie.arena[root] = ArenaSparseNode::Extension { key: prefix, child };
                        *subtrie.arena[child].state_mut() = ArenaSparseNodeState::Dirty;
                    }
                    ArenaSparseNode::Extension { key, child } => {
                        let mut new_key = prefix;
                        new_key.extend(&key);
                        subtrie.arena[root] = ArenaSparseNode::Extension { key: new_key, child };
                        *subtrie.arena[child].state_mut() = ArenaSparseNodeState::Dirty;
                    }
                    ArenaSparseNode::Leaf { key, value, state } => {
                        let mut new_key = prefix;
                        new_key.extend(&key);
                        let was_clean = !matches!(state, ArenaSparseNodeState::Dirty);
                        subtrie.arena[root] = ArenaSparseNode::Leaf {
                            key: new_key,
                            value,
                            state: ArenaSparseNodeState::Dirty,
                        };
                        if was_clean {
                            subtrie.num_dirty_leaves += 1;
                        }
                    }
                    _ => {
                        unreachable!("subtrie root must be a Branch or Leaf during collapse_branch")
                    }
                }
                arena[child_idx] = ArenaSparseNode::Subtrie(subtrie);
                (child_idx, false)
            }
            _ => unreachable!("remaining child must be Leaf, Branch, Extension, or Subtrie"),
        };

        // Replace the branch with the remaining child in the grandparent (or root).
        cursor.replace_head_index(arena, root, replacement_idx);

        // Free the collapsed branch.
        arena.remove(branch_node_idx);
        if branch_node_idx != branch_child_idx {
            arena.remove(branch_child_idx);
        }
        newly_dirtied_leaf
    }

    /// Counts the total leaves and dirty leaves in a subtree rooted at `idx`.
    fn count_leaves_and_dirty(arena: &NodeArena, idx: Index) -> (u64, u64) {
        match &arena[idx] {
            ArenaSparseNode::Leaf { state, .. } => {
                let dirty = matches!(state, ArenaSparseNodeState::Dirty) as u64;
                (1, dirty)
            }
            ArenaSparseNode::Branch(b) => {
                let mut leaves = 0u64;
                let mut dirty = 0u64;
                for c in &b.children {
                    if let Some(child_idx) = c.revealed_index() {
                        let (l, d) = Self::count_leaves_and_dirty(arena, child_idx);
                        leaves += l;
                        dirty += d;
                    }
                }
                (leaves, dirty)
            }
            ArenaSparseNode::Extension { child, .. } => Self::count_leaves_and_dirty(arena, *child),
            _ => (0, 0),
        }
    }

    /// Asserts that every node in the upper arena satisfies the subtrie structure invariant:
    /// - Nodes at `UPPER_TRIE_MAX_DEPTH` path length must be `Subtrie` (or `TakenSubtrie`).
    /// - Nodes at other depths must NOT be `Subtrie`.
    ///
    /// Uses the cursor to DFS the upper arena, checking each visited node's path length.
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn debug_assert_subtrie_structure(&mut self) {
        let mut cursor = mem::take(&mut self.buffers.cursor);
        cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        loop {
            let result = cursor.next(&mut self.upper_arena, |_, _| true);
            match result {
                NextResult::Done => break,
                NextResult::NonBranch | NextResult::Branch => {
                    let path_len = cursor.head_path_len();
                    let node = &self.upper_arena[cursor.head().expect("cursor is non-empty").index];

                    if Self::should_be_subtrie(path_len) {
                        debug_assert!(
                            matches!(
                                node,
                                ArenaSparseNode::Subtrie(_) | ArenaSparseNode::TakenSubtrie
                            ),
                            "node at path_len={path_len} should be a Subtrie but is {node:?}",
                        );
                    } else {
                        debug_assert!(
                            !matches!(node, ArenaSparseNode::Subtrie(_)),
                            "node at path_len={path_len} should NOT be a Subtrie but is",
                        );
                    }
                }
            }
        }

        self.buffers.cursor = cursor;
    }

    /// Recursively migrates all nodes from `src` into `dst`, starting at `src_idx`.
    /// Branch children's `Revealed` indices are remapped to the new `dst` indices during
    /// the migration.
    ///
    /// If `dst_slot` is `Some(idx)`, the node at `src_idx` is placed into `dst[idx]`
    /// (overwriting); otherwise a new slot is allocated. Returns the `dst` index of the
    /// migrated node.
    fn migrate_nodes(
        dst: &mut NodeArena,
        src: &mut NodeArena,
        src_idx: Index,
        dst_slot: Option<Index>,
    ) -> Index {
        let mut node = src.remove(src_idx).expect("node exists in source arena");

        // Recursively migrate children first so their new indices are known.
        Self::migrate_children(dst, src, &mut node);

        if let Some(slot) = dst_slot {
            dst[slot] = node;
            slot
        } else {
            dst.insert(node)
        }
    }

    /// Moves a node's children from `src` to `dst`: revealed children are migrated recursively
    /// with [`Self::migrate_nodes`], blinded children have their RLP moved into `dst`'s side
    /// table. `node` must already be detached from `src`.
    fn migrate_children(dst: &mut NodeArena, src: &mut NodeArena, node: &mut ArenaSparseNode) {
        match node {
            ArenaSparseNode::Extension { child, .. } => {
                *child = Self::migrate_nodes(dst, src, *child, None);
            }
            ArenaSparseNode::Branch(branch) => {
                for child in &mut branch.children {
                    *child = match child.revealed_index() {
                        Some(child_idx) => {
                            BranchChild::revealed(Self::migrate_nodes(dst, src, child_idx, None))
                        }
                        None => dst.insert_blinded(src.take_blinded(*child)),
                    };
                }
            }
            _ => {}
        }
    }

    /// Reveals a single proof node using a pre-computed [`SeekResult`] from
    /// [`ArenaCursor::seek`].
    ///
    /// If the result is `Blinded`, the blinded child is replaced with the proof node (converted to
    /// an arena node with `Cached` state). All other cases (already revealed, no child, diverged,
    /// leaf head) are no-ops — the proof node is skipped.
    ///
    /// Returns the `Index` of the revealed node in the arena, if any was revealed.
    /// Frees an expired upper-arena subtree in place, recycling any subtries inside it and
    /// returning the root's cached `RlpNode` together with the total pruned node count.
    fn free_pruned_upper_subtree(&mut self, root_idx: Index) -> (RlpNode, usize) {
        let root_node = self.upper_arena.remove(root_idx).expect("pruned upper root exists");
        let mut pruned = 1usize;
        let mut stack: SmallVec<[Index; 16]> = SmallVec::new();

        let rlp_node = match root_node {
            ArenaSparseNode::Subtrie(mut s) => {
                let rlp = node_state_ref(&s.arena, s.root)
                    .and_then(ArenaSparseNodeState::cached_rlp_node)
                    .cloned()
                    .expect("prune must run after hashing");
                let count = s.arena.len();
                Self::merge_subtrie_updates(&mut self.buffers.updates, &mut s.buffers.updates);
                return (rlp, count);
            }
            ArenaSparseNode::Leaf {
                state: ArenaSparseNodeState::Cached { rlp_node, .. }, ..
            } => {
                return (rlp_node, 1);
            }
            ArenaSparseNode::Branch(b) => {
                let ArenaSparseNodeState::Cached { rlp_node, .. } = b.state else {
                    panic!("prune must run after hashing");
                };
                for c in &b.children {
                    match c.revealed_index() {
                        Some(ci) => stack.push(ci),
                        None => self.upper_arena.free_blinded(*c),
                    }
                }
                rlp_node
            }
            ArenaSparseNode::Extension { child, .. } => {
                pruned += 1;
                let ArenaSparseNode::Branch(b) =
                    self.upper_arena.remove(child).expect("extension child exists")
                else {
                    panic!("extension child must be Branch");
                };
                let ArenaSparseNodeState::Cached { rlp_node, .. } = b.state else {
                    panic!("prune must run after hashing");
                };
                for c in &b.children {
                    match c.revealed_index() {
                        Some(ci) => stack.push(ci),
                        None => self.upper_arena.free_blinded(*c),
                    }
                }
                rlp_node
            }
            other => panic!("unexpected pruned upper node {other:?}"),
        };

        while let Some(idx) = stack.pop() {
            let node = self.upper_arena.remove(idx).expect("pruned upper descendant exists");
            match node {
                ArenaSparseNode::Subtrie(mut s) => {
                    pruned += s.arena.len();
                    Self::merge_subtrie_updates(&mut self.buffers.updates, &mut s.buffers.updates);
                }
                ArenaSparseNode::Leaf { .. } => pruned += 1,
                ArenaSparseNode::Extension { child, .. } => {
                    pruned += 1;
                    stack.push(child);
                }
                ArenaSparseNode::Branch(b) => {
                    pruned += 1;
                    for c in &b.children {
                        match c.revealed_index() {
                            Some(ci) => stack.push(ci),
                            None => self.upper_arena.free_blinded(*c),
                        }
                    }
                }
                other => panic!("unexpected pruned upper descendant {other:?}"),
            }
        }

        (rlp_node, pruned)
    }

    /// Reveals a single blinded proof node using the pre-located parent branch and dense child
    /// index from `SeekResult::Blinded`.
    #[inline]
    fn reveal_node_fast(
        arena: &mut NodeArena,
        head_branch_idx: Index,
        dense_child_idx: BranchChildIdx,
        node: &mut ProofTrieNode,
        extension_child: Option<&mut ProofTrieNode>,
    ) -> Option<Index> {
        let child = arena[head_branch_idx].branch_ref().children[dense_child_idx];
        if !child.is_blinded() {
            return None;
        }
        let cached_rlp = arena.take_blinded(child);

        let initial_state =
            ArenaSparseNodeState::Cached { rlp_node: cached_rlp, epoch: TrieNodeEpoch::UNMODIFIED };
        let new_node =
            ArenaSparseNode::from_proof_node_in_place(arena, node, extension_child, initial_state);
        let child_idx = arena.insert(new_node);
        arena[head_branch_idx].branch_mut().children[dense_child_idx] =
            BranchChild::revealed(child_idx);

        Some(child_idx)
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    #[allow(dead_code)]
    fn reveal_node(
        arena: &mut NodeArena,
        cursor: &ArenaCursor,
        node: &mut ProofTrieNode,
        extension_child: Option<ProofTrieNode>,
        find_result: SeekResult,
    ) -> Option<Index> {
        let SeekResult::Blinded { branch_idx: head_branch_idx, dense_child_idx, .. } = find_result
        else {
            // Already revealed, no child slot, or diverged — skip this proof node.
            return None;
        };
        let _ = cursor;
        let mut ext = extension_child;
        Self::reveal_node_fast(arena, head_branch_idx, dense_child_idx, node, ext.as_mut())
    }

    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn collect_reachable_nodes(
        arena: &NodeArena,
        idx: Index,
        reachable: &mut alloy_primitives::map::HashSet<Index>,
    ) {
        if !reachable.insert(idx) {
            return;
        }
        match &arena[idx] {
            ArenaSparseNode::Extension { child, .. } => {
                Self::collect_reachable_nodes(arena, *child, reachable);
            }
            ArenaSparseNode::Branch(b) => {
                for child in &b.children {
                    if let Some(child_idx) = child.revealed_index() {
                        Self::collect_reachable_nodes(arena, child_idx, reachable);
                    }
                }
            }
            _ => {}
        }
    }

    #[cfg(all(debug_assertions, not(feature = "fuzz")))]
    fn assert_no_orphaned_nodes(arena: &NodeArena, root: Index, label: &str) {
        let mut reachable = alloy_primitives::map::HashSet::default();
        Self::collect_reachable_nodes(arena, root, &mut reachable);
        let all_indices: alloy_primitives::map::HashSet<Index> =
            arena.iter().map(|(idx, _)| idx).collect();
        let orphaned: Vec<_> = all_indices.difference(&reachable).collect();
        debug_assert!(
            orphaned.is_empty(),
            "{label} has {} orphaned node(s): {orphaned:?}",
            orphaned.len(),
        );
    }
}

#[cfg(all(debug_assertions, not(feature = "fuzz")))]
impl Drop for ArenaParallelSparseTrie {
    fn drop(&mut self) {
        Self::assert_no_orphaned_nodes(&self.upper_arena, self.root, "upper arena");

        for (_, node) in self.upper_arena.iter() {
            if let Some(subtrie) = node.as_subtrie() {
                Self::assert_no_orphaned_nodes(
                    &subtrie.arena,
                    subtrie.root,
                    &alloc::format!("subtrie {:?}", subtrie.path),
                );
            }
        }
    }
}

impl Default for ArenaParallelSparseTrie {
    fn default() -> Self {
        let mut upper_arena = NodeArena::new();
        let root = upper_arena
            .insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Revealed });
        Self {
            upper_arena,
            root,
            buffers: ArenaTrieBuffers::default(),
            parallelism_thresholds: ArenaParallelismThresholds::default(),
        }
    }
}

impl SparseTrie for ArenaParallelSparseTrie {
    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    fn set_root(
        &mut self,
        nodes: &mut [ProofTrieNode],
        retain_updates: bool,
    ) -> SparseTrieResult<()> {
        debug_assert!(
            matches!(self.upper_arena[self.root], ArenaSparseNode::EmptyRoot { .. }),
            "set_root called on a trie that already has revealed nodes"
        );

        let nodes = sort_proof_nodes(nodes);
        assert!(
            !nodes.is_empty() && nodes[0].path.is_empty(),
            "calculator root batch must contain the root at the empty path"
        );
        validate_extension_child(&nodes[0], nodes.get(1))?;
        let extension_child = take_extension_child(nodes, 0);
        let root = mem::replace(&mut nodes[0], ProofTrieNode::empty());
        self.upper_arena[self.root] = ArenaSparseNode::from_proof_node(
            &mut self.upper_arena,
            root,
            extension_child,
            ArenaSparseNodeState::Revealed,
        );
        self.set_updates(retain_updates);
        Ok(())
    }

    fn set_updates(&mut self, retain_updates: bool) {
        if retain_updates {
            self.buffers.updates.get_or_insert_with(SparseTrieUpdates::default).clear();
        } else {
            self.buffers.updates = None;
        }
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, fields(num_nodes = nodes.len()))]
    fn reveal_nodes(&mut self, nodes: &mut [ProofTrieNode]) -> SparseTrieResult<()> {
        if nodes.is_empty() {
            return Ok(());
        }

        if matches!(self.upper_arena[self.root], ArenaSparseNode::EmptyRoot { .. }) {
            trace!(target: TRACE_TARGET, "Skipping reveal_nodes on empty root");
            return Ok(());
        }

        let mut order = mem::take(&mut self.buffers.proof_order);
        let sort_res = sort_and_validate_proof_indices(nodes, &mut order);
        if let Err(err) = sort_res {
            order.clear();
            self.buffers.proof_order = order;
            return Err(err);
        }
        if order.is_empty() {
            self.buffers.proof_order = order;
            return Ok(());
        }

        let threshold = self.parallelism_thresholds.min_revealed_nodes;

        // Take the cursor out to avoid borrow conflicts with self.
        let mut cursor = mem::take(&mut self.buffers.cursor);
        cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        // Skip root node if present (set_root handles the root).
        let mut pos = if order[0].len() == 0 { 1 } else { 0 };

        // Walk the upper trie, revealing upper nodes inline and collecting subtrie work.
        // Subtries with enough nodes to reveal are taken for parallel processing; the rest
        // are revealed inline.
        let mut taken = SmallVec::<[_; 32]>::new();

        while pos < order.len() {
            let entry = order[pos];
            let cur_idx = entry.idx as usize;
            let find_result = cursor.seek_for_reveal(&self.upper_arena, &nodes[cur_idx].path);

            match find_result {
                SeekResult::Blinded { logical_len, branch_idx, dense_child_idx } => {
                    // Save the proof node's path before reveal_node consumes it.
                    let child_path = nodes[cur_idx].path;
                    let is_ext = entry.is_ext();
                    let next_pos = pos + 1 + usize::from(is_ext);
                    let child_idx = if is_ext {
                        let ext_idx = order[pos + 1].idx as usize;
                        let (cur_node, ext_node) = if cur_idx < ext_idx {
                            let (left, right) = nodes.split_at_mut(ext_idx);
                            (&mut left[cur_idx], &mut right[0])
                        } else {
                            let (left, right) = nodes.split_at_mut(cur_idx);
                            (&mut right[0], &mut left[ext_idx])
                        };
                        Self::reveal_node_fast(
                            &mut self.upper_arena,
                            branch_idx,
                            dense_child_idx,
                            cur_node,
                            Some(ext_node),
                        )
                    } else {
                        Self::reveal_node_fast(
                            &mut self.upper_arena,
                            branch_idx,
                            dense_child_idx,
                            &mut nodes[cur_idx],
                            None,
                        )
                    };
                    pos = next_pos;

                    if let Some(child_idx) = child_idx {
                        if Self::should_be_subtrie(child_path.len()) {
                            self.maybe_wrap_in_subtrie(child_idx, &child_path);
                        } else if matches!(
                            self.upper_arena.nodes_slice()[child_idx.get()],
                            ArenaSparseNode::Branch(_) | ArenaSparseNode::Extension { .. }
                        ) {
                            cursor.push(&self.upper_arena, child_idx, logical_len as usize + 1);
                        }
                    }
                }
                SeekResult::RevealedSubtrie => {
                    let child_idx = cursor.head().expect("cursor is non-empty").index;
                    debug_assert_eq!(cursor.head_path_len(), UPPER_TRIE_MAX_DEPTH);
                    let prefix_byte = (entry.prefix >> 56) as u8;

                    let subtrie_start = pos;
                    while pos < order.len() &&
                        order[pos].len() >= UPPER_TRIE_MAX_DEPTH as u8 &&
                        (order[pos].prefix >> 56) as u8 == prefix_byte
                    {
                        pos += 1;
                    }
                    let num_subtrie_nodes = pos - subtrie_start;

                    if num_subtrie_nodes >= threshold {
                        // Take subtrie for parallel reveal.
                        let ArenaSparseNode::Subtrie(subtrie) = mem::replace(
                            &mut self.upper_arena[child_idx],
                            ArenaSparseNode::TakenSubtrie,
                        ) else {
                            unreachable!("RevealedSubtrie must point to a Subtrie node")
                        };
                        taken.push((child_idx, subtrie, subtrie_start..pos));
                    } else {
                        // Reveal inline.
                        let ArenaSparseNode::Subtrie(subtrie) = &mut self.upper_arena[child_idx]
                        else {
                            unreachable!("RevealedSubtrie must point to a Subtrie node")
                        };
                        if let Err(err) =
                            subtrie.reveal_nodes_indexed(nodes, &order[subtrie_start..pos])
                        {
                            cursor.drain_clean();
                            self.buffers.cursor = cursor;
                            order.clear();
                            self.buffers.proof_order = order;
                            return Err(err);
                        }
                    }
                }
                _ => {
                    pos += 1;
                }
            }
        }

        // Drain remaining cursor entries from the upper-trie walk.
        cursor.drain_clean();
        self.buffers.cursor = cursor;

        if taken.is_empty() {
            order.clear();
            self.buffers.proof_order = order;
            return Ok(());
        }

        // Reveal taken subtries, in parallel if more than one.
        let num_threads = reth_concurrency::sync::rayon::current_num_threads();
        if taken.len() == 1 || num_threads <= 1 {
            for (idx, mut subtrie, range) in taken {
                let res = subtrie.reveal_nodes_indexed(nodes, &order[range]);
                self.restore_taken_subtrie(idx, subtrie);
                if let Err(err) = res {
                    order.clear();
                    self.buffers.proof_order = order;
                    return Err(err);
                }
            }
        } else {
            let mut work: Vec<(Index, Box<ArenaSparseSubtrie>, Vec<ProofTrieNode>)> =
                Vec::with_capacity(taken.len());
            for (idx, subtrie, range) in taken {
                let mut sub_nodes = Vec::with_capacity(range.len());
                for k in &order[range] {
                    sub_nodes
                        .push(mem::replace(&mut nodes[k.idx as usize], ProofTrieNode::empty()));
                }
                work.push((idx, subtrie, sub_nodes));
            }

            let parent_span = tracing::Span::current();
            let results: Vec<SparseTrieResult<()>> = work
                .par_iter_mut()
                .map(|(_, subtrie, sub_nodes)| {
                    let _guard = parent_span.enter();
                    subtrie.reveal_nodes(sub_nodes)
                })
                .collect();

            let mut first_err = None;
            for ((idx, subtrie, _), res) in work.into_iter().zip(results) {
                self.restore_taken_subtrie(idx, subtrie);
                if first_err.is_none() && res.is_err() {
                    first_err = Some(res);
                }
            }
            if let Some(err) = first_err {
                order.clear();
                self.buffers.proof_order = order;
                return err;
            }
        }

        order.clear();
        self.buffers.proof_order = order;

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_subtrie_structure();

        Ok(())
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all, ret)]
    fn root(&mut self, new_epoch: TrieNodeEpoch) -> B256 {
        self.update_subtrie_hashes(new_epoch);

        let rlp_node = Self::update_cached_rlp(
            &mut self.upper_arena,
            self.root,
            Nibbles::default(),
            &mut self.buffers,
            new_epoch,
        );

        rlp_node.as_hash().expect("root RlpNode must be a hash")
    }

    fn is_root_cached(&self) -> bool {
        matches!(
            node_state_ref(&self.upper_arena, self.root),
            Some(ArenaSparseNodeState::Cached { .. })
        )
    }

    fn root_epoch(&self) -> Option<TrieNodeEpoch> {
        match node_state_ref(&self.upper_arena, self.root)? {
            ArenaSparseNodeState::Revealed => Some(TrieNodeEpoch::UNMODIFIED),
            ArenaSparseNodeState::Cached { epoch, .. } => Some(*epoch),
            ArenaSparseNodeState::Dirty => None,
        }
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    fn update_subtrie_hashes(&mut self, new_epoch: TrieNodeEpoch) {
        trace!(target: TRACE_TARGET, "Updating subtrie hashes");

        // Only descend if the root is a branch or extension; otherwise there are no subtries.
        if branch_idx(&self.upper_arena, self.root).is_none() {
            return;
        }

        // Count total dirty leaves across all subtries to make one global parallelism decision.
        let mut total_dirty_leaves: u64 = 0;
        let num_threads = reth_concurrency::sync::rayon::current_num_threads();
        if num_threads <= 1 {
            // Serial fast path: hash all dirty subtries directly in place without taking or
            // restoring boxed subtries from the upper arena.
            let mut dirty_subtries: SmallVec<[&mut ArenaSparseSubtrie; 64]> = SmallVec::new();
            for node in self.upper_arena.nodes_slice_mut() {
                let ArenaSparseNode::Subtrie(s) = node else { continue };
                let root_cached = node_state_ref(&s.arena, s.root)
                    .is_some_and(|st| matches!(st, ArenaSparseNodeState::Cached { .. }));
                if s.num_dirty_leaves == 0 && root_cached {
                    if s.buffers
                        .updates
                        .as_ref()
                        .is_some_and(|u| !u.updated_nodes.is_empty() || !u.removed_nodes.is_empty())
                    {
                        Self::merge_subtrie_updates(
                            &mut self.buffers.updates,
                            &mut s.buffers.updates,
                        );
                    }
                    continue;
                }
                if self.buffers.updates.is_some() {
                    Self::merge_subtrie_updates(&mut self.buffers.updates, &mut s.buffers.updates);
                }
                dirty_subtries.push(s.as_mut());
            }
            if dirty_subtries.is_empty() {
                return;
            }
            let mut targets: SmallVec<[HashTarget<'_>; 64]> =
                SmallVec::with_capacity(dirty_subtries.len());
            for subtrie in &mut dirty_subtries {
                targets.push(HashTarget {
                    arena: &mut subtrie.arena,
                    root: subtrie.root,
                    base_path: subtrie.path,
                    updates: &mut subtrie.buffers.updates,
                    dirty_leaves: Some(subtrie.num_dirty_leaves),
                });
            }
            Self::hash_targets_batched(&mut targets, self.buffers.updates.as_mut(), new_epoch);
            drop(targets);
            for subtrie in dirty_subtries {
                subtrie.num_dirty_leaves = 0;
                #[cfg(all(debug_assertions, not(feature = "fuzz")))]
                subtrie.debug_assert_counters();
            }
            return;
        }

        let mut taken: SmallVec<[(Index, Box<ArenaSparseSubtrie>); 64]> = SmallVec::new();
        for (idx, node) in self.upper_arena.iter_mut() {
            let ArenaSparseNode::Subtrie(s) = node else { continue };
            let root_cached = node_state_ref(&s.arena, s.root)
                .is_some_and(|st| matches!(st, ArenaSparseNodeState::Cached { .. }));
            if s.num_dirty_leaves == 0 && root_cached {
                if s.buffers
                    .updates
                    .as_ref()
                    .is_some_and(|u| !u.updated_nodes.is_empty() || !u.removed_nodes.is_empty())
                {
                    Self::merge_subtrie_updates(&mut self.buffers.updates, &mut s.buffers.updates);
                }
                continue;
            }
            total_dirty_leaves += s.num_dirty_leaves;
            let ArenaSparseNode::Subtrie(subtrie) =
                mem::replace(node, ArenaSparseNode::TakenSubtrie)
            else {
                unreachable!()
            };
            taken.push((idx, subtrie));
        }

        if taken.is_empty() {
            return;
        }

        // Hash taken subtries in multi-subtrie SIMD batches, splitting across Rayon threads when
        // total dirty leaves meet the threshold and multiple worker threads are available.
        if taken.len() == 1 ||
            total_dirty_leaves < self.parallelism_thresholds.min_dirty_leaves ||
            num_threads <= 1
        {
            // Merge any pre-existing updates (e.g. from branch collapses during update_leaves),
            // then write new branch updates directly into `self.buffers.updates` to avoid
            // intermediate per-subtrie HashMap churn.
            if self.buffers.updates.is_some() {
                for (_, subtrie) in &mut taken {
                    Self::merge_subtrie_updates(
                        &mut self.buffers.updates,
                        &mut subtrie.buffers.updates,
                    );
                }
            }
            Self::update_subtries_cached_rlp_batch(
                &mut taken,
                self.buffers.updates.as_mut(),
                new_epoch,
            );
            for (idx, subtrie) in taken {
                self.restore_taken_subtrie(idx, subtrie);
            }
        } else {
            let chunk_size = taken.len().div_ceil(num_threads * 4).clamp(8, 32);
            let parent_span = tracing::Span::current();
            let chunks: Vec<&mut [(Index, Box<ArenaSparseSubtrie>)]> =
                taken.chunks_mut(chunk_size).collect();
            chunks.into_par_iter().for_each(|chunk| {
                let _guard = parent_span.enter();
                Self::update_subtries_cached_rlp_batch(chunk, None, new_epoch);
            });

            if let Some(dst_updates) = self.buffers.updates.as_mut() {
                let (mut add_updated, mut add_removed) = (0usize, 0usize);
                for (_, subtrie) in &taken {
                    if let Some(u) = subtrie.buffers.updates.as_ref() {
                        add_updated += u.updated_nodes.len();
                        add_removed += u.removed_nodes.len();
                    }
                }
                dst_updates.updated_nodes.reserve(add_updated);
                dst_updates.removed_nodes.reserve(add_removed);
            }
            for (idx, mut subtrie) in taken {
                Self::merge_subtrie_updates(
                    &mut self.buffers.updates,
                    &mut subtrie.buffers.updates,
                );
                self.restore_taken_subtrie(idx, subtrie);
            }
        }
    }

    fn get_leaf_value(&self, full_path: &Nibbles) -> Option<&Vec<u8>> {
        Self::get_leaf_value_in_arena(&self.upper_arena, self.root, full_path, 0)
    }

    fn find_leaf(
        &self,
        full_path: &Nibbles,
        expected_value: Option<&Vec<u8>>,
    ) -> Result<LeafLookup, LeafLookupError> {
        Self::find_leaf_in_arena(&self.upper_arena, self.root, full_path, 0, expected_value)
    }

    fn updates_ref(&self) -> Cow<'_, SparseTrieUpdates> {
        self.buffers
            .updates
            .as_ref()
            .map_or(Cow::Owned(SparseTrieUpdates::default()), Cow::Borrowed)
    }

    fn take_updates(&mut self) -> SparseTrieUpdates {
        match self.buffers.updates.take() {
            Some(updates) => {
                self.buffers.updates = Some(SparseTrieUpdates::with_capacity(
                    updates.updated_nodes.len(),
                    updates.removed_nodes.len(),
                ));
                updates
            }
            None => SparseTrieUpdates::default(),
        }
    }

    #[instrument(level = "trace", target = TRACE_TARGET, skip_all)]
    fn clear(&mut self) {
        self.upper_arena = NodeArena::new();
        self.root = self
            .upper_arena
            .insert(ArenaSparseNode::EmptyRoot { state: ArenaSparseNodeState::Revealed });
        self.buffers.clear();
    }

    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(prune_before = prune_before.get()),
    )]
    fn prune(&mut self, prune_before: TrieNodeEpoch) -> usize {
        assert!(self.root_epoch().is_some(), "prune cannot run on a dirty trie");

        if prune_before == TrieNodeEpoch::UNMODIFIED {
            return 0;
        }

        // Only branches and extensions can have pruneable children.
        let Some(root_branch_idx) = branch_idx(&self.upper_arena, self.root) else {
            return 0;
        };

        let threshold = self.parallelism_thresholds.min_leaves_for_prune;

        // Subtries taken for parallel pruning.
        let mut taken: SmallVec<[(Index, Box<ArenaSparseSubtrie>); 32]> = SmallVec::new();
        let mut stack: SmallVec<[Index; 32]> = SmallVec::new();
        stack.push(root_branch_idx);

        let mut pruned = 0usize;

        while let Some(b_idx) = stack.pop() {
            let mut children = match &self.upper_arena.nodes_slice()[b_idx.get()] {
                ArenaSparseNode::Branch(b) => b.children,
                other => panic!("upper prune stack entry must be Branch, got {other:?}"),
            };
            let mut modified = false;
            for child in children.as_mut_slice() {
                let Some(child_idx) = child.revealed_index() else {
                    continue;
                };

                enum Action {
                    Prune,
                    Descend(Index),
                    PruneSubtrieInline,
                    TakeSubtrie,
                    Keep,
                }

                let action = match &self.upper_arena.nodes_slice()[child_idx.get()] {
                    ArenaSparseNode::Subtrie(subtrie) => {
                        let root_epoch = node_state_ref(&subtrie.arena, subtrie.root)
                            .and_then(ArenaSparseNodeState::cached_epoch)
                            .expect("prune must run after hashing");
                        if root_epoch.should_prune(prune_before) {
                            Action::Prune
                        } else if subtrie.num_leaves >= threshold {
                            Action::TakeSubtrie
                        } else {
                            Action::PruneSubtrieInline
                        }
                    }
                    ArenaSparseNode::Leaf { state, .. } => {
                        let ArenaSparseNodeState::Cached { epoch, .. } = *state else {
                            panic!("prune must run after hashing");
                        };
                        if epoch.should_prune(prune_before) {
                            Action::Prune
                        } else {
                            Action::Keep
                        }
                    }
                    ArenaSparseNode::Branch(cb) => {
                        let ArenaSparseNodeState::Cached { epoch, .. } = cb.state else {
                            panic!("prune must run after hashing");
                        };
                        if epoch.should_prune(prune_before) {
                            Action::Prune
                        } else {
                            Action::Descend(child_idx)
                        }
                    }
                    ArenaSparseNode::Extension { child: ext_b, .. } => {
                        let ext_b = *ext_b;
                        let ArenaSparseNodeState::Cached { epoch, .. } =
                            self.upper_arena[ext_b].branch_ref().state
                        else {
                            panic!("prune must run after hashing");
                        };
                        if epoch.should_prune(prune_before) {
                            Action::Prune
                        } else {
                            Action::Descend(ext_b)
                        }
                    }
                    other => panic!("unexpected upper node in prune: {other:?}"),
                };

                match action {
                    Action::Prune => {
                        let (rlp_node, p_nodes) = self.free_pruned_upper_subtree(child_idx);
                        *child = self.upper_arena.insert_blinded(rlp_node);
                        modified = true;
                        pruned += p_nodes;
                    }
                    Action::Descend(next_b) => stack.push(next_b),
                    Action::PruneSubtrieInline => {
                        let ArenaSparseNode::Subtrie(subtrie) = &mut self.upper_arena[child_idx]
                        else {
                            unreachable!()
                        };
                        pruned += subtrie.prune(prune_before);
                    }
                    Action::TakeSubtrie => {
                        let ArenaSparseNode::Subtrie(subtrie) = mem::replace(
                            &mut self.upper_arena[child_idx],
                            ArenaSparseNode::TakenSubtrie,
                        ) else {
                            unreachable!()
                        };
                        taken.push((child_idx, subtrie));
                    }
                    Action::Keep => {}
                }
            }
            if modified {
                self.upper_arena[b_idx].branch_mut().children = children;
            }
        }

        if !taken.is_empty() {
            // Prune taken subtries, in parallel if more than one.
            if taken.len() == 1 || reth_concurrency::sync::rayon::current_num_threads() <= 1 {
                for (_, subtrie) in &mut taken {
                    pruned += subtrie.prune(prune_before);
                }
            } else {
                let parent_span = tracing::Span::current();
                pruned += taken
                    .par_iter_mut()
                    .map(|(_, subtrie)| {
                        let _guard = parent_span.enter();
                        let _span = tracing::trace_span!(
                            target: TRACE_TARGET,
                            "subtrie_prune",
                            subtrie = ?subtrie.path,
                        )
                        .entered();

                        subtrie.prune(prune_before)
                    })
                    .sum::<usize>();
            }

            // Restore taken subtries into the upper arena.
            for (child_idx, subtrie) in taken {
                self.restore_taken_subtrie(child_idx, subtrie);
            }
        }

        if pruned > 0 && self.upper_arena.should_compact() {
            compact_arena(&mut self.upper_arena, &mut self.root);
        }

        pruned
    }

    #[instrument(
        level = "trace",
        target = TRACE_TARGET,
        skip_all,
        fields(num_updates = updates.len()),
    )]
    fn update_leaves(
        &mut self,
        updates: &mut B256Map<LeafUpdate>,
        mut proof_required_fn: impl FnMut(B256, ProofV2TargetParent),
    ) -> SparseTrieResult<()> {
        if updates.is_empty() {
            return Ok(());
        }

        // Drain and sort updates lexicographically by nibbles path.
        // Big-endian `B256` byte order matches unpacked `Nibbles` lexicographic order.
        let mut sorted = mem::take(&mut self.buffers.sorted_updates);
        drain_and_sort_leaf_updates(updates, &mut sorted);

        let threshold = self.parallelism_thresholds.min_updates;
        let parallelize_distributed_updates = sorted.len() >= threshold.saturating_mul(4);

        let mut cursor = mem::take(&mut self.buffers.cursor);
        cursor.reset(&self.upper_arena, self.root, Nibbles::default());

        // Subtries taken for parallel processing: (arena_index, subtrie, update_range).
        let mut taken = SmallVec::<[_; 32]>::new();

        let mut update_idx = 0;
        while update_idx < sorted.len() {
            let key = sorted[update_idx].0;
            let full_path = Nibbles::unpack_array(&key.0);

            let find_result = cursor.seek(&mut self.upper_arena, &full_path);

            match find_result {
                // Blinded — request a proof regardless of update type.
                SeekResult::Blinded { logical_len, .. } => {
                    let logical_len = logical_len as usize;
                    let parent = ProofV2TargetParent::new(logical_len);
                    let prefix_nibbles = logical_len + 1;
                    loop {
                        let cur_key = sorted[update_idx].0;
                        #[cfg(all(feature = "fuzz", reth_sparse_trie_coverage))]
                        {
                            let cur_full = Nibbles::unpack_array(&cur_key.0);
                            observe_proof_target(
                                &self.upper_arena,
                                cursor.head().map(|entry| (entry.index, logical_len)),
                                &cur_full,
                                &taken,
                            );
                        }
                        proof_required_fn(cur_key, parent);
                        let update = mem::replace(&mut sorted[update_idx].1, LeafUpdate::Touched);
                        updates.insert(cur_key, update);
                        update_idx += 1;
                        if update_idx >= sorted.len() ||
                            !b256_shares_nibble_prefix(
                                &key,
                                &sorted[update_idx].0,
                                prefix_nibbles,
                            )
                        {
                            break;
                        }
                    }
                    continue;
                }
                // Subtrie — forward all consecutive updates under this subtrie's prefix.
                SeekResult::RevealedSubtrie => {
                    let child_idx = cursor.head().expect("cursor is non-empty").index;
                    let subtrie_root_path = cursor.head_path();
                    debug_assert_eq!(subtrie_root_path.len(), UPPER_TRIE_MAX_DEPTH);
                    let prefix_byte = key.0[0];

                    let subtrie_start = update_idx;
                    while update_idx < sorted.len() && sorted[update_idx].0 .0[0] == prefix_byte {
                        update_idx += 1;
                    }

                    let subtrie_updates = &mut sorted[subtrie_start..update_idx];

                    // Edge-case: if all updates are removals that could empty the
                    // subtrie and collapse the parent onto a blinded sibling, request
                    // a proof for the sibling and skip the subtrie's updates.
                    if let Some(proof) = Self::check_subtrie_collapse_needs_proof(
                        &self.upper_arena,
                        &cursor,
                        subtrie_updates,
                    ) {
                        trace!(target: TRACE_TARGET, proof_key = ?proof.key, proof_parent = ?proof.parent, "Subtrie collapse would need blinded sibling, requesting proof");
                        proof_required_fn(proof.key, proof.parent);
                        for (key, update) in subtrie_updates.iter_mut() {
                            updates.insert(*key, mem::replace(update, LeafUpdate::Touched));
                        }
                        // Pop the subtrie entry before continuing.
                        continue;
                    }

                    let num_subtrie_updates = update_idx - subtrie_start;

                    // If all updates are removals and could empty the subtrie,
                    // force inline processing so the upper-arena collapse logic
                    // can detect blinded siblings and request proofs.
                    let subtrie_num_leaves = match &self.upper_arena[child_idx] {
                        ArenaSparseNode::Subtrie(s) => s.num_leaves,
                        _ => 0,
                    };
                    let might_empty_subtrie = (num_subtrie_updates as u64) >= subtrie_num_leaves &&
                        subtrie_updates
                            .iter()
                            .filter(|(_, u)| u.is_changed())
                            .all(|(_, u)| matches!(u, LeafUpdate::Changed(v) if v.is_empty()));

                    if (num_subtrie_updates >= threshold || parallelize_distributed_updates) &&
                        !might_empty_subtrie
                    {
                        // Take subtrie for parallel update.
                        trace!(target: TRACE_TARGET, ?subtrie_root_path, num_subtrie_updates, "Taking subtrie for parallel update");
                        let ArenaSparseNode::Subtrie(subtrie) = mem::replace(
                            &mut self.upper_arena[child_idx],
                            ArenaSparseNode::TakenSubtrie,
                        ) else {
                            unreachable!()
                        };
                        taken.push((child_idx, subtrie, subtrie_start..update_idx));
                    } else {
                        // Update inline.
                        trace!(target: TRACE_TARGET, ?subtrie_root_path, num_subtrie_updates, "Updating subtrie inline");
                        let ArenaSparseNode::Subtrie(subtrie) = &mut self.upper_arena[child_idx]
                        else {
                            unreachable!()
                        };

                        subtrie.update_leaves(subtrie_updates);
                        let subtrie_dirty = matches!(
                            node_state_ref(&subtrie.arena, subtrie.root),
                            Some(ArenaSparseNodeState::Dirty)
                        );

                        for (target_idx, proof) in subtrie.required_proofs.drain(..) {
                            proof_required_fn(proof.key, proof.parent);
                            let (key, ref mut update) = subtrie_updates[target_idx];
                            updates.insert(key, mem::replace(update, LeafUpdate::Touched));
                        }
                        if subtrie_dirty {
                            cursor.mark_head_dirty();
                        }

                        // Check if the subtrie's root became empty after updates.
                        self.maybe_unwrap_subtrie(&mut cursor);
                    }

                    // Don't increment update_idx — already advanced past subtrie updates.
                    continue;
                }
                // EmptyRoot, leaf, diverged branch, or empty child slot — upsert directly.
                find_result @ (SeekResult::EmptyRoot |
                SeekResult::RevealedLeaf |
                SeekResult::Diverged |
                SeekResult::NoChild { .. }) => match &mut sorted[update_idx].1 {
                    LeafUpdate::Changed(v) if !v.is_empty() => {
                        let (result, _deltas) = Self::upsert_leaf(
                            &mut self.upper_arena,
                            &mut cursor,
                            &mut self.root,
                            &full_path,
                            v,
                            find_result,
                        );
                        match result {
                            UpsertLeafResult::NewChild => {
                                if Self::should_be_subtrie(cursor.head_path_len()) {
                                    // The new child itself sits at the subtrie
                                    // boundary — wrap it directly.
                                    let head_idx =
                                        cursor.head().expect("cursor is non-empty").index;
                                    self.maybe_wrap_in_subtrie(head_idx, &cursor.head_path());
                                } else {
                                    // The new child is above the boundary (e.g. a
                                    // split at depth 1 creates children at depth 2).
                                    // Wrap any of its children that land there.
                                    self.maybe_wrap_branch_children(&cursor);
                                }
                            }
                            UpsertLeafResult::NewLeaf => {
                                // A root-level split may create children at the
                                // subtrie boundary depth. Wrap them.
                                self.maybe_wrap_branch_children(&cursor);
                            }
                            UpsertLeafResult::Updated => {}
                        }
                    }
                    LeafUpdate::Changed(_) => {
                        let (result, _deltas) = Self::remove_leaf(
                            &mut self.upper_arena,
                            &mut cursor,
                            &mut self.root,
                            key,
                            &full_path,
                            find_result,
                            &mut self.buffers.updates,
                        );
                        match result {
                            RemoveLeafResult::NeedsProof { key, proof_key, parent } => {
                                proof_required_fn(proof_key, parent);
                                let update =
                                    mem::replace(&mut sorted[update_idx].1, LeafUpdate::Touched);
                                updates.insert(key, update);
                            }
                            RemoveLeafResult::Removed => {
                                // remove_leaf may have called collapse_branch, which
                                // can leave structural invariants violated:
                                // 1. A branch with 0-1 children that needs further collapse or
                                //    removal.
                                // 2. A Subtrie at a depth shallower than UPPER_TRIE_MAX_DEPTH that
                                //    needs unwrapping.
                                // 3. A non-Subtrie node at UPPER_TRIE_MAX_DEPTH that needs
                                //    wrapping.
                                self.maybe_collapse_or_remove_branch(&mut cursor);
                                let head_idx = cursor
                                    .head()
                                    .expect("cursor always has root after collapse")
                                    .index;
                                self.maybe_wrap_in_subtrie(head_idx, &cursor.head_path());
                            }
                            RemoveLeafResult::NotFound => {}
                        }
                    }
                    LeafUpdate::Touched => {}
                },
            }

            update_idx += 1;
        }

        // Drain remaining cursor entries from the upper-trie walk.
        cursor.drain(&mut self.upper_arena);
        self.buffers.cursor = cursor;

        if taken.is_empty() {
            sorted.clear();
            self.buffers.sorted_updates = sorted;
            #[cfg(all(debug_assertions, not(feature = "fuzz")))]
            self.debug_assert_subtrie_structure();

            return Ok(());
        }

        // Apply updates to taken subtries, in parallel if more than one.
        let mut taken_paths: Vec<Nibbles> = Vec::with_capacity(taken.len());
        let num_threads = reth_concurrency::sync::rayon::current_num_threads();
        if taken.len() == 1 || num_threads <= 1 {
            for (child_idx, mut subtrie, range) in taken {
                let subtrie_updates = &mut sorted[range];
                subtrie.update_leaves(subtrie_updates);
                taken_paths.push(subtrie.path);
                for (target_idx, proof) in subtrie.required_proofs.drain(..) {
                    proof_required_fn(proof.key, proof.parent);
                    let (key, ref mut update) = subtrie_updates[target_idx];
                    updates.insert(key, mem::replace(update, LeafUpdate::Touched));
                }
                self.restore_taken_subtrie(child_idx, subtrie);
            }
        } else {
            let mut rest = sorted.as_mut_slice();
            let mut base = 0usize;
            let mut work = Vec::with_capacity(taken.len());
            for (child_idx, subtrie, range) in taken {
                let (_, after_skip) = rest.split_at_mut(range.start - base);
                let (sub_slice, tail) = after_skip.split_at_mut(range.len());
                rest = tail;
                base = range.end;
                work.push((child_idx, subtrie, sub_slice));
            }

            let parent_span = tracing::Span::current();
            work.par_iter_mut().for_each(|(_, subtrie, sub_slice)| {
                let _guard = parent_span.enter();
                subtrie.update_leaves(sub_slice);
            });

            for (child_idx, mut subtrie, sub_slice) in work {
                taken_paths.push(subtrie.path);
                for (target_idx, proof) in subtrie.required_proofs.drain(..) {
                    proof_required_fn(proof.key, proof.parent);
                    let (key, ref mut update) = sub_slice[target_idx];
                    updates.insert(key, mem::replace(update, LeafUpdate::Touched));
                }
                // Restore the subtrie into the upper arena.
                self.restore_taken_subtrie(child_idx, subtrie);
            }
        }

        // Navigate to each taken subtrie via seek to propagate dirty state
        // through intermediate branches. Taken subtries are guaranteed not to
        // become EmptyRoot (the would-empty-subtrie check above forces those
        // inline), so we only need to handle sibling collapses that may have
        // occurred during inline processing while this subtrie was taken.
        {
            let mut cursor = mem::take(&mut self.buffers.cursor);
            cursor.reset(&self.upper_arena, self.root, Nibbles::default());

            for path in &taken_paths {
                let find_result = cursor.seek(&mut self.upper_arena, path);
                match find_result {
                    SeekResult::RevealedSubtrie => {
                        debug_assert!(
                            {
                                let head_idx = cursor.head().expect("cursor is non-empty").index;
                                !matches!(
                                    &self.upper_arena[head_idx],
                                    ArenaSparseNode::Subtrie(s) if matches!(s.arena[s.root], ArenaSparseNode::EmptyRoot { .. })
                                )
                            },
                            "taken subtrie became EmptyRoot — should have been forced inline"
                        );

                        cursor.pop_checking_dirty(&mut self.upper_arena);

                        // The parent branch (now at cursor top) may have had a sibling
                        // removed during inline processing while this subtrie was taken.
                        // Handle any necessary collapse or removal.
                        self.maybe_collapse_or_remove_branch(&mut cursor);
                    }
                    _ => {
                        // Subtrie was already unwrapped by a prior collapse; dirty state
                        // was propagated during that collapse. Nothing to do.
                    }
                }
            }

            cursor.drain(&mut self.upper_arena);
            self.buffers.cursor = cursor;
        }

        sorted.clear();
        self.buffers.sorted_updates = sorted;

        #[cfg(all(debug_assertions, not(feature = "fuzz")))]
        self.debug_assert_subtrie_structure();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ArenaParallelSparseTrie, ArenaParallelismThresholds, LeafUpdate, SparseTrie, TrieNodeEpoch,
    };
    use alloy_primitives::{map::B256Map, B256, U256};
    use rand::{seq::SliceRandom, Rng, SeedableRng};
    use reth_trie::test_utils::TrieTestHarness;
    use reth_trie_common::{ProofV2Target, RlpNode};
    use std::collections::BTreeMap;
    use tracing::{info, trace};

    const fn epoch(value: u64) -> TrieNodeEpoch {
        TrieNodeEpoch::new(value)
    }

    /// Pruning an expired child frees its whole subtree (extension, branch, leaf and blinded
    /// grandchildren) in place, blinds the parent's slot with the child's cached RLP without
    /// dirtying the parent, and hands the freed slots out again before the arena grows.
    #[test]
    fn subtrie_prune_blinds_expired_children_and_recycles_slots() {
        use reth_trie_common::Nibbles;

        let cached = |byte: u8, at: u64| ArenaSparseNodeState::Cached {
            rlp_node: RlpNode::word_rlp(&B256::repeat_byte(byte)),
            epoch: epoch(at),
        };
        let leaf = |state| ArenaSparseNode::Leaf {
            state,
            key: Nibbles::from_nibbles([0x3; 61]),
            value: vec![1],
        };

        let mut subtrie = ArenaSparseSubtrie::new(false);
        subtrie.path = Nibbles::from_nibbles([0x1, 0x2]);
        let arena = &mut subtrie.arena;
        // An expired extension -> branch -> (leaf, blinded) subtree, and a recent leaf.
        let old_leaf = arena.insert(leaf(cached(1, 0)));
        let old_blinded = arena.insert_blinded(RlpNode::word_rlp(&B256::repeat_byte(2)));
        let old_branch = arena.insert(ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state: cached(3, 0),
            children: [BranchChild::revealed(old_leaf), old_blinded].into_iter().collect(),
            state_mask: alloy_trie::TrieMask::new(0b11),
            branch_masks: Default::default(),
        }));
        let old_ext = arena.insert(ArenaSparseNode::Extension {
            key: Nibbles::from_nibbles([0x4]),
            child: old_branch,
        });
        let recent_leaf = arena.insert(leaf(cached(5, 1)));
        let root_state = cached(6, 1);
        arena[subtrie.root] = ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state: root_state.clone(),
            children: [BranchChild::revealed(old_ext), BranchChild::revealed(recent_leaf)]
                .into_iter()
                .collect(),
            state_mask: alloy_trie::TrieMask::new(0b11),
            branch_masks: Default::default(),
        });
        subtrie.num_leaves = 2;

        assert_eq!(subtrie.prune(epoch(1)), 3);
        assert_eq!(subtrie.num_leaves, 1);

        let root = subtrie.arena[subtrie.root].branch_ref();
        assert_eq!(root.state, root_state, "pruning must not dirty the parent");
        assert_eq!(
            subtrie.arena.blinded(root.children[0]),
            &RlpNode::word_rlp(&B256::repeat_byte(3)),
            "the pruned child is replaced by its cached RLP",
        );
        assert_eq!(root.children[1].revealed_index(), Some(recent_leaf));
        for idx in [old_ext, old_branch, old_leaf] {
            assert!(!subtrie.arena.contains_key(idx));
        }

        // The freed slots are reused before the node vector grows.
        let slots = subtrie.arena.nodes_slice().len();
        let mut reused: Vec<_> =
            (0..3).map(|_| subtrie.arena.insert(leaf(ArenaSparseNodeState::Dirty)).get()).collect();
        reused.sort_unstable();
        let mut freed = vec![old_ext.get(), old_branch.get(), old_leaf.get()];
        freed.sort_unstable();
        assert_eq!(reused, freed);
        assert_eq!(subtrie.arena.nodes_slice().len(), slots);
    }

    /// Builds a trie whose branch at `0x0` has a blinded child at `0x00` with an embedded
    /// (shorter than 33 bytes) RLP that the proof's hash mask nevertheless marks as hashed, plus a
    /// revealed leaf at `0x01`. Returns the trie, the leaf's key and the hash of the root's other
    /// child.
    fn trie_with_hash_masked_embedded_child(
        retain_updates: bool,
    ) -> (ArenaParallelSparseTrie, B256, B256) {
        use alloy_trie::{
            nodes::{BranchNode, LeafNode},
            TrieMask,
        };
        use reth_trie_common::{BranchNodeMasks, Nibbles, ProofTrieNode, TrieNode};

        let mut leaf_key = B256::ZERO;
        leaf_key.0[0] = 0x01;
        leaf_key.0[31] = 0x5a;
        let leaf_path = Nibbles::unpack(leaf_key);
        let leaf_value = alloy_rlp::encode_fixed_size(&U256::from(1)).to_vec();
        let leaf = LeafNode::new(leaf_path.slice(2..), leaf_value);
        let leaf_rlp = leaf.as_ref().rlp(&mut Vec::new());
        let embedded = RlpNode::from_raw(&[0xc2, 0x80, 0x80]).unwrap();
        let other_root_child = B256::repeat_byte(0x22);

        let mut root_nodes = [ProofTrieNode {
            path: Nibbles::default(),
            node: TrieNode::Branch(BranchNode::new(
                vec![
                    RlpNode::word_rlp(&B256::repeat_byte(0x11)),
                    RlpNode::word_rlp(&other_root_child),
                ],
                TrieMask::new(0b11),
            )),
            masks: None,
        }];
        let mut trie = ArenaParallelSparseTrie::default();
        trie.set_root(&mut root_nodes, retain_updates).unwrap();

        let mut proof = vec![
            ProofTrieNode {
                path: Nibbles::from_nibbles([0x0]),
                node: TrieNode::Branch(BranchNode::new(
                    vec![embedded, leaf_rlp],
                    TrieMask::new(0b11),
                )),
                masks: Some(BranchNodeMasks {
                    hash_mask: TrieMask::new(0b01),
                    tree_mask: TrieMask::new(0),
                }),
            },
            ProofTrieNode {
                path: Nibbles::from_nibbles([0x0, 0x1]),
                node: TrieNode::Leaf(leaf),
                masks: None,
            },
        ];
        trie.reveal_nodes(&mut proof).unwrap();
        (trie, leaf_key, other_root_child)
    }

    /// A proof can give a blinded child with an embedded RLP a hash-mask bit. Recording the
    /// branch's update must then fail the same way as reading that child's hash does, rather than
    /// copying 32 bytes out of the shorter RLP.
    #[reth_concurrency::test]
    #[should_panic(expected = "blinded child must be a hash")]
    fn hash_masked_embedded_blinded_child_fails_update_record() {
        let (mut trie, leaf_key, _) = trie_with_hash_masked_embedded_child(true);
        let mut updates: B256Map<LeafUpdate> = B256Map::default();
        updates.insert(
            leaf_key,
            LeafUpdate::Changed(alloy_rlp::encode_fixed_size(&U256::from(2)).to_vec()),
        );
        trie.update_leaves(&mut updates, |_, _| panic!("no proof is needed")).unwrap();
        trie.root(epoch(1));
    }

    /// Without recording updates the branch's hashes are never read, so the embedded child is
    /// encoded inline like any other.
    #[reth_concurrency::test]
    fn hash_masked_embedded_blinded_child_hashes_without_update_record() {
        use alloy_trie::{
            nodes::{BranchNode, LeafNode},
            TrieMask,
        };
        use reth_trie_common::Nibbles;

        let (mut trie, leaf_key, other_root_child) = trie_with_hash_masked_embedded_child(false);
        let new_value = alloy_rlp::encode_fixed_size(&U256::from(2)).to_vec();
        let mut updates: B256Map<LeafUpdate> = B256Map::default();
        updates.insert(leaf_key, LeafUpdate::Changed(new_value.clone()));
        trie.update_leaves(&mut updates, |_, _| panic!("no proof is needed")).unwrap();
        let root = trie.root(epoch(1));

        let leaf_rlp = LeafNode::new(Nibbles::unpack(leaf_key).slice(2..), new_value)
            .as_ref()
            .rlp(&mut Vec::new());
        let embedded = RlpNode::from_raw(&[0xc2, 0x80, 0x80]).unwrap();
        let branch_rlp = BranchNode::new(vec![embedded, leaf_rlp], TrieMask::new(0b11))
            .as_ref()
            .rlp(&mut Vec::new());
        let root_rlp = BranchNode::new(
            vec![branch_rlp, RlpNode::word_rlp(&other_root_child)],
            TrieMask::new(0b11),
        )
        .as_ref()
        .rlp(&mut Vec::new());
        assert_eq!(root, root_rlp.as_hash().unwrap());
    }

    /// A dirty leaf below a branch that was never marked dirty must fail hashing instead of
    /// leaving the branch's stale hash in place.
    #[reth_concurrency::test]
    #[should_panic(expected = "1 dirty leaves tracked but 0 reachable through dirty branches")]
    fn hashing_rejects_dirty_leaf_below_clean_branch() {
        let mut subtrie = ArenaSparseSubtrie::new(false);
        subtrie.path = reth_trie_common::Nibbles::from_nibbles([0x1, 0x2]);
        let cached = |byte| ArenaSparseNodeState::Cached {
            rlp_node: RlpNode::word_rlp(&B256::repeat_byte(byte)),
            epoch: epoch(0),
        };
        let leaf = |state| ArenaSparseNode::Leaf {
            state,
            key: reth_trie_common::Nibbles::from_nibbles([0x3; 61]),
            value: vec![1],
        };
        let dirty = subtrie.arena.insert(leaf(ArenaSparseNodeState::Dirty));
        let clean = subtrie.arena.insert(leaf(cached(2)));
        subtrie.arena[subtrie.root] = ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state: cached(3),
            children: [BranchChild::revealed(dirty), BranchChild::revealed(clean)]
                .into_iter()
                .collect(),
            state_mask: alloy_trie::TrieMask::new(0b11),
            branch_masks: Default::default(),
        });
        subtrie.num_leaves = 2;
        subtrie.num_dirty_leaves = 1;

        ArenaParallelSparseTrie::update_subtries_cached_rlp_batch(
            &mut [(Index::new(0), subtrie)],
            None,
            epoch(1),
        );
    }

    /// Test harness for proptest-based arena sparse trie testing.
    ///
    /// Wraps [`TrieTestHarness`] and adds `ArenaParallelSparseTrie`-specific helpers for
    /// the reveal-update loop and asserting that sparse trie updates match `StorageRoot`.
    struct ArenaTrieTestHarness {
        /// The inner general-purpose harness.
        inner: TrieTestHarness,
    }

    impl std::ops::Deref for ArenaTrieTestHarness {
        type Target = TrieTestHarness;
        fn deref(&self) -> &Self::Target {
            &self.inner
        }
    }

    impl std::ops::DerefMut for ArenaTrieTestHarness {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.inner
        }
    }

    impl ArenaTrieTestHarness {
        /// Creates a new test harness from a map of hashed storage slots to values.
        fn new(storage: BTreeMap<B256, U256>) -> Self {
            Self { inner: TrieTestHarness::new(storage) }
        }

        /// Computes the new storage root and trie updates after applying the given changes
        /// using both `StorageRoot` and the provided `ArenaParallelSparseTrie`, then asserts
        /// they match.
        fn assert_changes(
            &self,
            apst: &mut ArenaParallelSparseTrie,
            changes: BTreeMap<B256, U256>,
        ) {
            // Compute expected root and trie updates via StorageRoot.
            let (expected_root, mut expected_trie_updates) = if changes.is_empty() {
                (self.original_root(), Default::default())
            } else {
                self.get_root_with_updates(&changes)
            };

            self.minimize_trie_updates(&mut expected_trie_updates);

            // Build leaf updates for the APST: non-zero values are upserts (RLP-encoded),
            // zero values are deletions (empty vec).
            let mut leaf_updates: B256Map<LeafUpdate> = changes
                .iter()
                .map(|(&slot, &value)| {
                    let rlp_value = if value.is_zero() {
                        Vec::new()
                    } else {
                        alloy_rlp::encode_fixed_size(&value).to_vec()
                    };
                    (slot, LeafUpdate::Changed(rlp_value))
                })
                .collect();

            // Reveal-update loop: call update_leaves, collect required proofs, fetch them,
            // reveal, and repeat until no more proofs are needed.
            loop {
                let mut targets: Vec<ProofV2Target> = Vec::new();
                apst.update_leaves(&mut leaf_updates, |key, parent| {
                    targets.push(ProofV2Target::new(key).with_parent(parent));
                })
                .expect("update_leaves should succeed");

                if targets.is_empty() {
                    break;
                }

                let (mut proof_nodes, _) = self.proof_v2(&mut targets);
                apst.reveal_nodes(&mut proof_nodes).expect("reveal_nodes should succeed");
            }

            // Compute root and take updates from the APST.
            let actual_root = apst.root(epoch(0));
            let mut actual_updates = apst.take_updates();

            // Minimize sparse updates inline (can't use TrieTestHarness::minimize_sparse_updates
            // due to the crate's SparseTrieUpdates being a different type than reth-trie's copy).
            actual_updates.updated_nodes.retain(|path, node| {
                self.storage_trie_updates().storage_nodes.get(path) != Some(node)
            });
            actual_updates
                .removed_nodes
                .retain(|path| self.storage_trie_updates().storage_nodes.contains_key(path));

            let mut expected_updated_nodes =
                expected_trie_updates.storage_nodes.into_iter().collect::<Vec<_>>();
            let mut actual_updated_nodes =
                actual_updates.updated_nodes.into_iter().collect::<Vec<_>>();
            expected_updated_nodes.sort();
            actual_updated_nodes.sort();
            pretty_assertions::assert_eq!(
                expected_updated_nodes,
                actual_updated_nodes,
                "updated nodes mismatch"
            );

            let mut expected_removed_nodes =
                expected_trie_updates.removed_nodes.into_iter().collect::<Vec<_>>();
            let mut actual_removed_nodes =
                actual_updates.removed_nodes.into_iter().collect::<Vec<_>>();
            expected_removed_nodes.sort();
            actual_removed_nodes.sort();
            pretty_assertions::assert_eq!(
                expected_removed_nodes,
                actual_removed_nodes,
                "removed nodes mismatch"
            );
            assert_eq!(expected_root, actual_root, "storage root mismatch");
        }
    }

    use proptest::prelude::*;
    use proptest_arbitrary_interop::arb;

    /// Builds a changeset by mixing `new_keys` (fresh insertions) with a fraction of
    /// existing keys from `base` (updates/deletions).
    ///
    /// `overlap_pct` controls how many existing keys are included, and `delete_pct`
    /// controls how many of those become deletions (zero values). The remaining
    /// overlap keys get random non-zero values.
    fn build_changeset(
        base: &BTreeMap<B256, U256>,
        new_keys: BTreeMap<B256, U256>,
        overlap_pct: f64,
        delete_pct: f64,
        rng: &mut rand::rngs::StdRng,
    ) -> BTreeMap<B256, U256> {
        let num_overlap = (base.len() as f64 * overlap_pct) as usize;
        let num_delete = (num_overlap as f64 * delete_pct) as usize;

        let mut all_keys: Vec<B256> = base.keys().copied().collect();
        all_keys.shuffle(rng);
        let overlap_keys = &all_keys[..num_overlap];

        let mut changeset = new_keys;
        for (i, &key) in overlap_keys.iter().enumerate() {
            let value =
                if i < num_delete { U256::ZERO } else { U256::from(rng.random::<u64>() | 1) };
            changeset.entry(key).or_insert(value);
        }
        changeset
    }

    /// Builds a dirty branch (optionally below an extension) as a subtrie root, with 2 to 16
    /// children of random kinds, hashes it with the batched encoder and checks the RLP, hash,
    /// epoch, masks and update record against alloy's `BranchNodeRef`/`ExtensionNodeRef`
    /// encoding and the reference mask rules: revealed children report a hash bit when they are
    /// a branch with a hashed RLP and a tree bit when their branch has masks, blinded children
    /// keep the bits the proof gave them.
    fn check_branch_encoder(seed: u64) {
        use alloy_trie::{
            nodes::{BranchNodeRef, ExtensionNodeRef},
            BranchNodeCompact, TrieMask,
        };
        use rand::rngs::StdRng;
        use reth_trie_common::{BranchNodeMasks, Nibbles};

        fn random_rlp(rng: &mut StdRng, hashed: bool) -> RlpNode {
            if hashed {
                RlpNode::word_rlp(&B256::from(rng.random::<[u8; 32]>()))
            } else {
                let len = rng.random_range(1..32);
                let bytes: Vec<u8> = (0..len).map(|_| rng.random()).collect();
                RlpNode::from_raw(&bytes).unwrap()
            }
        }

        let mut rng = StdRng::seed_from_u64(seed);
        let record = rng.random_bool(0.5);
        let new_epoch = epoch(5);

        let count = rng.random_range(2..=16);
        let mut nibbles: Vec<u8> = (0..16).collect();
        nibbles.shuffle(&mut rng);
        nibbles.truncate(count);
        nibbles.sort_unstable();

        let mut subtrie = ArenaSparseSubtrie::new(record);
        subtrie.path = Nibbles::from_nibbles([0x7, 0xa]);

        let mut state_mask = 0u16;
        let mut prev_hash = 0u16;
        let mut prev_tree = 0u16;
        let mut children = Vec::new();
        let mut stack = Vec::new();
        let mut expected_hash = 0u16;
        let mut expected_tree = 0u16;
        let mut expected_hashes = Vec::new();
        let mut expected_epoch = new_epoch;
        let mut leaves = 0;
        for &nibble in &nibbles {
            let bit = 1u16 << nibble;
            state_mask |= bit;
            let kind = rng.random_range(0..6);
            let (child, rlp, hash_bit, tree_bit) = match kind {
                // Blinded child, hashed or embedded. A proof only marks hashed children.
                0 | 1 => {
                    let hashed = kind == 0;
                    let rlp = random_rlp(&mut rng, hashed);
                    let hash_bit = hashed && rng.random_bool(0.5);
                    let tree_bit = rng.random_bool(0.5);
                    if hash_bit {
                        prev_hash |= bit;
                    }
                    if tree_bit {
                        prev_tree |= bit;
                    }
                    (subtrie.arena.insert_blinded(rlp.clone()), rlp, hash_bit, tree_bit)
                }
                // Cached leaf, hashed or embedded: never sets a mask bit.
                2 => {
                    let hashed = rng.random_bool(0.5);
                    let rlp = random_rlp(&mut rng, hashed);
                    let at = epoch(rng.random_range(0..10));
                    expected_epoch = expected_epoch.max(at);
                    leaves += 1;
                    let idx = subtrie.arena.insert(ArenaSparseNode::Leaf {
                        state: ArenaSparseNodeState::Cached { rlp_node: rlp.clone(), epoch: at },
                        key: Nibbles::from_nibbles([0x1; 3]),
                        value: vec![1],
                    });
                    (BranchChild::revealed(idx), rlp, false, false)
                }
                // Cached branch (hashed or embedded), or a cached branch below an extension.
                _ => {
                    let rlp = random_rlp(&mut rng, kind != 4);
                    let at = epoch(rng.random_range(0..10));
                    expected_epoch = expected_epoch.max(at);
                    let masks = if rng.random_bool(0.5) {
                        BranchNodeMasks {
                            hash_mask: TrieMask::new(rng.random::<u16>() | 1),
                            tree_mask: TrieMask::new(rng.random()),
                        }
                    } else {
                        BranchNodeMasks::default()
                    };
                    let grandchildren = [
                        subtrie.arena.insert_blinded(random_rlp(&mut rng, true)),
                        subtrie.arena.insert_blinded(random_rlp(&mut rng, true)),
                    ];
                    let branch =
                        subtrie.arena.insert(ArenaSparseNode::Branch(ArenaSparseNodeBranch {
                            state: ArenaSparseNodeState::Cached {
                                rlp_node: rlp.clone(),
                                epoch: at,
                            },
                            children: grandchildren.into_iter().collect(),
                            state_mask: TrieMask::new(0b11),
                            branch_masks: masks,
                        }));
                    if kind == 5 {
                        let ext = subtrie.arena.insert(ArenaSparseNode::Extension {
                            key: Nibbles::from_nibbles([0x2, 0x3]),
                            child: branch,
                        });
                        (BranchChild::revealed(ext), rlp, false, !masks.is_empty())
                    } else {
                        (
                            BranchChild::revealed(branch),
                            rlp.clone(),
                            rlp.is_hash(),
                            !masks.is_empty(),
                        )
                    }
                }
            };
            // Mask bits the proof gave revealed children are ignored.
            if child.revealed_index().is_some() && rng.random_bool(0.3) {
                prev_hash |= bit;
            }
            children.push(child);
            if hash_bit {
                expected_hash |= bit;
                expected_hashes.push(rlp.as_hash().unwrap());
            }
            if tree_bit {
                expected_tree |= bit;
            }
            stack.push(rlp);
        }

        let prev_masks = BranchNodeMasks {
            hash_mask: TrieMask::new(prev_hash),
            tree_mask: TrieMask::new(prev_tree),
        };
        let branch = ArenaSparseNode::Branch(ArenaSparseNodeBranch {
            state: ArenaSparseNodeState::Dirty,
            children: children.into_iter().collect(),
            state_mask: TrieMask::new(state_mask),
            branch_masks: prev_masks,
        });
        let ext_key = Nibbles::from_nibbles(vec![0x4; rng.random_range(0..3)]);
        let branch_idx = if ext_key.is_empty() {
            subtrie.arena[subtrie.root] = branch;
            subtrie.root
        } else {
            let branch_idx = subtrie.arena.insert(branch);
            subtrie.arena[subtrie.root] =
                ArenaSparseNode::Extension { key: ext_key, child: branch_idx };
            branch_idx
        };
        subtrie.num_leaves = leaves;
        let mut logical_path = subtrie.path;
        logical_path.extend(&ext_key);

        let mut batch = [(Index::new(0), subtrie)];
        ArenaParallelSparseTrie::update_subtries_cached_rlp_batch(&mut batch, None, new_epoch);
        let subtrie = &batch[0].1;

        let branch_rlp = BranchNodeRef::new(&stack, TrieMask::new(state_mask)).rlp(&mut Vec::new());
        let expected_rlp = if ext_key.is_empty() {
            branch_rlp
        } else {
            ExtensionNodeRef::new(&ext_key, branch_rlp.as_slice()).rlp(&mut Vec::new())
        };
        let branch = subtrie.arena[branch_idx].branch_ref();
        assert_eq!(
            branch.state,
            ArenaSparseNodeState::Cached { rlp_node: expected_rlp, epoch: expected_epoch },
            "seed {seed}",
        );
        let expected_masks = BranchNodeMasks {
            hash_mask: TrieMask::new(expected_hash),
            tree_mask: TrieMask::new(expected_tree),
        };
        assert_eq!(branch.branch_masks, expected_masks, "seed {seed}");

        let Some(updates) = subtrie.buffers.updates.as_ref() else {
            assert!(!record, "seed {seed}");
            return;
        };
        if !expected_masks.is_empty() {
            let compact = BranchNodeCompact::new(
                TrieMask::new(state_mask),
                expected_masks.tree_mask,
                expected_masks.hash_mask,
                expected_hashes,
                None,
            );
            assert_eq!(updates.updated_nodes.get(&logical_path), Some(&compact), "seed {seed}");
            assert_eq!(updates.updated_nodes.len(), 1, "seed {seed}");
            assert!(updates.removed_nodes.is_empty(), "seed {seed}");
        } else if !prev_masks.is_empty() {
            assert!(updates.updated_nodes.is_empty(), "seed {seed}");
            assert!(updates.removed_nodes.contains(&logical_path), "seed {seed}");
        } else {
            assert!(updates.updated_nodes.is_empty() && updates.removed_nodes.is_empty());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2000))]
        #[test]
        fn branch_encoder_matches_reference(seed in any::<u64>()) {
            check_branch_encoder(seed);
        }
    }

    /// Returns `(live, total)` node slots across the upper arena and every subtrie arena.
    fn node_slots(trie: &ArenaParallelSparseTrie) -> (usize, usize) {
        let mut live = trie.upper_arena.len();
        let mut total = trie.upper_arena.nodes_slice().len();
        for node in trie.upper_arena.nodes_slice() {
            if let ArenaSparseNode::Subtrie(s) = node {
                live += s.arena.len();
                total += s.arena.nodes_slice().len();
            }
        }
        (live, total)
    }

    /// Pruning only compacts arenas that are mostly dead, so a long run of
    /// reveal/update/prune cycles must keep reusing freed slots rather than growing the arenas.
    #[reth_concurrency::test]
    fn prune_cycles_keep_arena_slots_bounded() {
        use rand::seq::IndexedRandom;

        const CYCLES: usize = 120;
        const CHANGES_PER_CYCLE: usize = 24;

        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let storage: BTreeMap<B256, U256> = (0..1500)
            .map(|_| (B256::from(rng.random::<[u8; 32]>()), U256::from(rng.random::<u64>() | 1)))
            .collect();
        let mut harness = ArenaTrieTestHarness::new(storage);
        let mut root_nodes = harness.root_nodes();
        let mut apst = ArenaParallelSparseTrie::default();
        apst.set_root(&mut root_nodes, true).unwrap();

        let mut peak_live = 0;
        for cycle in 0..CYCLES {
            let keys: Vec<B256> = harness.storage().keys().copied().collect();
            let changes: BTreeMap<B256, U256> = keys
                .choose_multiple(&mut rng, CHANGES_PER_CYCLE)
                .map(|key| (*key, U256::from(rng.random::<u64>() | 1)))
                .collect();
            harness.assert_changes(&mut apst, changes.clone());
            harness.apply_changeset(changes);

            // Each cycle reveals new paths into the slots the previous prune freed, so the arenas
            // stay at about the most nodes ever live at once. Without slot reuse they would grow
            // by a cycle's worth of nodes every cycle until a compaction.
            let (live, total) = node_slots(&apst);
            peak_live = peak_live.max(live);
            assert!(
                total <= peak_live + peak_live / 4,
                "cycle {cycle}: {total} slots for at most {peak_live} live nodes",
            );

            // Everything was hashed at epoch 0, so this prunes the whole revealed trie.
            apst.prune(epoch(1));
            assert!(node_slots(&apst).1 <= total, "pruning must not grow the arenas");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]
        #[reth_concurrency::test]
        fn arena_trie_proptest(
            initial in proptest::collection::btree_map(arb::<B256>(), arb::<U256>(), 0..=100usize),
            changeset1_new_keys in proptest::collection::btree_map(arb::<B256>(), arb::<U256>(), 0..=30usize),
            changeset2_new_keys in proptest::collection::btree_map(arb::<B256>(), arb::<U256>(), 0..=30usize),
            overlap_pct in 0.0..=0.5f64,
            delete_pct in 0.0..=0.33f64, // percent of overlapping changeset which are deletes
            shuffle_seed in arb::<u64>(),
        ) {
            reth_tracing::init_test_tracing();
            info!(target: TRACE_TARGET, ?shuffle_seed, "PROPTEST START");

            // Filter out zero-valued entries from the initial dataset (zeros mean "absent").
            let initial: BTreeMap<B256, U256> = initial.into_iter()
            .filter(|(_, v)| !v.is_zero())
            .collect();

            let mut rng = rand::rngs::StdRng::seed_from_u64(shuffle_seed);

            let changeset1 = build_changeset(&initial, changeset1_new_keys, overlap_pct, delete_pct, &mut rng);
            for (i, (k, v)) in changeset1.iter().enumerate() {
            trace!(target: TRACE_TARGET, ?i, ?k, ?v, "Changeset 1 entry");
            }

            let mut harness = ArenaTrieTestHarness::new(initial);

            // Initialize the APST from the harness root node.
            let mut root_nodes = harness.root_nodes();
            let mut apst = ArenaParallelSparseTrie::default().with_parallelism_thresholds(
            ArenaParallelismThresholds {
                min_dirty_leaves: 3,
                min_revealed_nodes: 3,
                min_updates: 3,
                min_leaves_for_prune: 3,
            },
            );
            apst.set_root(&mut root_nodes, true).expect("set_root should succeed");

            harness.assert_changes(&mut apst, changeset1.clone());

            // Update the harness base dataset to reflect the first changeset.
            harness.apply_changeset(changeset1);

            // All nodes were cached at epoch 0, so this maximally prunes the trie before the
            // second update round.
            apst.prune(epoch(1));

            let changeset2 = build_changeset(harness.storage(), changeset2_new_keys, overlap_pct, delete_pct, &mut rng);
            for (i, (k, v)) in changeset2.iter().enumerate() {
            trace!(target: TRACE_TARGET, ?i, ?k, ?v, "Changeset 2 entry");
            }

            harness.assert_changes(&mut apst, changeset2);
        }
    }
}
