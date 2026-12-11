import RethTrieSparse.Spec.Encoding

/-! # The trust base of every theorem

Each theorem may use only Lean's three standard axioms, and the three types the model leaves
opaque (`TrieMask`, `SmallVec`, `ArenaSparseSubtrie`: they appear in node types but the proofs never
look inside them). A `sorry` or a new axiom changes the output, and the build fails. -/

open reth_trie_sparse.spec

/-- info: 'reth_trie_sparse.spec.new_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms new_spec

/-- info: 'reth_trie_sparse.spec.insert_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms insert_spec

/-- info: 'reth_trie_sparse.spec.insert_tight' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms insert_tight

/-- info: 'reth_trie_sparse.spec.drain_node_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms drain_node_spec

/-- info: 'reth_trie_sparse.spec.remove_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_spec

/-- info: 'reth_trie_sparse.spec.get_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms get_spec

/-- info: 'reth_trie_sparse.spec.contains_key_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms contains_key_spec

/-- info: 'reth_trie_sparse.spec.len_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms len_spec

/-- info: 'reth_trie_sparse.spec.len_exact' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms len_exact

/-- info: 'reth_trie_sparse.spec.index_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms index_spec

/-- info: 'reth_trie_sparse.spec.index_mut_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms index_mut_spec

/-- info: 'reth_trie_sparse.spec.index_mut_tight' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms index_mut_tight

/-- info: 'reth_trie_sparse.spec.insert_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms insert_blinded_spec

/-- info: 'reth_trie_sparse.spec.impl_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms impl_blinded_spec

/-- info: 'reth_trie_sparse.spec.take_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms take_blinded_spec

/-- info: 'reth_trie_sparse.spec.Index.new_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms Index.new_spec

/-- info: 'reth_trie_sparse.spec.revealed_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms revealed_spec

/-- info: 'reth_trie_sparse.spec.blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms blinded_spec

/-- info: 'reth_trie_sparse.spec.is_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms is_blinded_spec

/-- info: 'reth_trie_sparse.spec.blinded_slot_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms blinded_slot_spec

/-- info: 'reth_trie_sparse.spec.revealed_index_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms revealed_index_spec

/-- info: 'reth_trie_sparse.spec.rlpNodeFromRlp_eq' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms rlpNodeFromRlp_eq

/-- info: 'reth_trie_sparse.spec.encode_leaf_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms encode_leaf_spec

/-- info: 'reth_trie_sparse.spec.encode_blinded_extension_spec' depends on axioms: [propext, Classical.choice, Quot.sound, arena.ArenaSparseSubtrie, smallvec.SmallVec,
  alloy_trie.mask.TrieMask] -/
#guard_msgs (whitespace := lax) in
#print axioms encode_blinded_extension_spec

