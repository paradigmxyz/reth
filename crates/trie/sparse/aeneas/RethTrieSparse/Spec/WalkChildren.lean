import RethTrieSparse.Spec.WalkNext
import RethTrieSparse.Spec.AbstractRoot

/-! # The hashing walk, part 4: collecting the children's references -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

theorem leaf_ref_of_nodeRef {k : List Nibble} {v : ByteArray} {x : List U8}
    (h : nodeRef (.leaf k v) = some x) : (ATrie.leaf k v).ref = .ok (model.toBytes x) := by
  unfold nodeRef at h
  have e := abstract.encodeInternalNode_bind_encode (some (.leaf k v))
  have e2 : (do let held ← encodeInternalNode model.keccak (some (.leaf k v)); encode held : Except RlpError ByteArray) =
      abstract.refOf <$> encode (unencoded (some (.leaf k v))) := e
  rw [e2] at h
  rw [ATrie.ref]
  cases he : encode (unencoded (some (.leaf k v))) with
  | error err => rw [he] at h; simp [Functor.map, Except.map] at h
  | ok b =>
    rw [he] at h
    simp only [Functor.map, Except.map, Option.some.injEq] at h
    subst h
    have : abstract.leafEnc k v = encode (unencoded (some (.leaf k v))) := rfl
    rw [this, he, toBytes_ofBytes]; rfl

/-- Nodes other than leaves are unchanged. -/
def NonLeavesSame (a a' : Arena) : Prop :=
  ∀ (i : Nat) n, nodesView a i = some n → (∀ s v k, n ≠ .Leaf s v k) → nodesView a' i = some n

theorem NonLeavesSame.refl (a : Arena) : NonLeavesSame a a := fun _ _ h _ => h

theorem NonLeavesSame.trans {a b c : Arena} (h1 : NonLeavesSame a b) (h2 : NonLeavesSame b c) :
    NonLeavesSame a c := fun i n h hl => h2 i n (h1 i n h hl) hl

/-- Changing the state of node `i` to a correct one keeps every cached reference correct. -/
theorem CacheOK.update {a a' : Arena} {i : arena.node_arena.Index} {n' : Node}
    (hok : CacheOK a) (hss : SameShape a a')
    (hv : nodesView a' = Function.update (nodesView a) i.val (some n'))
    (hnew : ∀ f t r ep, subtreeAt f a i = some t → stateOf n' = some (.Cached r ep) → cachedRef t = some r.bytes) :
    CacheOK a' := by
  intro f k t nod r ep hsub hk hst
  rw [hss.subtreeAt_eq] at hsub
  rw [hv] at hk
  by_cases hki : k.val = i.val
  · have : k = i := UScalar.eq_of_val_eq hki
    subst this
    simp at hk; subst hk
    exact hnew f t r ep hsub hst
  · rw [Function.update_of_ne hki] at hk
    exact hok f k t nod r ep hsub hk hst


theorem epoch_max_ok (x y : traits.TrieNodeEpoch) :
    ∃ m, core.cmp.Ord.max.trait_default traits.TrieNodeEpoch.Insts.CoreCmpOrd x y = ok m := by
  simp only [core.cmp.Ord.max.trait_default, core.cmp.Ord.max.default, core.cmp.Ord.max_body,
    traits.TrieNodeEpoch.Insts.CoreCmpOrd, traits.TrieNodeEpoch.Insts.CoreCmpPartialOrdTrieNodeEpoch,
    core.cmp.PartialOrd.lt.trait_default, core.cmp.PartialOrd.lt.default, core.cmp.PartialOrd.lt_body,
    traits.TrieNodeEpoch.Insts.CoreCmpPartialOrdTrieNodeEpoch.partial_cmp, traits.TrieNodeEpoch.Insts.CoreCmpOrd.cmp,
    bind_ok, bind_tc_ok]
  split <;> simp

theorem branch_data_spec (a : Arena) (i : arena.node_arena.Index) (nod : Node) (j : arena.node_arena.Index)
    (B : BranchData) (hn : nodesView a i.val = some nod) (hj : branchIdxOf nod i = some j)
    (hB : nodesView a j.val = some (.Branch B)) : arena.branch_data a i = ok B := by
  simp [arena.branch_data, branch_idx_spec a i nod hn, hj, core.option.Option.expect, Result.ofOption,
    index_spec a j _ hB, branch_ref_branch]

theorem node_state_ref_plain (a : Arena) (i : arena.node_arena.Index) (nod : Node) (hn : nodesView a i.val = some nod)
    (hs : ∀ s, nod ≠ .Subtrie s) : arena.node_state_ref a i = ok (stateOf nod) := by
  rw [arena.node_state_ref]
  simp only [index_spec a i nod hn, bind_ok]
  cases nod <;> simp_all [arena.nodes.ArenaSparseNode.state_ref, stateOf]

theorem node_state_ref_subtrie (a : Arena) (i : arena.node_arena.Index) (s : arena.ArenaSparseSubtrie)
    (hn : nodesView a i.val = some (.Subtrie s)) :
    arena.node_state_ref a i = arena.node_state_ref s.arena s.root := by
  rw [arena.node_state_ref]
  simp only [index_spec a i _ hn, bind_ok]


theorem ref_of_cachedRef {t : ATrie} (hne : t ≠ .empty) {x : List U8} (h : cachedRef t = some x) :
    t.ref = .ok (model.toBytes x) := by
  unfold cachedRef at h
  cases t with
  | empty => exact absurd rfl hne
  | _ =>
    simp only at h
    split at h
    · rename_i b hb; simp only [Option.some.injEq] at h; subst h; rw [hb, toBytes_ofBytes]
    · simp at h

theorem subtreeAt_leaf {f : Nat} {a : Arena} {i : arena.node_arena.Index} {s : State} {v : alloc.vec.Vec U8}
    {k : nybbles.nibbles.Nibbles} {t : ATrie} (hn : nodesView a i.val = some (.Leaf s v k))
    (ht : subtreeAt f a i = some t) : t = .leaf k.nibbles (model.toBytes v.val) := by
  obtain ⟨f', rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht; rw [hn] at ht; simp at ht; exact ht.symm

theorem subtreeAt_subtrie {f : Nat} {a : Arena} {i : arena.node_arena.Index} {s : arena.ArenaSparseSubtrie}
    (hn : nodesView a i.val = some (.Subtrie s)) : subtreeAt (f + 1) a i = subtreeAt f s.arena s.root := by
  conv_lhs => unfold subtreeAt
  rw [hn]

theorem subtreeAt_ne_empty {f : Nat} {a : Arena} {i : arena.node_arena.Index} {nod : Node} {t : ATrie}
    (hn : nodesView a i.val = some nod) (he : ∀ st, nod ≠ .EmptyRoot st) (hs : ∀ s, nod ≠ .Subtrie s)
    (ht : subtreeAt f a i = some t) : t ≠ .empty := by
  obtain ⟨f', rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht; rw [hn] at ht
  rintro rfl
  cases nod with
  | EmptyRoot st => exact he st rfl
  | Subtrie s => exact hs s rfl
  | Branch b => simp [branchTree] at ht
  | Extension k c st =>
    cases c with
    | Blinded r => simp at ht
    | Revealed j =>
      simp only at ht
      split at ht <;> simp_all
  | _ => simp at ht

/-- A revealed child of the head's branch whose reference can be read: a leaf (encoded on the
spot), a cached branch or extension, or a subtrie whose root is cached. -/
def ChildOK (a : Arena) (c : arena.node_arena.Index) : Prop :=
  ∃ nod, nodesView a c.val = some nod ∧
    ((∃ s v k, nod = .Leaf s v k ∧ v.val.length < 2 ^ 30) ∨
     (∃ r ep, (nod matches .Branch _ | .Extension ..) ∧ stateOf nod = some (.Cached r ep)) ∨
     (∃ s rn r ep, nod = .Subtrie s ∧ nodesView s.arena s.root.val = some rn ∧ (∀ s', rn ≠ .Subtrie s') ∧
        (∀ st, rn ≠ .EmptyRoot st) ∧ stateOf rn = some (.Cached r ep) ∧ CacheOK s.arena))



theorem ChildOK.leaf_update {a a' : Arena} {i : arena.node_arena.Index} {s s' : State} {v : alloc.vec.Vec U8}
    {k : nybbles.nibbles.Nibbles} (hn : nodesView a i.val = some (.Leaf s v k))
    (hv : nodesView a' = Function.update (nodesView a) i.val (some (.Leaf s' v k)))
    {c : arena.node_arena.Index} (h : ChildOK a c) : ChildOK a' c := by
  obtain ⟨nod, hnd, hcase⟩ := h
  by_cases hci : c.val = i.val
  · rw [hci, hn] at hnd; cases hnd
    refine ⟨.Leaf s' v k, by rw [hv, hci]; simp, ?_⟩
    rcases hcase with ⟨s0, v0, k0, he, hl⟩ | ⟨r, ep, hm, -⟩ | ⟨s0, -, -, -, he, -⟩
    · cases he; exact Or.inl ⟨s', v, k, rfl, hl⟩
    · simp at hm
    · cases he
  · exact ⟨nod, by rw [hv, Function.update_of_ne hci]; exact hnd, hcase⟩

theorem NonLeavesSame.leaf_update {a a' : Arena} {i : arena.node_arena.Index} {s s' : State} {v : alloc.vec.Vec U8}
    {k : nybbles.nibbles.Nibbles} (hn : nodesView a i.val = some (.Leaf s v k))
    (hv : nodesView a' = Function.update (nodesView a) i.val (some (.Leaf s' v k))) : NonLeavesSame a a' := by
  intro j n hj hl
  by_cases hji : j = i.val
  · subst hji; rw [hn] at hj; cases hj; exact absurd rfl (hl _ _ _)
  · rw [hv, Function.update_of_ne hji]; exact hj

/-- encode_leaf inside the walk: pushes the leaf's reference and caches it, keeping the
walk invariants. -/
theorem encode_leaf_walk (a : Arena) (c : arena.node_arena.Index) (rb : alloc.vec.Vec U8)
    (buf : alloc.vec.Vec RlpNode) (new_epoch : traits.TrieNodeEpoch) (s : State) (v : alloc.vec.Vec U8)
    (k : nybbles.nibbles.Nibbles) (f : Nat) (t : ATrie)
    (hwf : Wf a) (hok : CacheOK a) (hn : nodesView a c.val = some (.Leaf s v k)) (ht : subtreeAt f a c = some t)
    (hbuf : buf.val.length < U32.max) (hv : v.val.length < 2 ^ 30) :
    ∃ r a' rb' buf' ep, arena.ArenaParallelSparseTrie.encode_leaf a c rb buf new_epoch = ok (a', rb', buf') ∧
      buf'.val = buf.val ++ [r] ∧ t.ref = .ok (model.toBytes r.bytes) ∧ SameShape a a' ∧ Wf a' ∧ CacheOK a' ∧
      NonLeavesSame a a' ∧ (∀ c', ChildOK a c' → ChildOK a' c') ∧
      nodesView a' c.val = some (.Leaf (.Cached r ep) v k) := by
  have htl := subtreeAt_leaf hn ht
  subst htl
  have hidx := index_spec a c _ hn
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a c _ hn
  unfold arena.ArenaParallelSparseTrie.encode_leaf
  cases s with
  | Cached c0 ep =>
    obtain ⟨w, hpush, hvv⟩ := push_ex buf c0 hbuf
    have hc := hok f c _ _ c0 ep ht hn rfl
    refine ⟨c0, a, rb, w, ep, ?_, hvv, ref_of_cachedRef (by simp) hc, SameShape.refl a, hwf, hok,
      NonLeavesSame.refl a, fun _ h => h, hn⟩
    simp [hidx, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, hpush]
  | Revealed =>
    obtain ⟨r, buf', hencode, href⟩ := leaf_rlp_spec k v hv
    obtain ⟨w, hpush, hvv⟩ := push_ex buf r hbuf
    have hn' : isFree (.Leaf (.Cached r traits.TrieNodeEpoch.UNMODIFIED) v k) = false := rfl
    obtain ⟨hwf', hview, -⟩ := hbackp _ hn' hwf
    have hss := index_mut_sameShape a c hn hback (.Leaf (.Cached r traits.TrieNodeEpoch.UNMODIFIED) v k) rfl
    have hr := leaf_ref_of_nodeRef href
    refine ⟨r, _, buf', w, traits.TrieNodeEpoch.UNMODIFIED, ?_, hvv, hr, hss, hwf',
      hok.update hss hview ?_, NonLeavesSame.leaf_update hn hview, fun _ h => ChildOK.leaf_update hn hview h,
      by rw [hview]; simp⟩
    · simp [hidx, alloc.vec.Vec.clear, hencode, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
        hback, arena.nodes.ArenaSparseNode.state_mut, hpush]
    · intro f' t' r' ep' ht' hst
      rw [subtreeAt_leaf hn ht']
      simp only [stateOf, Option.some.injEq, arena.nodes.ArenaSparseNodeState.Cached.injEq] at hst
      obtain ⟨rfl, -⟩ := hst
      exact cachedRef_of_ref (by simp) hr
  | Dirty =>
    obtain ⟨r, buf', hencode, href⟩ := leaf_rlp_spec k v hv
    obtain ⟨w, hpush, hvv⟩ := push_ex buf r hbuf
    have hn' : isFree (.Leaf (.Cached r new_epoch) v k) = false := rfl
    obtain ⟨hwf', hview, -⟩ := hbackp _ hn' hwf
    have hss := index_mut_sameShape a c hn hback (.Leaf (.Cached r new_epoch) v k) rfl
    have hr := leaf_ref_of_nodeRef href
    refine ⟨r, _, buf', w, new_epoch, ?_, hvv, hr, hss, hwf',
      hok.update hss hview ?_, NonLeavesSame.leaf_update hn hview, fun _ h => ChildOK.leaf_update hn hview h,
      by rw [hview]; simp⟩
    · simp [hidx, alloc.vec.Vec.clear, hencode, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
        hback, arena.nodes.ArenaSparseNode.state_mut, hpush]
    · intro f' t' r' ep' ht' hst
      rw [subtreeAt_leaf hn ht']
      simp only [stateOf, Option.some.injEq, arena.nodes.ArenaSparseNodeState.Cached.injEq] at hst
      obtain ⟨rfl, -⟩ := hst
      exact cachedRef_of_ref (by simp) hr


/-- The children references collected so far: one per dense position below `k`, each the reference
of the corresponding slot of the branch's denotation. -/
def RefsUpTo (B : BranchData) (ts : List ATrie) (buf : List RlpNode) (k : Nat) : Prop :=
  buf.length = k ∧ ∀ d, d < k → ∃ t r, ts[(setBits (maskOf B))[d]!]? = some t ∧ buf[d]? = some r ∧
    t.ref = .ok (model.toBytes r.bytes)

/-- The state of the children loop. -/
def ChildInv (a0 : Arena) (f : Nat) (head j : arena.node_arena.Index) (B : BranchData) (ts : List ATrie)
    (a : Arena) (buf : List RlpNode) (k : Nat) : Prop :=
  SameShape a0 a ∧ Wf a ∧ CacheOK a ∧ NonLeavesSame a0 a ∧ RefsUpTo B ts buf k ∧
    ∀ d c, d < (setBits (maskOf B)).length → (childrenOf B)[d]? = some c → c.val < TAG → ChildOK a c

theorem refs_snoc {B : BranchData} {ts : List ATrie} {buf buf' : List RlpNode} {k : Nat} {t : ATrie} {r : RlpNode}
    (hrefs : ∀ d, d < k → ∃ t r, ts[(setBits (maskOf B))[d]!]? = some t ∧ buf[d]? = some r ∧
      t.ref = .ok (model.toBytes r.bytes))
    (hbl : buf.length = k) (hk : k < (setBits (maskOf B)).length)
    (ht : ts[(setBits (maskOf B))[k]]? = some t) (hvv : buf' = buf ++ [r]) (hr : t.ref = .ok (model.toBytes r.bytes)) :
    RefsUpTo B ts buf' (k + 1) := by
  subst hvv
  refine ⟨by simp [hbl], fun d' hd' => ?_⟩
  rcases Nat.lt_or_ge d' k with h | h
  · obtain ⟨t', r', h1, h2, h3⟩ := hrefs d' h
    exact ⟨t', r', h1, by rw [List.getElem?_append_left (by omega)]; exact h2, h3⟩
  · have : d' = k := by omega
    subst this
    refine ⟨t, r, by rw [List.getElem!_eq_getElem?_getD, List.getElem?_eq_getElem hk]; simpa using ht,
      by rw [List.getElem?_append_right (by omega)]; simp [hbl], hr⟩

theorem children_spec (a0 : Arena) (f : Nat) (head j : arena.node_arena.Index) (nod : Node) (B : BranchData)
    (ts : List ATrie) (new_epoch : traits.TrieNodeEpoch) (it : arena.branch_child_idx.BranchChildIter)
    (rb : alloc.vec.Vec U8) (buf : alloc.vec.Vec RlpNode) (ep : traits.TrieNodeEpoch)
    (hwf : Wf a0) (hok : CacheOK a0) (hn : nodesView a0 head.val = some nod) (hnl : ∀ s v k, nod ≠ .Leaf s v k)
    (hj : branchIdxOf nod head = some j) (hB : nodesView a0 j.val = some (.Branch B))
    (hts : slotsTree f a0 B 16 0 = some ts) (hbuf : buf.val = [])
    (hchild : ∀ d c, d < (setBits (maskOf B)).length → (childrenOf B)[d]? = some c → c.val < TAG → ChildOK a0 c)
    (hit : IterAt it (maskOf B) 0) :
    arena.ArenaParallelSparseTrie.encode_dirty_branches_loop0_loop0 it a0 new_epoch rb buf head ep ⦃ fun r =>
      ChildInv a0 f head j B ts r.1 r.2.2.1.val (setBits (maskOf B)).length ⦄ := by
  unfold arena.ArenaParallelSparseTrie.encode_dirty_branches_loop0_loop0
  have hlen := children_len hts
  apply loop.spec_decr_nat (fun x => iterMeasure (maskOf B) x.1)
    (fun x => ∃ k, IterAt x.1 (maskOf B) k ∧ ChildInv a0 f head j B ts x.2.1 x.2.2.2.1.val k)
  · rintro ⟨it, a, rb, buf, ep⟩ ⟨k, hit, hss, hwf', hok', hnls, ⟨hbl, hrefs⟩, hch⟩
    simp only [uncurry_apply_pair]
    unfold arena.ArenaParallelSparseTrie.encode_dirty_branches_loop0_loop0.body
    simp only at hbl hrefs
    have hkle := hit.le
    rcases Nat.lt_or_ge k (setBits (maskOf B)).length with hk | hk
    · obtain ⟨d, nib, it', hnx, hd, hnib, hit'⟩ := iter_next_some hit hk
      have hmeas : iterMeasure (maskOf B) it' < iterMeasure (maskOf B) it := by
        rw [iterMeasure_eq hit', iterMeasure_eq hit]; omega
      have hnd' : nodesView a head.val = some nod := hnls head.val nod hn hnl
      have hB' : nodesView a j.val = some (.Branch B) := hnls j.val _ hB (by intro s v k h; cases h)
      have hbd := branch_data_spec a head nod j B hnd' hj hB'
      obtain ⟨c, hc⟩ : ∃ c, (childrenOf B)[k]? = some c := by
        cases h : (childrenOf B)[k]? with
        | none => rw [List.getElem?_eq_none_iff] at h; omega
        | some c => exact ⟨c, rfl⟩
      have hsv := smallvec_index_spec B.children d c (by rw [hd]; exact hc)
      obtain ⟨c', hc', hslot⟩ := slot_of_dense hts hk
      rw [hc] at hc'; cases hc'
      have hn16 := setBits_get_lt hk
      obtain ⟨hl16, -⟩ := slotsTree_get hts
      have hts_n : ∃ t, ts[(setBits (maskOf B))[k]]? = some t := ⟨_, List.getElem?_eq_getElem (by omega)⟩
      have hbuf16 : buf.val.length < U32.max := by rw [hbl]; have := setBits_length_le (maskOf B); simp [U32.max, U32.numBits]; omega
      simp only [hnx, bind_ok, uncurry_apply_pair, hbd, hsv, revealed_index_spec]
      by_cases hcb : TAG ≤ c.val
      · -- A blinded child: push the stored reference.
        rw [if_pos hcb] at hslot
        obtain ⟨t, ht⟩ := hts_n
        rw [ht] at hslot
        obtain ⟨r, hr, rfl⟩ : ∃ r, blindedView a0 (c.val - TAG) = some r ∧ blindedTree r = t := by
          cases h : blindedView a0 (c.val - TAG) with
          | none => rw [h] at hslot; simp at hslot
          | some r => rw [h] at hslot; simp at hslot; exact ⟨r, rfl, hslot.symm⟩
        have hr' : blindedView a (c.val - TAG) = some r := by rw [hss.blindedView_eq]; exact hr
        obtain ⟨v, hpush, hvv⟩ := push_ex buf r hbuf16
        simp only [hcb, ite_true, impl_blinded_spec a c r hcb hr', alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
          hpush, bind_ok, spec_ok]
        refine ⟨⟨k + 1, hit', hss, hwf', hok', hnls, ⟨by simp [hvv, hbl], fun d' hd' => ?_⟩, hch⟩, hmeas⟩
        rcases Nat.lt_or_ge d' k with h | h
        · obtain ⟨t', r', h1, h2, h3⟩ := hrefs d' h
          exact ⟨t', r', h1, by rw [hvv, List.getElem?_append_left (by omega)]; exact h2, h3⟩
        · have : d' = k := by omega
          subst this
          refine ⟨blindedTree r, r, by rw [List.getElem!_eq_getElem?_getD, List.getElem?_eq_getElem hk]; simpa using ht,
            by rw [hvv, List.getElem?_append_right (by omega)]; simp [hbl], by simp [ATrie.ref, blindedTree]; rfl⟩
      · -- A revealed child.
        rw [if_neg hcb] at hslot
        simp only [hcb, ite_false]
        obtain ⟨t, ht⟩ := hts_n
        rw [ht] at hslot
        obtain ⟨nc', hnc', hcase⟩ := hch k c hk hc (by omega)
        have hsub : subtreeAt f a c = some t := by rw [hss.subtreeAt_eq]; exact hslot.symm
        have hbl16 : buf.val.length < U32.max := hbuf16
        rcases hcase with ⟨s, v, kk, rfl, hv⟩ | ⟨r, ep', hm, hst⟩ | ⟨s, rn, r, ep', rfl, hrn, hrs, hre, hst, hokS⟩
        · -- A leaf child: encode it.
          obtain ⟨r, a', rb', buf', ep', hEnc, hvv, hr, hss', hwf'', hok'', hnls', hch', hn'⟩ :=
            encode_leaf_walk a c rb buf new_epoch s v kk f t hwf' hok' hnc' hsub hbl16 hv
          obtain ⟨m, hm⟩ := epoch_max_ok ep ep'
          simp only [index_spec a c _ hnc', bind_ok, hEnc, uncurry_apply_pair,
            node_state_ref_plain a' c _ hn' (by simp), stateOf, hm, spec_ok]
          exact ⟨⟨k + 1, hit', hss.trans hss', hwf'', hok'', hnls.trans hnls', refs_snoc hrefs hbl hk ht hvv hr,
            fun d c h1 h2 h3 => hch' _ (hch d c h1 h2 h3)⟩, hmeas⟩
        · -- A cached branch or extension child: push its cached reference.
          have hne := subtreeAt_ne_empty hnc' (by intro st h; subst h; simp at hm) (by intro s h; subst h; simp at hm) hsub
          have hr := ref_of_cachedRef hne (hok' f c t nc' r ep' hsub hnc' hst)
          obtain ⟨w, hpush, hvv⟩ := push_ex buf r hbl16
          obtain ⟨m, hm'⟩ := epoch_max_ok ep ep'
          have hsr := node_state_ref_plain a c nc' hnc' (by intro s h; subst h; simp at hm)
          rw [hst] at hsr
          cases nc' with
          | Branch b =>
            simp only [stateOf, Option.some.injEq] at hst
            simp only [index_spec a c _ hnc', bind_ok, hst, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
              hpush, uncurry_apply_pair, hsr, hm', spec_ok]
            exact ⟨⟨k + 1, hit', hss, hwf', hok', hnls, refs_snoc hrefs hbl hk ht hvv hr, hch⟩, hmeas⟩
          | Extension kk ch st =>
            simp only [stateOf, Option.some.injEq] at hst
            subst hst
            simp only [index_spec a c _ hnc', bind_ok, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
              hpush, uncurry_apply_pair, hsr, hm', spec_ok]
            exact ⟨⟨k + 1, hit', hss, hwf', hok', hnls, refs_snoc hrefs hbl hk ht hvv hr, hch⟩, hmeas⟩
          | _ => simp at hm
        · -- A subtrie child: push the cached reference of its root.
          obtain ⟨f', rfl⟩ := subtreeAt_pos hsub
          rw [subtreeAt_subtrie hnc'] at hsub
          have hne := subtreeAt_ne_empty hrn hre hrs hsub
          have hr := ref_of_cachedRef hne (hokS f' s.root t rn r ep' hsub hrn hst)
          obtain ⟨w, hpush, hvv⟩ := push_ex buf r hbl16
          obtain ⟨m, hm'⟩ := epoch_max_ok ep ep'
          have hsr := node_state_ref_plain s.arena s.root rn hrn hrs
          rw [hst] at hsr
          have hsr' := node_state_ref_subtrie a c s hnc'
          rw [hsr] at hsr'
          simp only [index_spec a c _ hnc', bind_ok, hsr, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
            hpush, uncurry_apply_pair, hsr', hm', spec_ok]
          exact ⟨⟨k + 1, hit', hss, hwf', hok', hnls, refs_snoc hrefs hbl hk ht hvv hr, hch⟩, hmeas⟩
    · obtain ⟨it', hnx⟩ := iter_next_none hit hk
      simp only [hnx, bind_ok, uncurry_apply_pair, spec_ok]
      have : k = (setBits (maskOf B)).length := by omega
      subst this
      exact ⟨hss, hwf', hok', hnls, ⟨hbl, hrefs⟩, hch⟩
  · exact ⟨0, hit, SameShape.refl a0, hwf, hok, NonLeavesSame.refl a0, ⟨by simp [hbuf], fun d hd => absurd hd (by omega)⟩, hchild⟩

end reth_trie_sparse.spec
