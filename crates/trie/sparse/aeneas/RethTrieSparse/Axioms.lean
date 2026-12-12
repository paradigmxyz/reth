import RethTrieSparse.Spec.Encoding
import RethTrieSparse.Spec.Root
import RethTrieSparse.Spec.UpdLeaf
import RethTrieSparse.Spec.UpdInv
import RethTrieSparse.Spec.UpdCache
import RethTrieSparse.Spec.UpdNoChild
import RethTrieSparse.Spec.UpdShape
import RethTrieSparse.Spec.UpdSplit
import RethTrieSparse.Spec.UpdDiverged
import RethTrieSparse.Spec.UpdDepth
import RethTrieSparse.Spec.UpdLoop
import RethTrieSparse.Spec.UpdRoot

/-! # The trust base of every theorem

Each theorem may use only Lean's three standard axioms and what the model leaves opaque: an
external type that only appears inside node types (`DefaultHashBuilder`),
`Debug::fmt`, which only builds the messages of panics the proofs show unreachable, and the hasher
of the trie-update maps and of the set of requested proofs (keyed by `Nibbles`), which the walk only
reaches when it collects trie updates and update_leaves only when it requests a proof (the theorems
here take no trie updates and show that no proof is requested).
The parallel hashing of subtries (`hash_subtries_in_parallel`, rayon) is an opaque definition, not
an axiom: `root_spec` takes as a hypothesis that it computes what the serial loop computes.
A `sorry` or a new axiom changes the output, and the build fails. -/

open reth_trie_sparse.spec

/-- info: 'reth_trie_sparse.spec.new_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms new_spec

/-- info: 'reth_trie_sparse.spec.insert_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms insert_spec

/-- info: 'reth_trie_sparse.spec.insert_tight' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms insert_tight

/-- info: 'reth_trie_sparse.spec.drain_node_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms drain_node_spec

/-- info: 'reth_trie_sparse.spec.remove_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_spec

/-- info: 'reth_trie_sparse.spec.get_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms get_spec

/-- info: 'reth_trie_sparse.spec.contains_key_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms contains_key_spec

/-- info: 'reth_trie_sparse.spec.len_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms len_spec

/-- info: 'reth_trie_sparse.spec.len_exact' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms len_exact

/-- info: 'reth_trie_sparse.spec.index_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms index_spec

/-- info: 'reth_trie_sparse.spec.index_mut_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms index_mut_spec

/-- info: 'reth_trie_sparse.spec.index_mut_tight' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms index_mut_tight

/-- info: 'reth_trie_sparse.spec.insert_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms insert_blinded_spec

/-- info: 'reth_trie_sparse.spec.impl_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms impl_blinded_spec

/-- info: 'reth_trie_sparse.spec.take_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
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

/-- info: 'reth_trie_sparse.spec.encode_leaf_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms encode_leaf_spec

/-- info: 'reth_trie_sparse.spec.encode_blinded_extension_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms encode_blinded_extension_spec

/-- info: 'reth_trie_sparse.abstract.root_eq_rootHash' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms reth_trie_sparse.abstract.root_eq_rootHash

/-- info: 'reth_trie_sparse.spec.branch_rlp_ref' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms branch_rlp_ref

/-- info: 'reth_trie_sparse.spec.ext_rlp_ref' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms ext_rlp_ref

/-- info: 'reth_trie_sparse.spec.leaf_rlp_ref' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms leaf_rlp_ref

/-- info: 'reth_trie_sparse.spec.get_branch_masks_ok' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms get_branch_masks_ok

/-- info: 'reth_trie_sparse.spec.next_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms next_spec

/-- info: 'reth_trie_sparse.spec.children_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms children_spec

/-- info: 'reth_trie_sparse.spec.body_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms body_spec

/-- info: 'reth_trie_sparse.spec.encode_dirty_branches_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms encode_dirty_branches_spec

/-- info: 'reth_trie_sparse.spec.update_cached_rlp_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_cached_rlp_spec

/-- info: 'reth_trie_sparse.spec.update_cached_rlp_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_cached_rlp_root

/-- info: 'reth_trie_sparse.abstract.root_enc_size' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms reth_trie_sparse.abstract.root_enc_size

/-- info: 'reth_trie_sparse.abstract.keys_of_secured' depends on axioms: [propext, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms reth_trie_sparse.abstract.keys_of_secured

/-- info: 'reth_trie_sparse.spec.update_subtrie_hashes_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_subtrie_hashes_spec

/-- info: 'reth_trie_sparse.spec.root_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms root_spec

/-- info: 'reth_trie_sparse.spec.seek_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms seek_spec

/-- info: 'reth_trie_sparse.spec.upsert_revealed_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_revealed_root

/-- info: 'reth_trie_sparse.spec.upsert_empty_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_empty_root

/-- info: 'reth_trie_sparse.spec.upsert_revealed_inv' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_revealed_inv

/-- info: 'reth_trie_sparse.spec.upsert_empty_inv' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_empty_inv

/-- info: 'reth_trie_sparse.spec.upsert_nochild_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_nochild_root

/-- info: 'reth_trie_sparse.spec.split_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms split_spec

/-- info: 'reth_trie_sparse.spec.upsert_diverged_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_diverged_root

/-- info: 'reth_trie_sparse.spec.a1_inv' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms a1_inv

/-- info: 'reth_trie_sparse.spec.split_root_inv' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms split_root_inv

/-- info: 'reth_trie_sparse.spec.split_parent_inv' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms split_parent_inv

/-- info: 'reth_trie_sparse.spec.replace_inv' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms replace_inv

/-- info: 'reth_trie_sparse.spec.upsert_diverged_canon' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_diverged_canon

/-- info: 'reth_trie_sparse.spec.apply_leaf_update_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms apply_leaf_update_spec

/-- info: 'reth_trie_sparse.spec.update_leaves_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_leaves_spec

/-- info: 'reth_trie_sparse.spec.StackMoves.cache' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms StackMoves.cache

/-- info: 'reth_trie_sparse.spec.Edit.commit' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Edit.commit

/-- info: 'reth_trie_sparse.spec.drain_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms drain_spec

/-- info: 'reth_trie_sparse.spec.update_leaves_ready' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_leaves_ready

/-- info: 'reth_trie_sparse.spec.update_leaves_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_leaves_root

/-- info: 'reth_trie_sparse.spec.root_spec_of_keys' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms root_spec_of_keys
