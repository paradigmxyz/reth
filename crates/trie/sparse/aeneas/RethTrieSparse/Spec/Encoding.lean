import RethTrieSparse.Spec.NodeArena
import EthLib.Serialization.Proofs.Rlp.Bound
import EthLib.Execution.Proofs.Trie.Root
import EthLib.Serialization.Proofs.Rlp.Loops

/-! # Specification of the node encoders

The reference is EthLib's Merkle Patricia Trie: `unencoded` is `c(·)` of the Yellow Paper and
`encodeInternalNode` is `n(·)`, how a parent references a node (the node's RLP when shorter than
32 bytes, its Keccak-256 hash otherwise). -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

open reth_trie_sparse

/-- `n(node)` as bytes: what a parent stores to reference `node`. -/
def nodeRef (node : InternalNode) : Option (List U8) :=
  match (do let held ← encodeInternalNode model.keccak (some node); encode held : Except RlpError ByteArray) with
  | .ok b => some (model.ofBytes b)
  | .error _ => none

/-! ## Byte conversions -/

theorem toBytes_size (l : List U8) : (model.toBytes l).size = l.length := by
  simp [model.toBytes, ByteArray.size]

theorem toBytes_ofBytes (b : ByteArray) : model.toBytes (model.ofBytes b) = b := by
  cases b with
  | mk data =>
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, model.toBytes, model.ofBytes, List.map_map]
    congr 1
    apply Array.ext'
    conv => rhs; rw [← List.map_id data.toList]
    apply List.map_congr_left
    intro x _; rfl

theorem ofBytes_toBytes (l : List U8) : model.ofBytes (model.toBytes l) = l := by
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, model.toBytes, model.ofBytes, List.map_map]
  conv => rhs; rw [← List.map_id l]
  apply List.map_congr_left
  intro x _; rfl

theorem ofBytes_append (a b : ByteArray) : model.ofBytes (a ++ b) = model.ofBytes a ++ model.ofBytes b := by
  simp [model.ofBytes, ByteArray.data_append]

/-! ## `RlpNode::from_rlp` is `n(·)` -/

theorem encode_hash (h : Hash32) :
    encode (.bytes ⟨h.toArray⟩) = .ok (⟨#[0xa0]⟩ ++ ⟨h.toArray⟩) := by
  have hs : (⟨h.toArray⟩ : ByteArray).size = 32 := by simp [ByteArray.size]
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, encode, encodeBytes, isSingleLowByte, hs]
  simp [lengthPrefix, PayloadKind.offset, Bind.bind, Except.bind, Pure.pure, Except.pure]

theorem rlpNodeFromRlp_eq (node : InternalNode) (e : ByteArray)
    (h : encode (unencoded (some node)) = .ok e) :
    nodeRef node = some (model.rlpNodeFromRlp (model.ofBytes e)).bytes := by
  unfold nodeRef
  rw [encodeInternalNode_eq, h]
  by_cases hs : e.size < 32
  · have hl : (model.ofBytes e).length < 32 := by rw [model.ofBytes_length]; exact hs
    simp [hs, Bind.bind, Except.bind, Pure.pure, Except.pure, h, model.rlpNodeFromRlp, hl]
  · have hl : ¬ (model.ofBytes e).length < 32 := by rw [model.ofBytes_length]; exact hs
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hs, Bind.bind, Except.bind, Pure.pure, Except.pure, encode_hash, ite_false]
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, model.rlpNodeFromRlp, hl, toBytes_ofBytes, ofBytes_append, _root_.dite_false]
    rfl


/-! ## Sizes -/

theorem usize_max_ge : 4294967295 ≤ Usize.max := by
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, Usize.max, Usize.numBits]
  rcases System.Platform.numBits_eq with h | h <;> simp [h]

theorem length_packNibbles' :
    (x : List Nibble) → (h : x.length % 2 = 0) → (packNibbles x h).length = x.length / 2
  | [], _ => rfl
  | [_], h => by simp at h
  | _ :: _ :: rest, h => by
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, packNibbles, List.length_cons, length_packNibbles' rest]
    omega

theorem size_hp (x : List Nibble) (isLeaf : Bool) :
    (nibbleListToCompact x isLeaf).size ≤ x.length / 2 + 1 := by
  unfold nibbleListToCompact
  split
  · simp [ByteArray.size, length_packNibbles']
    omega
  · simp [ByteArray.size, length_packNibbles']
    omega

theorem encode_bytes_small (d : ByteArray) (h : d.size < 2 ^ 32) :
    ∃ e, encode (.bytes d) = .ok e ∧ e.size ≤ d.size + 9 :=
  let ⟨e, he, hle, _⟩ := encode_bytes_exists_ok d (by omega)
  ⟨e, he, hle⟩

/-! ## Leaves -/

theorem leaf_encode_ok (key : nybbles.nibbles.Nibbles) (value : List U8) (hv : value.length < 2 ^ 30) :
    ∃ e, encode (unencoded (some (.leaf key.nibbles (model.toBytes value)))) = .ok e ∧
      e.size ≤ 2 * value.length + 100 := by
  have hp := size_hp key.nibbles true
  have hk := key.length_le
  have hvs := toBytes_size value
  obtain ⟨e, he, hle⟩ := encode_list_exists_ok_of_size_le (value.length + 43)
    [.bytes (nibbleListToCompact key.nibbles true), .bytes (model.toBytes value)] (by
      intro i hi
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.mem_cons, List.not_mem_nil, or_false] at hi
      rcases hi with rfl | rfl
      · obtain ⟨e, he, hle⟩ := encode_bytes_small (nibbleListToCompact key.nibbles true) (by omega)
        exact ⟨e, he, by omega⟩
      · obtain ⟨e, he, hle⟩ := encode_bytes_small (model.toBytes value) (by omega)
        exact ⟨e, he, by omega⟩) (by simp; omega)
  exact ⟨e, he, by simp at hle; omega⟩

theorem leafEncoding_eq (key : nybbles.nibbles.Nibbles) (value : List U8) (e : ByteArray)
    (he : encode (unencoded (some (.leaf key.nibbles (model.toBytes value)))) = .ok e) :
    model.leafEncoding key value = some (model.ofBytes e) := by
  unfold unencoded at he
  simp [model.leafEncoding, he]

/-! ## Extensions -/

theorem extension_encode_ok (key : nybbles.nibbles.Nibbles) (child : alloy_trie.nodes.rlp.RlpNode)
    (s : Item) (hs : encode s = .ok (model.toBytes child.bytes)) :
    ∃ e, encode (unencoded (some (.extension key.nibbles s))) = .ok e ∧
      model.extensionEncoding key child.bytes = some (model.ofBytes e) ∧ e.size ≤ 100 := by
  have hp := size_hp key.nibbles false
  have hk := key.length_le
  have hc := child.length_le
  have hcs := toBytes_size child.bytes
  obtain ⟨ep, hep, hle⟩ := encode_bytes_small (nibbleListToCompact key.nibbles false) (by omega)
  have hpay : (ep ++ model.toBytes child.bytes).size < 2 ^ 64 := by simp; omega
  obtain ⟨pre, hpre⟩ := lengthPrefix_ok .list _ hpay
  have hpre_le := (lengthPrefix_size_le _ _ _ hpre).1
  have hpre' : lengthPrefix .list (ep.size + (model.toBytes child.bytes).size) = .ok pre := by
    simpa using hpre
  refine ⟨pre ++ (ep ++ model.toBytes child.bytes), ?_, ?_, by simp; omega⟩
  · unfold unencoded
    rw [encode]
    simp [joinEncodings, joinEncodingsFrom, hep, hs, hpre', Bind.bind, Except.bind, Pure.pure, Except.pure]
  · have hb : encodeBytes (nibbleListToCompact key.nibbles false) = .ok ep := by
      rw [encode] at hep; exact hep
    simp [model.extensionEncoding, hb, hpre', Bind.bind, Except.bind, Pure.pure, Except.pure]


/-! ## `encode_leaf` and `encode_blinded_extension` -/

/-- The epoch a node gets when its encoding is cached: the new epoch if it was modified. -/
def cachedEpoch (st : arena.nodes.ArenaSparseNodeState) (new_epoch : traits.TrieNodeEpoch) :
    traits.TrieNodeEpoch :=
  match st with
  | .Dirty => new_epoch
  | _ => traits.TrieNodeEpoch.UNMODIFIED

theorem rlpInto_cleared (enc : List U8) (h : enc.length ≤ Usize.max) :
    alloy_trie.rlpInto (some enc) (alloc.vec.Vec.new U8) =
      ok (model.rlpNodeFromRlp enc, alloc.vec.Vec.from enc h) := by
  simp [alloy_trie.rlpInto, h]

theorem leaf_rlp_spec (key : nybbles.nibbles.Nibbles) (value : alloc.vec.Vec U8)
    (hv : value.val.length < 2 ^ 30) :
    ∃ r buf', alloy_trie.nodes.leaf.LeafNodeRef.rlp { key, value := alloc.vec.Vec.deref value }
        (alloc.vec.Vec.new U8) = ok (r, buf') ∧
      nodeRef (.leaf key.nibbles (model.toBytes value.val)) = some r.bytes := by
  obtain ⟨e, he, hle⟩ := leaf_encode_ok key value.val hv
  have hlen : (model.ofBytes e).length ≤ Usize.max := by
    rw [model.ofBytes_length]; have := usize_max_ge; omega
  refine ⟨_, alloc.vec.Vec.from (model.ofBytes e) hlen, ?_, rlpNodeFromRlp_eq _ _ he⟩
  have hd : (alloc.vec.Vec.deref value).val = value.val := by
    simp [alloc.vec.Vec.deref, alloc.vec.Vec.val]
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloy_trie.nodes.leaf.LeafNodeRef.rlp, hd, leafEncoding_eq key value.val e he]
  exact rlpInto_cleared _ hlen

theorem extension_rlp_spec (key : nybbles.nibbles.Nibbles) (child : alloy_trie.nodes.rlp.RlpNode)
    (s : Item) (hs : encode s = .ok (model.toBytes child.bytes)) :
    ∃ r buf', alloy_trie.nodes.extension.ExtensionNodeRef.rlp
        { key, child := Slice.from child.bytes (by have := child.length_le; have := usize_max_ge; omega) }
        (alloc.vec.Vec.new U8) = ok (r, buf') ∧
      nodeRef (.extension key.nibbles s) = some r.bytes := by
  obtain ⟨e, he, hext, hle⟩ := extension_encode_ok key child s hs
  have hlen : (model.ofBytes e).length ≤ Usize.max := by
    rw [model.ofBytes_length]; have := usize_max_ge; omega
  refine ⟨_, alloc.vec.Vec.from (model.ofBytes e) hlen, ?_, rlpNodeFromRlp_eq _ _ he⟩
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloy_trie.nodes.extension.ExtensionNodeRef.rlp, Slice.from_val, hext]
  exact rlpInto_cleared _ hlen

/-- `encode_leaf` on a leaf: an uncached leaf is cached with exactly its MPT node reference
`n(leaf)`, which is also pushed onto `rlp_node_buf`; a cached leaf only pushes its cached
reference. No other node changes, and the arena invariant is kept. -/
theorem encode_leaf_spec (a : Arena) (idx : arena.node_arena.Index) (rlp_buf : alloc.vec.Vec U8)
    (rlp_node_buf : alloc.vec.Vec RlpNode) (new_epoch : traits.TrieNodeEpoch)
    (st : arena.nodes.ArenaSparseNodeState) (value : alloc.vec.Vec U8) (key : nybbles.nibbles.Nibbles)
    (hwf : Wf a) (h : nodesView a idx.val = some (.Leaf st value key))
    (hbuf : rlp_node_buf.val.length < U32.max) (hv : value.val.length < 2 ^ 30) :
    ∃ r a' rlp_buf' rlp_node_buf',
      arena.ArenaParallelSparseTrie.encode_leaf a idx rlp_buf rlp_node_buf new_epoch =
        ok (a', rlp_buf', rlp_node_buf') ∧
      rlp_node_buf'.val = rlp_node_buf.val ++ [r] ∧ Wf a' ∧ blindedView a' = blindedView a ∧
      match st with
      | .Cached c _ => r = c ∧ a' = a
      | _ => nodeRef (.leaf key.nibbles (model.toBytes value.val)) = some r.bytes ∧
          nodesView a' = Function.update (nodesView a) idx.val
            (some (.Leaf (.Cached r (cachedEpoch st new_epoch)) value key)) := by
  have hidx := index_spec a idx _ h
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a idx _ h
  unfold arena.ArenaParallelSparseTrie.encode_leaf
  cases st with
  | Cached c ep =>
    obtain ⟨v, hpush, hvv⟩ := push_ex rlp_node_buf c hbuf
    refine ⟨c, a, rlp_buf, v, ?_, hvv, hwf, rfl, rfl, rfl⟩
    simp [hidx, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, hpush]
  | Revealed =>
    obtain ⟨r, buf', hencode, href⟩ := leaf_rlp_spec key value hv
    obtain ⟨v, hpush, hvv⟩ := push_ex rlp_node_buf r hbuf
    have hn' : isFree (.Leaf (.Cached r traits.TrieNodeEpoch.UNMODIFIED) value key) = false := rfl
    obtain ⟨hwf', hview, hbl⟩ := hbackp _ hn' hwf
    refine ⟨r, _, buf', v, ?_, hvv, hwf', hbl, href, hview⟩
    simp [hidx, alloc.vec.Vec.clear, hencode, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
      hback, arena.nodes.ArenaSparseNode.state_mut, hpush]
  | Dirty =>
    obtain ⟨r, buf', hencode, href⟩ := leaf_rlp_spec key value hv
    obtain ⟨v, hpush, hvv⟩ := push_ex rlp_node_buf r hbuf
    have hn' : isFree (.Leaf (.Cached r new_epoch) value key) = false := rfl
    obtain ⟨hwf', hview, hbl⟩ := hbackp _ hn' hwf
    refine ⟨r, _, buf', v, ?_, hvv, hwf', hbl, href, hview⟩
    simp [hidx, alloc.vec.Vec.clear, hencode, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
      hback, arena.nodes.ArenaSparseNode.state_mut, hpush]

/-- `encode_blinded_extension` on an extension whose branch child is blinded: an uncached
extension is cached with exactly its MPT node reference `n(extension)`, for any item `s`
whose encoding is the child reference; a cached one is left alone. No other node changes. -/
theorem encode_blinded_extension_spec (a : Arena) (idx : arena.node_arena.Index)
    (rlp_buf : alloc.vec.Vec U8) (new_epoch : traits.TrieNodeEpoch)
    (key : nybbles.nibbles.Nibbles) (child : RlpNode) (st : arena.nodes.ArenaSparseNodeState)
    (hwf : Wf a) (h : nodesView a idx.val = some (.Extension key (.Blinded child) st))
    (s : Item) (hs : encode s = .ok (model.toBytes child.bytes)) :
    ∃ a' rlp_buf',
      arena.ArenaParallelSparseTrie.encode_blinded_extension a idx rlp_buf new_epoch = ok (a', rlp_buf') ∧
      Wf a' ∧ blindedView a' = blindedView a ∧
      match st with
      | .Cached _ _ => nodesView a' = nodesView a
      | _ => ∃ r, nodeRef (.extension key.nibbles s) = some r.bytes ∧
          nodesView a' = Function.update (nodesView a) idx.val
            (some (.Extension key (.Blinded child) (.Cached r (cachedEpoch st new_epoch)))) := by
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a idx _ h
  unfold arena.ArenaParallelSparseTrie.encode_blinded_extension
  have hn : ∀ st', isFree (.Extension key (.Blinded child) st') = false := fun _ => rfl
  cases st with
  | Cached c ep =>
    obtain ⟨hwf', hview, hbl⟩ := hbackp _ (hn (.Cached c ep)) hwf
    refine ⟨_, rlp_buf, by simp [hback], hwf', hbl, ?_⟩
    rw [hview]; funext j
    by_cases hj : j = idx.val
    · subst hj; simp [h]
    · simp [Function.update, hj]
  | Revealed =>
    obtain ⟨r, buf', hencode, href⟩ := extension_rlp_spec key child s hs
    obtain ⟨hwf', hview, hbl⟩ := hbackp _ (hn (.Cached r traits.TrieNodeEpoch.UNMODIFIED)) hwf
    refine ⟨_, buf', ?_, hwf', hbl, r, href, hview⟩
    simp [hback, alloc.vec.Vec.clear, alloy_trie.nodes.rlp.RlpNode.Insts.CoreOpsDerefDerefSliceU8.deref,
      alloy_trie.nodes.extension.ExtensionNodeRef.new, hencode]
  | Dirty =>
    obtain ⟨r, buf', hencode, href⟩ := extension_rlp_spec key child s hs
    obtain ⟨hwf', hview, hbl⟩ := hbackp _ (hn (.Cached r new_epoch)) hwf
    refine ⟨_, buf', ?_, hwf', hbl, r, href, hview⟩
    simp [hback, alloc.vec.Vec.clear, alloy_trie.nodes.rlp.RlpNode.Insts.CoreOpsDerefDerefSliceU8.deref,
      alloy_trie.nodes.extension.ExtensionNodeRef.new, hencode]

end reth_trie_sparse.spec
