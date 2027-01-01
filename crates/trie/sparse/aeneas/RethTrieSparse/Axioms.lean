import RethTrieSparse.Spec.Rlp
import RethTrieSparse.Spec.Encoding
import RethTrieSparse.Spec.Blind
import RethTrieSparse.Spec.Root
import RethTrieSparse.Spec.UpdLeaf
import RethTrieSparse.Spec.UpdInv
import RethTrieSparse.Spec.UpdCache
import RethTrieSparse.Spec.UpdNoChild
import RethTrieSparse.Spec.UpdShape
import RethTrieSparse.Spec.UpdSplit
import RethTrieSparse.Spec.UpdDiverged
import RethTrieSparse.Spec.UpdDepth
import RethTrieSparse.Spec.UpdState
import RethTrieSparse.Spec.DelSlots
import RethTrieSparse.Spec.DelPrune
import RethTrieSparse.Spec.DelTrim
import RethTrieSparse.Spec.DelPromote
import RethTrieSparse.Spec.DelCollapse
import RethTrieSparse.Spec.DelLift
import RethTrieSparse.Spec.DelSeek
import RethTrieSparse.Spec.DelLast
import RethTrieSparse.Spec.DelLeaf
import RethTrieSparse.Spec.UpdLoop
import RethTrieSparse.Spec.UpdRoot
import RethTrieSparse.Spec.UpdNew
import RethTrieSparse.Spec.SparseView
import RethTrieSparse.Spec.SparseFrame
import RethTrieSparse.Spec.Decode
import RethTrieSparse.Spec.Hydrate
import RethTrieSparse.Spec.Reveal
import RethTrieSparse.Spec.ProofPath
import RethTrieSparse.Spec.ProofOrder
import RethTrieSparse.Spec.ProofPair
import RethTrieSparse.Spec.RevealLoop
import RethTrieSparse.Spec.Cut
import RethTrieSparse.Spec.Marks
import RethTrieSparse.Spec.SweepBits
import RethTrieSparse.Spec.SweepRange
import RethTrieSparse.Spec.SweepFree
import RethTrieSparse.Spec.SweepPack
import RethTrieSparse.Spec.SweepRewrite
import RethTrieSparse.Spec.Sweep
import RethTrieSparse.Spec.CopyStore
import RethTrieSparse.Spec.CopyMove
import RethTrieSparse.Spec.CopyFrame
import RethTrieSparse.Spec.CopyLayout
import RethTrieSparse.Spec.CopyRows
import RethTrieSparse.Spec.CopyStep
import RethTrieSparse.Spec.CopyFinish
import RethTrieSparse.Spec.CopyLoop
import RethTrieSparse.Spec.Prune
import RethTrieSparse.Spec.Address
import RethTrieSparse.Spec.Frontier
import RethTrieSparse.Spec.UpdPatch
import RethTrieSparse.Spec.DelPatch
import RethTrieSparse.Spec.UpdRequest
import RethTrieSparse.Spec.DelSibling
import RethTrieSparse.Spec.UpdGuard
import RethTrieSparse.Spec.UpdApply
import RethTrieSparse.Spec.UpdTickets
import RethTrieSparse.Spec.UpdSparse
import RethTrieSparse.Spec.RevealLayout
import RethTrieSparse.Spec.Remaining
import RethTrieSparse.Spec.Cycle
import RethTrieSparse.Spec.Reread
import RethTrieSparse.Spec.History
import RethTrieSparse.Spec.Initialize
import RethTrieSparse.Spec.Lifecycle

/-! # The trust base of the checked theorems

Each guard records Lean's standard axioms and the model's opaque external items:
the hash-builder and hasher types, formatting for unreachable panic paths, and
hashing methods passed to the trie-update maps. The root compositions disable
update collection. Both new(false) and set_root(..., false) mention the default
hash builder in the unselected branch. Proof requests use an ordinary vector;
the sparse theorems allow them and check their indices and targets.

The generic parallel map on an owned vector has an ordered map model. The Rust
worker is extracted; its equality to the serial hashing loop is checked below.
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

/-- info: 'reth_trie_sparse.spec.remove_child_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_child_spec

/-- info: 'reth_trie_sparse.spec.LiveSlots.erase' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms LiveSlots.erase

/-- info: 'reth_trie_sparse.spec.prune_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms prune_spec

/-- info: 'reth_trie_sparse.spec.Pruned.denote' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Pruned.denote

/-- info: 'reth_trie_sparse.spec.Trim.preserve' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Trim.preserve

/-- info: 'reth_trie_sparse.spec.Promoted.denote' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Promoted.denote

/-- info: 'reth_trie_sparse.spec.collapse_branch_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms collapse_branch_spec

/-- info: 'reth_trie_sparse.spec.pruned_unary' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms pruned_unary

/-- info: 'reth_trie_sparse.spec.sibling_child_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms sibling_child_spec

/-- info: 'reth_trie_sparse.spec.delete_last' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms delete_last

/-- info: 'reth_trie_sparse.spec.remove_parent_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_parent_spec

/-- info: 'reth_trie_sparse.spec.remove_leaf_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_leaf_spec

/-- info: 'reth_trie_sparse.spec.subtrie_new_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default] -/
#guard_msgs (whitespace := lax) in
#print axioms subtrie_new_spec

/-- info: 'reth_trie_sparse.spec.new_update_leaves_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms new_update_leaves_root

/-- info: 'reth_trie_sparse.spec.Hides.ref_eq' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms Hides.ref_eq

/-- info: 'reth_trie_sparse.spec.Hides.height_le' depends on axioms: [propext, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms Hides.height_le

/-- info: 'reth_trie_sparse.spec.Hides.trans' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms Hides.trans

/-- info: 'reth_trie_sparse.spec.root_spec_sparse' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms root_spec_sparse

/-- info: 'reth_trie_sparse.spec.root_of_image' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms root_of_image

/-- info: 'reth_trie_sparse.spec.Realizes.view' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Realizes.view

/-- info: 'reth_trie_sparse.spec.from_proof_node_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms from_proof_node_spec

/-- info: 'reth_trie_sparse.spec.reveal_branch' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms reveal_branch

/-- info: 'reth_trie_sparse.spec.reveal_extension' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms reveal_extension

/-- info: 'reth_trie_sparse.spec.take_extension_child_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms take_extension_child_spec

/-- info: 'reth_trie_sparse.spec.reveal_node_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms reveal_node_spec

/-- info: 'reth_trie_sparse.spec.reveal_nodes_loop_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms reveal_nodes_loop_spec

/-- info: 'reth_trie_sparse.spec.reveal_nodes_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms reveal_nodes_spec

/-- info: 'reth_trie_sparse.spec.reveal_nodes_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms reveal_nodes_root

/-- info: 'reth_trie_sparse.spec.remove_pruned_node_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_pruned_node_spec

/-- info: 'reth_trie_sparse.spec.remove_pruned_node_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_pruned_node_root

/-- info: 'reth_trie_sparse.spec.adopt_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms adopt_blinded_spec

/-- info: 'reth_trie_sparse.spec.mark_spec' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms mark_spec

/-- info: 'reth_trie_sparse.spec.sweep.collect_unmarked_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms sweep.collect_unmarked_spec

/-- info: 'reth_trie_sparse.spec.sweep.pack_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms sweep.pack_spec

/-- info: 'reth_trie_sparse.spec.sweep.compact_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms sweep.compact_blinded_spec

/-- info: 'reth_trie_sparse.spec.sweep.sweep_blinded_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms sweep.sweep_blinded_spec

/-- info: 'reth_trie_sparse.spec.sweep.sweep_blinded_sound' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms sweep.sweep_blinded_sound

/-- info: 'reth_trie_sparse.spec.pruning.move_node_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.move_node_spec

/-- info: 'reth_trie_sparse.spec.pruning.next_some' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.next_some

/-- info: 'reth_trie_sparse.spec.pruning.prune_loop_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.prune_loop_spec

/-- info: 'reth_trie_sparse.spec.pruning.finish_copy' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.finish_copy

/-- info: 'reth_trie_sparse.spec.pruning.prune_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.prune_spec

/-- info: 'reth_trie_sparse.spec.pruning.prune_ready' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.prune_ready

/-- info: 'reth_trie_sparse.spec.pruning.prune_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.prune_root

/-- info: 'reth_trie_sparse.spec.pruning.prune_reveal_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.prune_reveal_root

/-- info: 'reth_trie_sparse.spec.NoNew.split' depends on axioms: [propext] -/
#guard_msgs (whitespace := lax) in
#print axioms NoNew.split

/-- info: 'reth_trie_sparse.spec.ViewRel.apply' depends on axioms: [propext, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms ViewRel.apply

/-- info: 'reth_trie_sparse.spec.Sibling.find' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms Sibling.find

/-- info: 'reth_trie_sparse.spec.Sibling.classify' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Sibling.classify

/-- info: 'reth_trie_sparse.spec.proof_parent_ext' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms proof_parent_ext

/-- info: 'reth_trie_sparse.spec.proof_parent_slot' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms proof_parent_slot

/-- info: 'reth_trie_sparse.spec.remove_leaf_view' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms remove_leaf_view

/-- info: 'reth_trie_sparse.spec.upsert_view' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt] -/
#guard_msgs (whitespace := lax) in
#print axioms upsert_view

/-- info: 'reth_trie_sparse.spec.split_request' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms split_request

/-- info: 'reth_trie_sparse.spec.blinded_request' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms blinded_request

/-- info: 'reth_trie_sparse.spec.apply_leaf_update_view' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms apply_leaf_update_view

/-- info: 'reth_trie_sparse.spec.update_leaves_view' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_leaves_view

/-- info: 'reth_trie_sparse.spec.update_leaves_sparse_ready' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_leaves_sparse_ready

/-- info: 'reth_trie_sparse.spec.update_leaves_sparse_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms update_leaves_sparse_root

/-- info: 'reth_trie_sparse.spec.StackMoves.retains' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms StackMoves.retains

/-- info: 'reth_trie_sparse.spec.Retains.write' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Retains.write

/-- info: 'reth_trie_sparse.spec.Loose.place' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Loose.place

/-- info: 'reth_trie_sparse.spec.Revealed.input' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Revealed.input

/-- info: 'reth_trie_sparse.spec.Waiting.missing' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Waiting.missing

/-- info: 'reth_trie_sparse.spec.Revealed.remaining' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms Revealed.remaining

/-- info: 'reth_trie_sparse.spec.reveal_update_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms reveal_update_root

/-- info: 'reth_trie_sparse.spec.pruning.prune_reveal_update_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.prune_reveal_update_root

/-- info: 'reth_trie_sparse.spec.pruning.prune_reveal_all_update_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms pruning.prune_reveal_all_update_root

/-- info: 'reth_trie_sparse.spec.root_spec_effect' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms root_spec_effect

/-- info: 'reth_trie_sparse.spec.RootEffect.ready' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms RootEffect.ready

/-- info: 'reth_trie_sparse.spec.root_reusable' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms root_reusable

/-- info: 'reth_trie_sparse.spec.RootEffect.single' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms RootEffect.single

/-- info: 'reth_trie_sparse.spec.batch_roots_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms batch_roots_spec

/-- info: 'reth_trie_sparse.spec.new_batch_roots' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms new_batch_roots

/-- info: 'reth_trie_sparse.spec.upper_default_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder] -/
#guard_msgs (whitespace := lax) in
#print axioms upper_default_spec

/-- info: 'reth_trie_sparse.spec.set_root_spec' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default] -/
#guard_msgs (whitespace := lax) in
#print axioms set_root_spec

/-- info: 'reth_trie_sparse.spec.set_root_wrong_path' depends on axioms: [propext, Classical.choice, Quot.sound, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default] -/
#guard_msgs (whitespace := lax) in
#print axioms set_root_wrong_path

/-- info: 'reth_trie_sparse.spec.default_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms default_root

/-- info: 'reth_trie_sparse.spec.default_set_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms default_set_root

/-- info: 'reth_trie_sparse.spec.hash_installed' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms hash_installed

/-- info: 'reth_trie_sparse.spec.from_proof_root' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms from_proof_root

/-- info: 'reth_trie_sparse.spec.from_proof_complete' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms from_proof_complete

/-- info: 'reth_trie_sparse.spec.hash_parallel_eq_loop' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms hash_parallel_eq_loop

/-- info: 'reth_trie_sparse.spec.batch_reads_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms batch_reads_spec

/-- info: 'reth_trie_sparse.spec.Readouts.complete' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs (whitespace := lax) in
#print axioms Readouts.complete

/-- info: 'reth_trie_sparse.spec.prepare_proof_spec' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms prepare_proof_spec

/-- info: 'reth_trie_sparse.spec.from_proof_history' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms from_proof_history

/-- info: 'reth_trie_sparse.spec.from_proof_history_complete' depends on axioms: [propext, Classical.choice, Quot.sound, Mut0T.Insts.CoreFmtDebug.fmt, alloy_primitives.map.hasher.DefaultHashBuilder, alloy_primitives.map.hasher.DefaultHasher, arena.nodes.ArenaSparseNode.Insts.CoreFmtDebug.fmt, nybbles.nibbles.Nibbles.Insts.CoreHashHash.hash, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreDefaultDefault.default, alloy_primitives.map.hasher.DefaultHashBuilder.Insts.CoreHashBuildHasherDefaultHasher.build_hasher, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.finish, alloy_primitives.map.hasher.DefaultHasher.Insts.CoreHashHasher.write] -/
#guard_msgs (whitespace := lax) in
#print axioms from_proof_history_complete
