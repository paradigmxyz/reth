use crate::{prefix_set::TriePrefixSetsMut, updates::TrieUpdatesSorted, HashedPostStateSorted};
use alloc::sync::Arc;

/// Sorted inputs for trie computations.
///
/// This type holds sorted versions of trie data structures, which eliminates the need
/// for expensive sorting operations during multiproof generation.
#[derive(Default, Debug, Clone)]
pub struct TrieInputSorted {
    /// Sorted cached in-memory intermediate trie nodes.
    pub nodes: Arc<TrieUpdatesSorted>,
    /// Sorted in-memory overlay hashed state.
    pub state: Arc<HashedPostStateSorted>,
    /// Prefix sets for computation.
    pub prefix_sets: TriePrefixSetsMut,
}

impl TrieInputSorted {
    /// Create new sorted trie input.
    pub const fn new(
        nodes: Arc<TrieUpdatesSorted>,
        state: Arc<HashedPostStateSorted>,
        prefix_sets: TriePrefixSetsMut,
    ) -> Self {
        Self { nodes, state, prefix_sets }
    }

    /// Create new sorted trie input from sorted in-memory state. The prefix sets will be
    /// constructed and set automatically.
    pub fn from_state(state: HashedPostStateSorted) -> Self {
        let prefix_sets = state.construct_prefix_sets();
        Self { nodes: Default::default(), state: Arc::new(state), prefix_sets }
    }
}
