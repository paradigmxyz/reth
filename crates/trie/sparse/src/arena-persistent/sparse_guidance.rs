//! Finite sparse-trie coverage for instrumented fuzz builds.
//!
//! Each bucket has a non-inlined body with a distinct black-boxed ID so coverage
//! instrumentation can distinguish it after optimization. Keep LTO disabled when collecting
//! sanitizer coverage. The bank contains 28,672 local-neighborhood and two control buckets.

use super::{
    branch_data, branch_idx, has_blinded_branch, ArenaSparseNode, ArenaSparseNodeBranch,
    ArenaSparseSubtrie, BranchChildIdx, NodeArena, NodeIndex,
};
use alloc::boxed::Box;
use core::hint::black_box;
use reth_trie_common::{Nibbles, TrieMask};

const NO_PARENT: usize = 28672;
const INVALID_PROOF: usize = NO_PARENT + 1;
const ARM_COUNT: usize = INVALID_PROOF + 1;

#[inline(never)]
fn coverage_arm<const ID: usize>() {
    // The distinct immediate keeps optimized bodies separate without a shared-memory write.
    black_box(ID);
}

// Double a contiguous list of IDs for each binary digit, appending one for a set digit.
// Expanding expressions rather than const-loop assignments gives each pointer its own
// const-generic instantiation on stable Rust, without generated source or a build script.
macro_rules! coverage_arms {
    (@expand [$($id:expr,)*]; $size:expr;) => {
        [$(coverage_arm::<{ $id }> as fn(),)*]
    };
    (@expand [$($id:expr,)*]; $size:expr; 0 $($rest:tt)*) => {
        coverage_arms!(@expand [$($id,)* $($id + $size,)*]; $size * 2; $($rest)*)
    };
    (@expand [$($id:expr,)*]; $size:expr; 1 $($rest:tt)*) => {
        coverage_arms!(@expand [$($id,)* $($id + $size,)* $size * 2,];
            $size * 2 + 1; $($rest)*)
    };
    (1 $($rest:tt)*) => {
        coverage_arms!(@expand [0,]; 1; $($rest)*)
    };
}

// 28674 in binary; the array length also checks the expansion's size.
static ARMS: [fn(); ARM_COUNT] = coverage_arms!(1 1 1 0 0 0 0 0 0 0 0 0 0 1 0);

struct Observation {
    branch_path_len: usize,
    state_mask: u16,
    revealed_mask: u16,
    leaf_mask: u16,
}

impl Observation {
    const fn valid(&self) -> bool {
        self.branch_path_len < 64 &&
            self.revealed_mask & !self.state_mask == 0 &&
            self.leaf_mask & !self.revealed_mask == 0
    }
}

const fn depth_bucket(depth: usize) -> u8 {
    match depth {
        0 => 0,
        1 => 1,
        2..=4 => 2,
        5..=8 => 3,
        9..=16 => 4,
        17..=32 => 5,
        _ => 6,
    }
}

fn local_index(observation: &Observation, target: u8) -> usize {
    let mut pattern = 0;
    // No wrapping: out-of-range positions are absent; target nibble remains a dimension.
    for (slot, delta) in [-2i16, -1, 1, 2].into_iter().enumerate() {
        let nibble = i16::from(target) + delta;
        let kind = if (0..16).contains(&nibble) {
            let bit = 1u16 << nibble;
            if observation.state_mask & bit == 0 {
                0
            } else if observation.revealed_mask & bit == 0 {
                1
            } else if observation.leaf_mask & bit == 0 {
                2
            } else {
                3
            }
        } else {
            0
        };
        pattern |= kind << (slot * 2);
    }
    (usize::from(depth_bucket(observation.branch_path_len)) * 16 + usize::from(target)) * 256 +
        pattern
}

/// Observes a blinded proof target at sparse-trie proof emission, never at the caller/model.
///
/// Masks describe its local revealed logical parent. A blinded root has no parent and
/// passes zero masks/depth/target; it hits a separate bounded control, not the local bank.
fn record_proof_target(
    branch_path_len: usize,
    has_parent: bool,
    target: u8,
    state_mask: u16,
    revealed_mask: u16,
    leaf_mask: u16,
) {
    let observation = Observation { branch_path_len, state_mask, revealed_mask, leaf_mask };
    if !has_parent {
        if (branch_path_len, target, state_mask, revealed_mask, leaf_mask) == (0, 0, 0, 0, 0) {
            ARMS[NO_PARENT]();
        } else {
            ARMS[INVALID_PROOF]();
        }
        return;
    }
    if !observation.valid() ||
        target >= 16 ||
        state_mask & (1 << target) == 0 ||
        revealed_mask & (1 << target) != 0
    {
        ARMS[INVALID_PROOF]();
        return;
    }
    ARMS[local_index(&observation, target)]();
}

/// Reads revealed and leaf masks from live handles, including lower-subtrie roots.
/// Taken update subtries have not been mutated yet, so their roots retain the observed shape.
fn coverage_branch_masks(
    arena: &NodeArena,
    branch: &ArenaSparseNodeBranch,
    taken: &[(NodeIndex, Box<ArenaSparseSubtrie>, core::ops::Range<usize>)],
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
/// A blinded root or opaque backing branch has no revealed parent shape. Collapse parents contain
/// only the current child and its blinded sibling, so they have no taken sibling to resolve.
pub(super) fn observe_proof_target(
    arena: &NodeArena,
    parent: Option<(NodeIndex, usize)>,
    target_path: &Nibbles,
    taken: &[(NodeIndex, Box<ArenaSparseSubtrie>, core::ops::Range<usize>)],
) {
    if let Some((parent_idx, depth)) = parent &&
        branch_idx(arena, parent_idx).is_some()
    {
        let branch = branch_data(arena, parent_idx);
        let target = target_path.get_unchecked(depth);
        // An opaque extension's backing branch has no revealed immediate branch neighborhood.
        if let Some(child_idx) = BranchChildIdx::new(branch.state_mask, target) &&
            let Some(idx) = branch.children[child_idx].revealed_index() &&
            has_blinded_branch(arena, idx)
        {
            observe_blind_root_proof_target();
            return;
        }
        let (revealed, leaf) = coverage_branch_masks(arena, branch, taken);
        record_proof_target(depth, true, target, branch.state_mask.get(), revealed, leaf);
    } else {
        observe_blind_root_proof_target();
    }
}

/// Observes a proof request without a revealed immediate branch neighborhood.
fn observe_blind_root_proof_target() {
    record_proof_target(0, false, 0, 0, 0, 0);
}
