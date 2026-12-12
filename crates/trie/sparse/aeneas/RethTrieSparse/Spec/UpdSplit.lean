import RethTrieSparse.Spec.UpdNoChild
import RethTrieSparse.Spec.UpdShape

/-! # Leaf updates: splitting a leaf or an extension (`split_and_insert_leaf`) -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

theorem head_last_nibble_spec (c : Cursor) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hp : e.path_len.val ≤ c.path.nibbles.length) :
    arena.cursor.ArenaCursor.head_last_nibble c =
      ok (if h : e.path_len.val = 0 then none
        else some (model.nibbleU8 (c.path.nibbles[e.path_len.val - 1]'(by omega)))) := by
  unfold arena.cursor.ArenaCursor.head_last_nibble arena.cursor.ArenaCursor.head_path_len
  rw [head_entry_spec c e hl]
  simp only [bind_ok, lift]
  have hs := Usize.checked_sub_bv_spec (UScalar.cast UScalarTy.Usize e.path_len) 1#usize
  have hcv : (UScalar.cast UScalarTy.Usize e.path_len).val = e.path_len.val := u8_cast_usize_val _
  split at hs <;> rename_i z hz
  · rw [hz]
    obtain ⟨h1, h2, -⟩ := hs
    rw [hcv] at h1 h2
    have h1' : (1#usize : Usize).val = 1 := by simp
    rw [h1'] at h1 h2
    have hne : e.path_len.val ≠ 0 := by omega
    simp only [hne, _root_.dite_false, core.option.Option.map_some]
    show (do let m ← nybbles.nibbles.Nibbles.get_unchecked c.path z; ok (some m)) = _
    unfold nybbles.nibbles.Nibbles.get_unchecked
    rw [dif_pos (by omega)]
    simp [h2]
  · rw [hz]
    rw [hcv] at hs
    have h1' : (1#usize : Usize).val = 1 := by simp
    rw [h1'] at hs
    have he : e.path_len.val = 0 := by omega
    simp [he]




theorem usize_max_lt_size : Usize.max < UScalar.size UScalarTy.Usize := by
  simp [Usize.max, Usize.size]

theorem parent_spec (c : Cursor) :
    arena.cursor.ArenaCursor.parent c =
      ok (if c.stack.val.length < 2 then none else c.stack.val[c.stack.val.length - 2]?) := by
  unfold arena.cursor.ArenaCursor.parent
  have hlen : c.stack.val.length ≤ Usize.max := c.stack.property
  by_cases h : c.stack.val.length < 2
  · have : alloc.vec.Vec.len c.stack < 2#usize := by
      rw [UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using h
    simp [this, h]
  · have : ¬ alloc.vec.Vec.len c.stack < 2#usize := by
      rw [UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using h
    simp only [this, h, ite_false, lift, bind_ok]
    have hw : (Usize.wrapping_sub (alloc.vec.Vec.len c.stack) 2#usize).val = c.stack.val.length - 2 := by
      rw [Usize.wrapping_sub_val_eq, alloc.vec.Vec.len_val]
      have h2 : (2#usize : Usize).val = 2 := by simp
      have hS := usize_max_lt_size
      rw [h2]
      show (c.stack.val.length + (UScalar.size UScalarTy.Usize - 2)) % UScalar.size UScalarTy.Usize = _
      rw [show c.stack.val.length + (UScalar.size UScalarTy.Usize - 2) =
        (c.stack.val.length - 2) + UScalar.size UScalarTy.Usize by omega, Nat.add_mod_right,
        Nat.mod_eq_of_lt (by omega)]
    generalize Usize.wrapping_sub (alloc.vec.Vec.len c.stack) 2#usize = i at *
    have hlt : c.stack.val.length - 2 < c.stack.val.length := by omega
    simp only [alloc.vec.Vec.index, Slice.index_usize]
    have hg : c.stack.slice[i]? = some c.stack.val[c.stack.val.length - 2] := by
      simp only [Slice.getElem?_Usize_eq, hw]
      exact List.getElem?_eq_getElem hlt
    simp [hg, List.getElem?_eq_getElem hlt]


theorem replace_head_root (c : Cursor) (a : Arena) (root nb : arena.node_arena.Index) (e : Entry)
    (hst : c.stack.val = [e]) (hp : e.path_len.val ≤ c.path.nibbles.length) :
    ∃ c', arena.cursor.ArenaCursor.replace_head_index c a root nb = ok (c', a, nb) ∧
      c'.stack.val = [{ e with index := nb }] ∧ c'.path = c.path := by
  unfold arena.cursor.ArenaCursor.replace_head_index
  rw [head_last_nibble_spec c e (by simp [hst]) hp, bind_ok]
  simp only [lift, alloc.vec.Vec.deref_mut, bind_ok, uncurry_apply_pair]
  obtain ⟨back, hlm, hb⟩ := last_mut_concat c.stack.slice [] e (by rw [← hst]; rfl)
  rw [hlm, bind_ok]
  simp only [parent_spec]
  have hv : ({ slice := back (some { e with index := nb }) } : alloc.vec.Vec Entry).val = [{ e with index := nb }] := hb _
  simp [hv]


abbrev ChildVec := smallvec.SmallVec (Array arena.node_arena.BranchChild 16#usize) arena.node_arena.BranchChild

theorem replace_head_parent (c : Cursor) (a : Arena) (hwf : Wf a) (root nb : arena.node_arena.Index)
    (es : List Entry) (p e : Entry) (hst : c.stack.val = es ++ [p, e]) (hl : SLink a c.path.nibbles p e)
    (hnb : nb.val < TAG) :
    ∃ (c' : Cursor) (a' : Arena) (nod : Node) (j : arena.node_arena.Index) (B : BranchData) (x : Fin 16) (sv : ChildVec),
      arena.cursor.ArenaCursor.replace_head_index c a root nb = ok (c', a', root) ∧
      c'.stack.val = es ++ [p, { e with index := nb }] ∧ c'.path = c.path ∧
      nodesView a p.index.val = some nod ∧ branchIdxOf nod p.index = some j ∧
      nodesView a j.val = some (.Branch B) ∧
      c.path.nibbles[p.path_len.val + (shortKeyOf nod).length]? = some x ∧ (maskOf B).testBit x.val = true ∧
      (childrenOf B)[rank (maskOf B) x.val]? = some e.index ∧
      sv.items.val = (childrenOf B).set (rank (maskOf B) x.val) nb ∧
      Wf a' ∧ nodesView a' = Function.update (nodesView a) j.val (some (.Branch { B with children := sv })) ∧
      blindedView a' = blindedView a := by
  obtain ⟨nod, j, B, x, hn, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  obtain ⟨h1, h2⟩ := List.getElem?_eq_some_iff.mp hx
  have hp : e.path_len.val ≤ c.path.nibbles.length := by omega
  have hne : e.path_len.val ≠ 0 := by omega
  have hk : e.path_len.val - 1 = p.path_len.val + (shortKeyOf nod).length := by omega
  have hxe : c.path.nibbles[e.path_len.val - 1]'(by omega) = x := by
    simp only [hk, h2]
  unfold arena.cursor.ArenaCursor.replace_head_index
  rw [head_last_nibble_spec c e (by simp [hst]) hp, bind_ok]
  simp only [hne, _root_.dite_false, hxe, lift, alloc.vec.Vec.deref_mut, bind_ok, uncurry_apply_pair]
  obtain ⟨back, hlm, hb⟩ := last_mut_concat c.stack.slice (es ++ [p]) e (by
    rw [show c.stack.slice.val = c.stack.val from rfl, hst]; simp)
  simp only [hlm, bind_ok, uncurry_apply_pair, parent_spec]
  have hv : ({ slice := back (some { e with index := nb }) } : alloc.vec.Vec Entry).val =
      es ++ [p, { e with index := nb }] := by show (back _).val = _; rw [hb]; simp
  have hv2 : ¬ (es ++ [p, { e with index := nb }]).length < 2 := by simp
  have hv3 : (es ++ [p, { e with index := nb }])[(es ++ [p, { e with index := nb }]).length - 2]? = some p := by
    simp
  simp only [hv, hv2, hv3, ite_false, bind_ok, core.option.Option.expect, Result.ofOption,
    branch_idx_spec a p.index nod hn, hj]
  obtain ⟨imb, him, himp⟩ := index_mut_spec a j _ hB
  have hxv : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  obtain ⟨r, hr, hnew⟩ := branch_child_idx_new_spec B.state_mask (model.nibbleU8 x) (by rw [hxv]; exact x.isLt)
  rw [hxv] at hr hnew
  have htb' : B.state_mask.bits.val.testBit x.val = true := htb
  simp only [him, bind_ok, uncurry_apply_pair, arena.nodes.ArenaSparseNode.branch_mut, hnew, htb', ite_true, revealed_spec nb hnb]
  simp only [uncurry_apply_pair, bind_ok, smallvec.SmallVec.Insts.CoreOpsIndexIndexMutBranchChildIdxClause0_Item.index_mut, smallvec.SmallVec.as_mut_slice, arena.branch_child_idx.BranchChildIdx.get, Slice.index_mut_usize, Slice.index_usize]
  have hcr : (UScalar.cast UScalarTy.Usize r : Usize).val = rank (maskOf B) x.val := by
    rw [u8_cast_usize_val]; exact hr
  have hgi : B.children.items[UScalar.cast UScalarTy.Usize r]? = some e.index := by
    rw [Slice.getElem?_Usize_eq, hcr]; exact hch
  simp only [hgi]
  obtain ⟨hw', hv', hb'⟩ := himp (.Branch { B with children := { items := B.children.items.set (UScalar.cast UScalarTy.Usize r) nb } }) rfl hwf
  refine ⟨{ c with stack := { slice := back (some { e with index := nb }) } }, _, nod, j, B, x, { items := B.children.items.set (UScalar.cast UScalarTy.Usize r) nb }, by simp, hv, rfl,
    hn, hj, hB, hx, htb, hch, ?_, hw', hv', hb'⟩
  simp [childrenOf, hcr]


theorem rank_zero_mask (n : Nat) : rank 0 n = 0 := by simp [rank]

theorem rank_two_bits {lo hi : Nat} (h : lo < hi) (n : Nat) :
    rank (2 ^ lo ||| 2 ^ hi) n = (if lo < n then 1 else 0) + (if hi < n then 1 else 0) := by
  have h1 : (2 ^ lo).testBit hi = false := by rw [Nat.testBit_two_pow]; simp; omega
  rw [rank_or_pow h1]
  have h0 : (0 : Nat).testBit lo = false := by simp
  have := rank_or_pow h0 n
  rw [Nat.zero_or, rank_zero_mask] at this
  rw [this]; omega

theorem testBit_two_bits (lo hi n : Nat) : (2 ^ lo ||| 2 ^ hi).testBit n = (decide (n = lo) || decide (n = hi)) := by
  rw [testBit_or_pow, Nat.testBit_two_pow]
  by_cases h : n = lo
  · subst h; simp
  · simp [h, show ¬ lo = n from fun e => h e.symm]

theorem slots_two {f : Nat} {a : Arena} {B : BranchData} {lo hi : Fin 16} (hlh : lo.val < hi.val)
    (hm : maskOf B = 2 ^ lo.val ||| 2 ^ hi.val) {cl ch : arena.node_arena.BranchChild}
    (hc : childrenOf B = [cl, ch]) (hcl : cl.val < TAG) (hch : ch.val < TAG) {tl th : ATrie}
    (htl : subtreeAt f a cl = some tl) (hth : subtreeAt f a ch = some th) :
    slotsTree f a B 16 0 = some (((List.replicate 16 ATrie.empty).set lo.val tl).set hi.val th) := by
  apply slotsTree_of_get (by simp)
  intro i hi16
  simp only [Nat.zero_add, slotTree, hm, testBit_two_bits, rank_two_bits hlh, hc]
  by_cases h1 : i = lo.val
  · subst h1
    have : ¬ hi.val < lo.val := by omega
    simp [this, hcl, htl, show lo.val ≠ hi.val by omega]
  by_cases h2 : i = hi.val
  · subst h2
    simp [hlh, hch, hth, h1]
  · rw [List.getElem?_set_ne (Ne.symm h2), List.getElem?_set_ne (Ne.symm h1), List.getElem?_replicate_of_lt hi16]
    simp [h1, h2]


theorem insert_len (a : Arena) (hwf : Wf a) (node : Node) (idx : arena.node_arena.Index) (a' : Arena)
    (h : arena.node_arena.NodeArena.insert a node = ok (idx, a')) :
    a'.nodes.val.length ≤ a.nodes.val.length + 1 := by
  unfold arena.node_arena.NodeArena.insert at h
  rcases List.eq_nil_or_concat a.free.val with hnil | ⟨l, x, hlx⟩
  · simp only [pop_nil _ hnil, bind_ok] at h
    revert h
    cases arena.node_arena.Index.new a.nodes.len <;> simp
    cases hp : alloc.vec.Vec.push a.nodes node <;> simp
    intro _ h; subst h
    unfold alloc.vec.Vec.push at hp
    dsimp only at hp
    split_ifs at hp
    · simp at hp; subst hp; simp
    · simp at hp
  · obtain ⟨hl, hpop⟩ := pop_concat _ _ _ (by simpa using hlx)
    obtain ⟨u, hu, huv⟩ := Index.get_spec x
    have hxmem : x ∈ a.free.val := by simp [hlx]
    have hxfree := hwf.free_slot x hxmem
    have hxlt : u.val < a.nodes.val.length := by
      rw [huv]; exact (List.getElem?_eq_some_iff.mp hxfree).1
    simp [hpop, hu, index_mut_usize_eq' _ _ hxlt] at h
    obtain ⟨-, rfl⟩ := h
    simp


theorem index_mut_len (a : Arena) (idx : arena.node_arena.Index) (n : Node) (h0 : nodesView a idx.val = some n)
    (m : Node) (back : Node → Arena)
    (h : arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx = ok (m, back))
    (n' : Node) : (back n').nodes.val.length = a.nodes.val.length := by
  obtain ⟨hget, hnf⟩ := nodesView_some.mp h0
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hlt : u.val < a.nodes.val.length := by rw [huv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.nodes.val[u.val] = n := by
    have := (List.getElem?_eq_some_iff.mp hget).2; simp only [huv]; exact this
  have heq : arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
      ok (n, fun n' => (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u n') (a.free) (a.blinded) (a.blinded_free))) := by
    unfold arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut
    simp only [hu, bind_ok, index_mut_usize_eq _ _ hlt, hel]
    cases n <;> simp_all [isFree, massert]
  rw [heq] at h; simp at h; obtain ⟨-, rfl⟩ := h; simp

theorem remove_len (a : Arena) (hwf : Wf a) (idx : arena.node_arena.Index) (o : Option Node) (a' : Arena)
    (h : arena.node_arena.NodeArena.remove a idx = ok (o, a')) : a'.nodes.val.length = a.nodes.val.length := by
  obtain ⟨a2, h1, -, -, -, -, h2⟩ := remove_spec_len a idx hwf
  rw [h1] at h; simp at h; obtain ⟨-, rfl⟩ := h; exact h2


theorem head_index_spec (c : Cursor) (e : Entry) (h : c.stack.val.getLast? = some e) :
    arena.cursor.ArenaCursor.head_index c = ok e.index := by
  simp [arena.cursor.ArenaCursor.head_index, core.slice.Slice.last, alloc.vec.Vec.deref, h]

theorem commonPrefix_ne : ∀ (l l' : List (Fin 16)) (h1 : model.commonPrefix l l' < l.length)
    (h2 : model.commonPrefix l l' < l'.length), l[model.commonPrefix l l'] ≠ l'[model.commonPrefix l l']
  | [], _, h1, _ => by simp at h1
  | _ :: _, [], _, h2 => by simp [model.commonPrefix] at h2
  | x :: xs, y :: ys, h1, h2 => by
    by_cases hxy : x = y
    · have e : model.commonPrefix (x :: xs) (y :: ys) = model.commonPrefix xs ys + 1 := by
        simp [model.commonPrefix, hxy]
      simp only [e] at h1 h2 ⊢
      simpa using commonPrefix_ne xs ys (by simpa using h1) (by simpa using h2)
    · have e : model.commonPrefix (x :: xs) (y :: ys) = 0 := by simp [model.commonPrefix, hxy]
      simp only [e]; simpa using hxy


theorem split_tree {kk Q : List (Fin 16)} {d : Nat} (hd : model.commonPrefix Q kk = d) (hd1 : d < Q.length)
    (hd2 : d < kk.length) {te tOld : ATrie}
    (hR : (∃ v0, te = .leaf kk v0 ∧ tOld = .leaf (kk.drop (d + 1)) v0) ∨
      (∃ cc, te = .ext kk cc ∧ tOld = abstract.wrap (kk.drop (d + 1)) cc)) (v : ByteArray) :
    Upd te (abstract.wrap (Q.take d) (abstract.twoBranch kk[d] tOld Q[d] (.leaf (Q.drop (d + 1)) v))) Q v ∧
      (Canonical te → v.size ≠ 0 →
        Canonical (abstract.wrap (Q.take d) (abstract.twoBranch kk[d] tOld Q[d] (.leaf (Q.drop (d + 1)) v)))) := by
  obtain ⟨hpre, -, -⟩ := commonPrefix_spec Q kk
  rw [hd] at hpre
  have hne : kk[d] ≠ Q[d] := by
    have := commonPrefix_ne Q kk (by omega) (by omega)
    simp only [hd] at this; exact fun h => this h.symm
  have hk : Q.take d ++ kk[d] :: kk.drop (d + 1) = kk := by
    rw [hpre, List.getElem_cons_drop_succ_eq_drop]; exact List.take_append_drop d kk
  have hq : Q.take d ++ Q[d] :: Q.drop (d + 1) = Q := by
    rw [List.getElem_cons_drop_succ_eq_drop]; exact List.take_append_drop d Q
  have hcb : ∀ x, Canonical x → v.size ≠ 0 →
      Canonical (abstract.wrap (Q.take d) (abstract.twoBranch kk[d] x Q[d] (.leaf (Q.drop (d + 1)) v))) :=
    fun x hx hv => abstract.canonical_wrap (abstract.canonical_twoBranch hne hx (.leaf hv)) rfl
  rcases hR with ⟨v0, rfl, rfl⟩ | ⟨cc, rfl, rfl⟩
  · refine ⟨?_, fun hc hv => hcb _ ?_ hv⟩
    · have := abstract.upd_split_leaf (pre := Q.take d) (s0 := kk.drop (d + 1)) (s := Q.drop (d + 1)) hne v0 v
      rwa [hk, hq] at this
    · cases hc with | leaf h => exact .leaf h
  · refine ⟨?_, fun hc hv => hcb _ ?_ hv⟩
    · have := abstract.upd_split_ext (pre := Q.take d) (s0 := kk.drop (d + 1)) (s := Q.drop (d + 1)) hne cc v
      rwa [hk, hq] at this
    · cases hc with | ext _ hb hcc => exact abstract.canonical_wrap hcc hb


theorem slice_to_spec (fp : nybbles.nibbles.Nibbles) (K : Usize) (n : Nat) (hK : K.val = n)
    (hn : n ≤ fp.nibbles.length) :
    nybbles.nibbles.Nibbles.slice (core.ops.range.RangeTo.Insts.CoreOpsRangeRangeBounds Std.Usize) fp
      { «end» := K } = ok ⟨fp.nibbles.take n, by have := fp.length_le; simp; omega⟩ := by
  subst hK
  simp [nybbles.nibbles.Nibbles.slice,
    core.ops.range.RangeTo.Insts.CoreOpsRangeRangeBounds.start_bound,
    core.ops.range.RangeTo.Insts.CoreOpsRangeRangeBounds.end_bound, hn]

theorem from_nibble_spec (x : Fin 16) :
    alloy_trie.mask.TrieMask.from_nibble (model.nibbleU8 x) = ok (setBitIf zeroMask x.val x.isLt true) := by
  have hx : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  unfold alloy_trie.mask.TrieMask.from_nibble
  simp only [hx, x.isLt, _root_.dite_true]

theorem nibbleU8_lt (x y : Fin 16) : model.nibbleU8 x < model.nibbleU8 y ↔ x.val < y.val := by
  have hx : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  have hy : (model.nibbleU8 y).val = y.val := u8OfNat_val _ _
  rw [UScalar.lt_equiv, hx, hy]

theorem bitor_two_val (x y : Fin 16) :
    ∃ m, alloy_trie.mask.TrieMask.Insts.CoreOpsBitBitOrTrieMaskTrieMask.bitor (setBitIf zeroMask x.val x.isLt true)
      (setBitIf zeroMask y.val y.isLt true) = ok m ∧ m.bits.val = 2 ^ x.val ||| 2 ^ y.val := by
  refine ⟨_, rfl, ?_⟩
  have h1 := setBitIf_val zeroMask x.val x.isLt
  have h2 := setBitIf_val zeroMask y.val y.isLt
  have hz : zeroMask.bits.val = 0 := rfl
  show ((setBitIf zeroMask x.val x.isLt true).bits.bv ||| (setBitIf zeroMask y.val y.isLt true).bits.bv).toNat = _
  rw [BitVec.toNat_or]
  change (setBitIf zeroMask x.val x.isLt true).bits.val ||| (setBitIf zeroMask y.val y.isLt true).bits.val = _
  rw [h1, h2, hz, Nat.zero_or, Nat.zero_or]


theorem insert_bind {β : Type} (a : Arena) (node : Node) (hwf : Wf a) (hnf : isFree node = false)
    (hcap : a.nodes.val.length < TAG) {k : arena.node_arena.Index × Arena → Result β} {P : β → Prop}
    (h : ∀ idx a', Wf a' → idx.val < TAG → nodesView a idx.val = none →
      nodesView a' = Function.update (nodesView a) idx.val (some node) → blindedView a' = blindedView a →
      a'.nodes.val.length ≤ a.nodes.val.length + 1 → spec (k (idx, a')) P) :
    spec (Std.bind (arena.node_arena.NodeArena.insert a node) k) P := by
  obtain ⟨idx, a', hins, h1, h2, h3, h4, h5⟩ := insert_spec a node hwf hnf (Or.inr hcap)
  rw [hins, bind_ok]
  exact h idx a' h1 h2 h3 h4 h5 (insert_len a hwf node idx a' hins)


theorem subtreeAt_ne_none {f : Nat} {a : Arena} {i : arena.node_arena.Index} {t : ATrie}
    (h : subtreeAt f a i = some t) : nodesView a i.val ≠ none := by
  intro hn
  cases f with
  | zero => simp [subtreeAt] at h
  | succ f => simp [subtreeAt, hn] at h

theorem slotTree_withState (f : Nat) (a : Arena) (B : BranchData) (s : State) (n : Nat) :
    slotTree f a { B with state := s } n = slotTree f a B n := by
  rw [slotTree, slotTree]; rfl

theorem slotsTree_withState (f : Nat) (a : Arena) (B : BranchData) (s : State) :
    ∀ k n, slotsTree f a { B with state := s } k n = slotsTree f a B k n := by
  intro k
  induction k with
  | zero => intro n; simp [slotsTree]
  | succ k ih => intro n; simp only [slotsTree, ih, slotTree_withState]

theorem branchTree_withState (f : Nat) (a : Arena) (B : BranchData) (s : State) :
    branchTree f a { B with state := s } = branchTree f a B := by
  simp only [branchTree, slotsTree_withState]

theorem ext_tree {f : Nat} {a : Arena} {i : arena.node_arena.Index} {k : nybbles.nibbles.Nibbles}
    {ch : arena.node_arena.Index} {s : State} {te : ATrie}
    (hn : nodesView a i.val = some (.Extension k (.Revealed ch) s)) (htr : subtreeAt f a i = some te) :
    ∃ g B bt, f = g + 1 ∧ nodesView a ch.val = some (.Branch B) ∧ branchTree g a B = some bt ∧
      te = .ext k.nibbles bt := by
  cases f with
  | zero => simp [subtreeAt] at htr
  | succ g =>
    simp only [subtreeAt, hn] at htr
    cases hB : nodesView a ch.val with
    | none => simp [hB] at htr
    | some m =>
      cases m <;> simp [hB] at htr
      rename_i B
      obtain ⟨bt, h1, h2⟩ := htr
      exact ⟨g, B, bt, rfl, rfl, h1, h2.symm⟩

theorem desc_agree {a : Arena} (hok : SeekOK a) {f : Nat} {i : arena.node_arena.Index} {te : ATrie}
    (htr : subtreeAt f a i = some te) {k : nybbles.nibbles.Nibbles} {ch : arena.node_arena.Index} {s : State}
    (hn : nodesView a i.val = some (.Extension k (.Revealed ch) s)) {B : BranchData}
    (hB : nodesView a ch.val = some (.Branch B)) (a1 a'' : Arena)
    (hother : ∀ w, w ≠ i.val → w ≠ ch.val → nodesView a1 w = nodesView a w)
    (hag : ∀ w, Reach a i.val w → nodesView a1 w ≠ none → nodesView a'' w = nodesView a1 w) :
    ∀ c ∈ childrenOf B, c.val < TAG → AgreeFrom a a'' c.val := by
  intro c hc hcT j hj
  have hchc : ChildOf a ch.val c.val := Or.inr ⟨B, c, hB, hc, hcT, rfl⟩
  have hpc : ChildOf a i.val ch.val := Or.inl ⟨k, ch, s, hn, rfl⟩
  have htg : Relation.TransGen (ChildOf a) i.val j :=
    Relation.TransGen.head' hpc (Relation.ReflTransGen.head hchc hj)
  have hji : j ≠ i.val := by
    intro h; subst h; exact no_cycle hok f htr htg
  have hjch : j ≠ ch.val := by
    intro h; subst h
    obtain ⟨f', yi, t', hy, ht', -⟩ := transGen_pot hok (Relation.TransGen.single hpc) rfl htr
    exact no_cycle hok f' ht' (hy ▸ Relation.TransGen.head' hchc hj)
  obtain ⟨f', yi, t', hy, ht', -⟩ := transGen_pot hok htg rfl htr
  have hne : nodesView a j ≠ none := hy ▸ subtreeAt_ne_none ht'
  rw [hag j htg.to_reflTransGen (by rw [hother j hji hjch]; exact hne), hother j hji hjch]


theorem split_spec (a : Arena) (hwf : Wf a) (hok : SeekOK a) (c : Cursor) (root : arena.node_arena.Index)
    (e : Entry) (hl : c.stack.val.getLast? = some e) (Q : nybbles.nibbles.Nibbles) (value : Slice U8)
    (nod : Node) (hn : nodesView a e.index.val = some nod) (k : nybbles.nibbles.Nibbles)
    (hkind : (∃ s v0, nod = .Leaf s v0 k) ∨ (∃ ch s, nod = .Extension k (.Revealed ch) s))
    (hd1 : model.commonPrefix Q.nibbles k.nibbles < Q.nibbles.length)
    (hd2 : model.commonPrefix Q.nibbles k.nibbles < k.nibbles.length)
    (hcap : a.nodes.val.length + 3 ≤ TAG)
    {f : Nat} {te : ATrie} (htr : subtreeAt f a e.index = some te) (hv : value.val ≠ [])
    (Pr : Bool × Arena × Cursor × arena.node_arena.Index → Prop)
    (hk : ∀ a4 nb tn flag, Wf a4 → SplitShape a a4 e.index nb → blindedView a4 = blindedView a → nb.val < TAG →
        (∀ w, nodesView a4 w ≠ nodesView a w → Reach a e.index.val w ∨ nodesView a w = none) →
        (∀ a'', BlindedLe a a'' → (∀ w, (Reach a e.index.val w ∨ nodesView a w = none) →
          nodesView a'' w = nodesView a4 w) → ∃ g, subtreeAt g a'' nb = some tn) →
        Upd te tn Q.nibbles (model.toBytes value.val) → (Canonical te → Canonical tn) →
        spec (arena.cursor.ArenaCursor.replace_head_index c a4 root nb) (fun x => Pr (flag, x.2.1, x.1, x.2.2))) :
    spec (arena.ArenaParallelSparseTrie.split_and_insert_leaf a c root Q value) Pr := by
  have h64 := Q.length_le
  have hk64 := k.length_le
  obtain ⟨d, hd⟩ : ∃ d, model.commonPrefix Q.nibbles k.nibbles = d := ⟨_, rfl⟩
  rw [hd] at hd1 hd2
  have hdv : (⟨BitVec.ofNat _ d⟩ : Usize).val = d := usize_ofNat_val _ (by omega)
  have hd1v : (Usize.wrapping_add (⟨BitVec.ofNat _ d⟩ : Usize) 1#usize).val = d + 1 := by
    rw [Usize.wrapping_add_val_eq, hdv]
    have h1 : (1#usize : Usize).val = 1 := by simp
    rw [h1]; apply Nat.mod_eq_of_lt
    have hsz : 2 ^ 32 ≤ UScalar.size UScalarTy.Usize := by
      rw [UScalar.size_def]; rcases System.Platform.numBits_eq with h' | h' <;> simp [UScalarTy.numBits, h']
    omega
  have hsk : arena.nodes.ArenaSparseNode.short_key nod = ok (some k) := by
    rcases hkind with ⟨s, v0, rfl⟩ | ⟨ch, s, rfl⟩ <;> rfl
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a e.index nod hn
  unfold arena.ArenaParallelSparseTrie.split_and_insert_leaf
  simp only [nybbles.nibbles.Nibbles.common_prefix_length, hd]
  simp only [head_index_spec c e hl, index_spec a e.index nod hn, hsk, core.option.Option.expect, Result.ofOption,
    bind_ok, nybbles.nibbles.Nibbles.common_prefix_length, nybbles.nibbles.Nibbles.get_unchecked, hdv, hd2, hd1,
    _root_.dite_true, lift, slice_from_spec k _ (d + 1) hd1v (by omega), hback, core.mem.replace]
  simp only [hd, hdv, hd1v, hd2, _root_.dite_true, bind_ok, slice_from_spec k _ (d + 1) hd1v (by omega)]
  refine spec_bind (Pₘ := fun p : Arena × Bool => Wf p.1 ∧ A1Case a p.1 e.index.val ∧ blindedView p.1 = blindedView a ∧
      p.1.nodes.val.length = a.nodes.val.length ∧ (∀ w, nodesView p.1 w ≠ nodesView a w → Reach a e.index.val w) ∧
      (∃ m, nodesView p.1 e.index.val = some m) ∧ ∃ tOld,
      ((∃ v0, te = .leaf k.nibbles v0 ∧ tOld = .leaf (k.nibbles.drop (d + 1)) v0) ∨
        (∃ cc, te = .ext k.nibbles cc ∧ tOld = abstract.wrap (k.nibbles.drop (d + 1)) cc)) ∧
      ∀ a'', BlindedLe a a'' → (∀ w, Reach a e.index.val w → nodesView p.1 w ≠ none →
        nodesView a'' w = nodesView p.1 w) → ∃ g, subtreeAt g a'' e.index = some tOld) ?_ ?_
  · rcases hkind with ⟨s, v0, rfl⟩ | ⟨ch, s, rfl⟩
    · obtain ⟨hwfT, hvT, hblT⟩ := hbackp .TakenSubtrie rfl hwf
      have hnT : nodesView (back .TakenSubtrie) e.index.val = some .TakenSubtrie := by
        rw [hvT, Function.update_self]
      obtain ⟨back1, hb1, hb1p⟩ := index_mut_spec _ e.index _ hnT
      have hlenT := index_mut_len a e.index _ hn _ _ hback .TakenSubtrie
      obtain ⟨hwfA, hvA, hblA⟩ := hb1p (.Leaf .Dirty v0 ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩) rfl hwfT
      have hlenA := index_mut_len _ e.index _ hnT _ _ hb1
        (.Leaf .Dirty v0 ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩)
      rw [hvT, Function.update_idem] at hvA
      have htr' : te = .leaf k.nibbles (model.toBytes v0.val) := by
        cases f with
        | zero => simp [subtreeAt] at htr
        | succ f => simp only [subtreeAt, hn] at htr; exact (Option.some.inj htr).symm
      have hch : ∀ w, nodesView (back1 (.Leaf .Dirty v0 ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩)) w ≠
          nodesView a w → Reach a e.index.val w := by
        intro w hw; by_cases h : w = e.index.val
        · subst h; exact Relation.ReflTransGen.refl
        · rw [hvA, Function.update_of_ne h] at hw; exact absurd rfl hw
      have hfr : ∀ a'', BlindedLe a a'' → (∀ w, Reach a e.index.val w →
          nodesView (back1 (.Leaf .Dirty v0 ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩)) w ≠ none →
          nodesView a'' w = nodesView (back1 (.Leaf .Dirty v0 ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩)) w) →
          ∃ g, subtreeAt g a'' e.index = some (.leaf (k.nibbles.drop (d + 1)) (model.toBytes v0.val)) := by
        intro a'' _ hag
        refine ⟨1, ?_⟩
        have h := hag e.index.val Relation.ReflTransGen.refl (by rw [hvA, Function.update_self]; simp)
        rw [hvA, Function.update_self] at h
        simp only [subtreeAt, h]
      have hm : ∃ m, nodesView (back1 (.Leaf .Dirty v0 ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩)) e.index.val = some m :=
        ⟨_, by rw [hvA, Function.update_self]⟩
      have hA1 : A1Case a (back1 (.Leaf .Dirty v0 ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩)) e.index.val :=
        Or.inl ⟨s, v0, k, .Dirty, v0, _, hn, hvA⟩
      cases s <;> (simp only [bind_ok]; show spec (Std.bind _ _) _; rw [hb1, bind_ok]; show spec (ok _) _; rw [spec_ok]; exact ⟨hwfA, hA1, by rw [hblA, hblT], by rw [hlenA, hlenT], hch,
          hm, _, Or.inl ⟨_, htr', rfl⟩, hfr⟩)
    · obtain ⟨g, B, bt, rfl, hB, hbt, htr'⟩ := ext_tree hn htr
      have hchne : ch.val ≠ e.index.val := by intro h; rw [h, hn] at hB; cases hB
      obtain ⟨hwfT, hvT, hblT⟩ := hbackp .TakenSubtrie rfl hwf
      have hlenT := index_mut_len a e.index _ hn _ _ hback .TakenSubtrie
      have hnT : nodesView (back .TakenSubtrie) e.index.val = some .TakenSubtrie := by
        rw [hvT, Function.update_self]
      have hchT : nodesView (back .TakenSubtrie) ch.val = some (.Branch B) := by
        rw [hvT, Function.update_of_ne hchne, hB]
      have hpc : ChildOf a e.index.val ch.val := Or.inl ⟨k, ch, s, hn, rfl⟩
      simp only [nybbles.nibbles.Nibbles.is_empty, bind_ok]
      by_cases hemp : List.drop (d + 1) k.nibbles = []
      · simp only [hemp, List.isEmpty_nil, ite_true, bind_ok]
        obtain ⟨a4, hrem, hwf4, hv4, hbl4, -, hlen4⟩ := remove_spec_len (back .TakenSubtrie) ch hwfT
        rw [hchT] at hrem
        have hn4 : nodesView a4 e.index.val = some .TakenSubtrie := by
          rw [hv4, Function.update_of_ne hchne.symm, hnT]
        obtain ⟨back1, hb1, hb1p⟩ := index_mut_spec a4 e.index _ hn4
        obtain ⟨hwf5, hv5, hbl5⟩ := hb1p (.Branch B) rfl hwf4
        have hlen5 := index_mut_len a4 e.index _ hn4 _ _ hb1 (.Branch B)
        have hn5 : nodesView (back1 (.Branch B)) e.index.val = some (.Branch B) := by rw [hv5, Function.update_self]
        obtain ⟨back2, hb2, hb2p⟩ := index_mut_spec _ e.index _ hn5
        obtain ⟨st, hst⟩ := state_mut_spec (.Branch B) (Or.inl ⟨B, rfl⟩)
        obtain ⟨hwf6, hv6, hbl6⟩ := hb2p (withState (.Branch B) .Dirty) rfl hwf5
        have hlen6 := index_mut_len _ e.index _ hn5 _ _ hb2 (withState (.Branch B) .Dirty)
        have hFe : nodesView (back2 (withState (.Branch B) .Dirty)) e.index.val =
            some (withState (.Branch B) .Dirty) := by rw [hv6, Function.update_self]
        have hFrest : ∀ w, w ≠ e.index.val → w ≠ ch.val →
            nodesView (back2 (withState (.Branch B) .Dirty)) w = nodesView a w := by
          intro w h1 h2
          rw [hv6, Function.update_of_ne h1, hv5, Function.update_of_ne h1, hv4, Function.update_of_ne h2, hvT,
            Function.update_of_ne h1]
        simp only [hrem, bind_ok]
        show spec (Std.bind (Std.bind (ok (arena.nodes.ArenaSparseNode.Branch B)) _) _) _
        rw [bind_ok]
        rw [hb1, bind_ok]
        show spec (Std.bind (Std.bind _ _) _) _
        rw [hb2, bind_ok]
        show spec (Std.bind (Std.bind _ _) _) _
        rw [hst, bind_ok]
        show spec (Std.bind (ok _) _) _
        rw [bind_ok]
        show spec (ok _) _
        rw [spec_ok]
        refine ⟨hwf6, ?_, by rw [hbl6, hbl5, hbl4, hblT], by rw [hlen6, hlen5, hlen4, hlenT], ?_, ⟨_, hFe⟩, bt,
          Or.inr ⟨bt, htr', by simp [abstract.wrap]⟩, ?_⟩
        · refine Or.inr (Or.inr ⟨k, ch, s, B, hn, hB, funext fun w => ?_⟩)
          by_cases h1 : w = e.index.val
          · subst h1; rw [hFe, Function.update_self]
          by_cases h2 : w = ch.val
          · subst h2
            simp only [hv6, hv5, hv4, Function.update_of_ne h1, Function.update_self]
          · rw [Function.update_of_ne h1, Function.update_of_ne h2, hFrest w h1 h2]
        · intro w hw
          by_cases h1 : w = e.index.val
          · subst h1; exact Relation.ReflTransGen.refl
          by_cases h2 : w = ch.val
          · subst h2; exact Relation.ReflTransGen.single hpc
          exact absurd (hFrest w h1 h2) hw
        · intro a'' hb hag
          have h := hag e.index.val Relation.ReflTransGen.refl (by rw [hFe]; simp)
          rw [hFe] at h
          refine ⟨g + 1, ?_⟩
          simp only [subtreeAt, h, withState, branchTree_withState]
          exact branchTree_frame (frameP hb g) hb (desc_agree hok htr hn hB _ a'' hFrest hag) hbt
      · have hie : (List.drop (d + 1) k.nibbles).isEmpty = false := by simpa using hemp
        simp only [hie, Bool.false_eq_true, ite_false, bind_ok]
        obtain ⟨back1, hb1, hb1p⟩ := index_mut_spec _ e.index _ hnT
        obtain ⟨hwf5, hv5, hbl5⟩ := hb1p (.Extension ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩ (.Revealed ch) .Dirty) rfl hwfT
        have hlen5 := index_mut_len _ e.index _ hnT _ _ hb1 (.Extension ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩ (.Revealed ch) .Dirty)
        have hn5 : nodesView (back1 (.Extension ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩ (.Revealed ch) .Dirty)) ch.val = some (.Branch B) := by
          rw [hv5, Function.update_of_ne hchne, hchT]
        obtain ⟨back2, hb2, hb2p⟩ := index_mut_spec _ ch _ hn5
        obtain ⟨st, hst⟩ := state_mut_spec (.Branch B) (Or.inl ⟨B, rfl⟩)
        obtain ⟨hwf6, hv6, hbl6⟩ := hb2p (withState (.Branch B) .Dirty) rfl hwf5
        have hlen6 := index_mut_len _ ch _ hn5 _ _ hb2 (withState (.Branch B) .Dirty)
        have hFe : nodesView (back2 (withState (.Branch B) .Dirty)) e.index.val = some (.Extension ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩ (.Revealed ch) .Dirty) := by
          rw [hv6, Function.update_of_ne hchne.symm, hv5, Function.update_self]
        have hFch : nodesView (back2 (withState (.Branch B) .Dirty)) ch.val =
            some (withState (.Branch B) .Dirty) := by rw [hv6, Function.update_self]
        have hFrest : ∀ w, w ≠ e.index.val → w ≠ ch.val →
            nodesView (back2 (withState (.Branch B) .Dirty)) w = nodesView a w := by
          intro w h1 h2
          rw [hv6, Function.update_of_ne h2, hv5, Function.update_of_ne h1, hvT, Function.update_of_ne h1]
        rw [hb1, bind_ok]
        show spec (Std.bind (Std.bind _ _) _) _
        rw [hb2, bind_ok]
        show spec (Std.bind (Std.bind _ _) _) _
        rw [hst, bind_ok]
        show spec (Std.bind (ok _) _) _
        rw [bind_ok]
        show spec (ok _) _
        rw [spec_ok]
        refine ⟨hwf6, ?_, by rw [hbl6, hbl5, hblT], by rw [hlen6, hlen5, hlenT], ?_, ⟨_, hFe⟩,
          .ext (List.drop (d + 1) k.nibbles) bt, Or.inr ⟨bt, htr', by simp [abstract.wrap, hemp]⟩, ?_⟩
        · refine Or.inr (Or.inl ⟨k, ch, s, B, ⟨List.drop (d + 1) k.nibbles, by simp; omega⟩, .Dirty, hn, hB, hemp,
            funext fun w => ?_⟩)
          by_cases h2 : w = ch.val
          · subst h2; rw [hFch, Function.update_self]
          by_cases h1 : w = e.index.val
          · subst h1; rw [hFe, Function.update_of_ne h2, Function.update_self]
          · rw [Function.update_of_ne h2, Function.update_of_ne h1, hFrest w h1 h2]
        · intro w hw
          by_cases h1 : w = e.index.val
          · subst h1; exact Relation.ReflTransGen.refl
          by_cases h2 : w = ch.val
          · subst h2; exact Relation.ReflTransGen.single hpc
          exact absurd (hFrest w h1 h2) hw
        · intro a'' hb hag
          have h1 := hag e.index.val Relation.ReflTransGen.refl (by rw [hFe]; simp)
          rw [hFe] at h1
          have h2 := hag ch.val (Relation.ReflTransGen.single hpc) (by rw [hFch]; simp)
          rw [hFch] at h2
          refine ⟨g + 1, ?_⟩
          simp only [subtreeAt, h1, h2, withState, branchTree_withState]
          rw [branchTree_frame (frameP hb g) hb (desc_agree hok htr hn hB _ a'' hFrest hag) hbt]; rfl
  rintro ⟨a1, flag⟩ ⟨hwf1, hA1, hbl1, hlen1, hch1, ⟨m1, hm1⟩, tOld, hR, hfr1⟩
  change a1.nodes.val.length = a.nodes.val.length at hlen1
  have heT : e.index.val < TAG := by
    have := (List.getElem?_eq_some_iff.mp (nodesView_some.mp hn).1).1; omega
  simp only [slice_to_spec Q _ d hdv (by omega), bind_ok, hd1, _root_.dite_true,
    slice_from_spec Q _ (d + 1) hd1v (by omega)]
  apply spec_bind (alloc.slice.Slice.to_vec_spec _ value (fun x _ => rfl))
  intro v2 hv2
  apply insert_bind (a := a1) (hwf := hwf1) (hnf := rfl) (hcap := by omega)
  intro z1 a2 hwf2 hz1T hz1free hview2 hbl2 hlen2
  have hne : k.nibbles[d] ≠ Q.nibbles[d] := by
    have := commonPrefix_ne Q.nibbles k.nibbles (by omega) (by omega)
    simp only [hd] at this; exact fun h => this h.symm
  obtain ⟨lo, cl, hi, chh, hif, hlh, hsel⟩ : ∃ lo cl hi chh,
      (if model.nibbleU8 k.nibbles[d] < model.nibbleU8 Q.nibbles[d] then
          ok (model.nibbleU8 k.nibbles[d], e.index, model.nibbleU8 Q.nibbles[d], z1)
        else ok (model.nibbleU8 Q.nibbles[d], z1, model.nibbleU8 k.nibbles[d], e.index) :
          Result (U8 × arena.node_arena.Index × U8 × arena.node_arena.Index)) =
        ok (model.nibbleU8 lo, cl, model.nibbleU8 hi, chh) ∧ lo.val < hi.val ∧
      ((cl = e.index ∧ chh = z1 ∧ lo = k.nibbles[d] ∧ hi = Q.nibbles[d]) ∨
        (cl = z1 ∧ chh = e.index ∧ lo = Q.nibbles[d] ∧ hi = k.nibbles[d])) := by
    by_cases hlt : k.nibbles[d].val < Q.nibbles[d].val
    · exact ⟨_, _, _, _, if_pos ((nibbleU8_lt _ _).mpr hlt), hlt, Or.inl ⟨rfl, rfl, rfl, rfl⟩⟩
    · have hlt' : Q.nibbles[d].val < k.nibbles[d].val := by
        have : k.nibbles[d].val ≠ Q.nibbles[d].val := fun h => hne (Fin.ext h)
        omega
      exact ⟨_, _, _, _, if_neg (fun h => hlt ((nibbleU8_lt _ _).mp h)), hlt', Or.inr ⟨rfl, rfl, rfl, rfl⟩⟩
  have hclT : cl.val < TAG := by rcases hsel with ⟨rfl, -⟩ | ⟨rfl, -⟩ <;> assumption
  have hchT : chh.val < TAG := by rcases hsel with ⟨-, rfl, -⟩ | ⟨-, rfl, -⟩ <;> assumption
  obtain ⟨sm, hsm, hsmv⟩ := bitor_two_val lo hi
  show spec (Std.bind _ _) _
  rw [hif, bind_ok]
  show spec (Std.bind _ _) _
  simp only [hif, bind_ok, from_nibble_spec, hsm, smallvec.SmallVec.new, revealed_spec cl hclT,
    revealed_spec chh hchT, smallvec.SmallVec.push, reth_trie_common.trie.BranchNodeMasks.Insts.CoreDefaultDefault.default]
  have hmx : 2 < Usize.max := by
    scalar_tac
  rw [dif_pos (by simpa using (by omega : 0 < Usize.max)), bind_ok, dif_pos (by simpa using (by omega : 1 < Usize.max)), bind_ok]
  apply insert_bind (node := .Branch ⟨.Dirty, ⟨Slice.from [cl, chh] (by simp; omega)⟩, sm, ⟨zeroMask, zeroMask⟩⟩)
    (a := a2) (hwf := hwf2) (hnf := rfl) (hcap := by omega)
  intro z2 a3 hwf3 hz2T hz2free hview3 hbl3 hlen3
  show spec (Std.bind _ _) _
  simp only [nybbles.nibbles.Nibbles.is_empty, bind_ok]
  -- facts about the fresh nodes
  have hz1e : z1.val ≠ e.index.val := by intro h; rw [h, hm1] at hz1free; cases hz1free
  have hz21 : z2.val ≠ z1.val := by intro h; rw [h, hview2, Function.update_self] at hz2free; cases hz2free
  have hz2a1 : nodesView a1 z2.val = none := by rw [hview2, Function.update_of_ne hz21] at hz2free; exact hz2free
  have hz2e : z2.val ≠ e.index.val := by intro h; rw [h, hm1] at hz2a1; cases hz2a1
  have hfresh : ∀ w, nodesView a1 w = none → Reach a e.index.val w ∨ nodesView a w = none := by
    intro w hw
    by_cases hw' : nodesView a w = none
    · exact Or.inr hw'
    · exact Or.inl (hch1 w (by rw [hw]; exact fun h => hw' h.symm))
  have hchg : ∀ a4 : Arena, (∀ w, nodesView a4 w ≠ nodesView a1 w → nodesView a1 w = none) →
      ∀ w, nodesView a4 w ≠ nodesView a w → Reach a e.index.val w ∨ nodesView a w = none := by
    intro a4 h4 w hw
    by_cases h1 : nodesView a1 w = none
    · exact hfresh w h1
    · have : nodesView a4 w = nodesView a1 w := by by_contra hc; exact h1 (h4 w hc)
      exact Or.inl (hch1 w (by rw [← this]; exact hw))
  have hview3' : ∀ w, w ≠ z1.val → w ≠ z2.val → nodesView a3 w = nodesView a1 w := by
    intro w h1 h2; rw [hview3, hview2, Function.update_of_ne h2, Function.update_of_ne h1]
  have hchg3 : ∀ w, nodesView a3 w ≠ nodesView a1 w → nodesView a1 w = none := by
    intro w hw
    by_cases h1 : w = z1.val
    · subst h1; exact hz1free
    by_cases h2 : w = z2.val
    · subst h2; exact hz2a1
    exact absurd (hview3' w h1 h2) hw
  have hbl3a : blindedView a3 = blindedView a := by rw [hbl3, hbl2, hbl1]
  set tb := abstract.twoBranch k.nibbles[d] tOld Q.nibbles[d] (.leaf (Q.nibbles.drop (d + 1)) (model.toBytes value.val))
    with htb
  have hB'' : ∀ a'', BlindedLe a a'' → (∀ w, nodesView a3 w ≠ none → (Reach a e.index.val w ∨ nodesView a w = none) →
      nodesView a'' w = nodesView a3 w) → ∃ g, nodesView a'' z2.val = some (.Branch
        ⟨.Dirty, ⟨Slice.from [cl, chh] (by simp; omega)⟩, sm, ⟨zeroMask, zeroMask⟩⟩) ∧
        branchTree g a'' ⟨.Dirty, ⟨Slice.from [cl, chh] (by simp; omega)⟩, sm, ⟨zeroMask, zeroMask⟩⟩ = some tb := by
    intro a'' hb hag
    have h1 : ∀ w, Reach a e.index.val w → nodesView a1 w ≠ none → nodesView a'' w = nodesView a1 w := by
      intro w hw hne1
      have hw1 : w ≠ z1.val := fun h => hne1 (h ▸ hz1free)
      have hw2 : w ≠ z2.val := fun h => hne1 (h ▸ hz2a1)
      rw [hag w (by rw [hview3' w hw1 hw2]; exact hne1) (Or.inl hw), hview3' w hw1 hw2]
    obtain ⟨g1, hg1⟩ := hfr1 a'' hb h1
    have hz1'' : nodesView a'' z1.val = some (.Leaf .Dirty v2 ⟨Q.nibbles.drop (d + 1), by simp; omega⟩) := by
      rw [hag z1.val (by rw [hview3, Function.update_of_ne hz21.symm, hview2]; simp) (hfresh _ hz1free),
        hview3, Function.update_of_ne hz21.symm, hview2, Function.update_self]
    have hz2'' := hag z2.val (by rw [hview3]; simp) (hfresh _ hz2a1)
    rw [hview3, Function.update_self] at hz2''
    refine ⟨g1 + 1, hz2'', ?_⟩
    have hl1 : subtreeAt (g1 + 1) a'' z1 = some (.leaf (Q.nibbles.drop (d + 1)) (model.toBytes value.val)) := by
      unfold subtreeAt; rw [hz1'']; simp [hv2]; rfl
    have he1 : subtreeAt (g1 + 1) a'' e.index = some tOld := subtreeAt_succ hg1
    simp only [branchTree]
    have hmB : maskOf (⟨.Dirty, ⟨Slice.from [cl, chh] (by simp; omega)⟩, sm, ⟨zeroMask, zeroMask⟩⟩ : BranchData) =
        2 ^ lo.val ||| 2 ^ hi.val := hsmv
    rcases hsel with ⟨rfl, rfl, rfl, rfl⟩ | ⟨rfl, rfl, rfl, rfl⟩
    · rw [slots_two hlh hmB rfl hclT hchT he1 hl1]; rfl
    · rw [slots_two hlh hmB rfl hclT hchT hl1 he1, htb]
      simp only [Option.map_some, abstract.twoBranch]
      rw [List.set_comm _ _ (by omega)]
  have hNBc : ∀ hp, childrenOf (⟨.Dirty, ⟨Slice.from [cl, chh] hp⟩, sm, ⟨zeroMask, zeroMask⟩⟩ : BranchData) = [e.index, z1] ∨
      childrenOf (⟨.Dirty, ⟨Slice.from [cl, chh] hp⟩, sm, ⟨zeroMask, zeroMask⟩⟩ : BranchData) = [z1, e.index] := by
    intro hp; rcases hsel with ⟨rfl, rfl, -, -⟩ | ⟨rfl, rfl, -, -⟩
    · exact Or.inl rfl
    · exact Or.inr rfl
  have hpop : popcount16 sm.bits.val = 2 := by rw [hsmv]; exact popcount16_two hlh
  have hsplit := split_tree hd hd1 hd2 hR (model.toBytes value.val)
  have hvs : (model.toBytes value.val).size ≠ 0 := by
    intro h; apply hv; simpa [ByteArray.size, model.toBytes] using h
  by_cases hd0 : d = 0
  · have hem : (List.take d Q.nibbles).isEmpty = true := by simp [hd0]
    rw [if_pos hem, bind_ok]
    show spec (Std.bind _ _) _
    have htn : abstract.wrap (Q.nibbles.take d) tb = tb := by simp [abstract.wrap, hd0]
    rw [htn] at hsplit
    apply spec_bind (hk a3 z2 tb flag hwf3
      ⟨a1, z1, z2, _, _, hA1, hz1free, hz2a1, hz21.symm, hz1T, hz2T, ⟨_, _, _, rfl⟩, hNBc _, hpop,
        Or.inl ⟨rfl, by rw [hview3, hview2]⟩⟩ hbl3a hz2T (hchg a3 hchg3) ?_ hsplit.1 (fun hc => hsplit.2 hc hvs))
    · rintro ⟨c1, a5, r1⟩ hx; show spec (ok _) _; rw [spec_ok]; exact hx
    · intro a'' hb hag
      obtain ⟨g, h1, h2⟩ := hB'' a'' hb (fun w _ hw => hag w hw)
      exact ⟨g + 1, by unfold subtreeAt; rw [h1]; exact h2⟩
  · have hem : (List.take d Q.nibbles).isEmpty = false := by
      cases h : List.take d Q.nibbles with
      | nil =>
        simp only [List.take_eq_nil_iff] at h
        rcases h with h | h
        · exact absurd h hd0
        · rw [h] at hd1; simp at hd1
      | cons => rfl
    rw [if_neg (by simp [hem])]
    have hc3 : a3.nodes.val.length < TAG := by
      have h := Nat.le_trans hlen3 (Nat.add_le_add_right hlen2 1)
      exact Nat.lt_of_le_of_lt h (by omega)
    obtain ⟨z3, a5, hins3, hwf5, hz3T, hz3free, hview5, hbl5⟩ := insert_spec a3
      (.Extension ⟨Q.nibbles.take d, by simp; omega⟩ (.Revealed z2) .Dirty) hwf3 rfl (Or.inr hc3)
    apply spec_bind (Pₘ := fun p : Arena × arena.node_arena.Index => p = (a5, z3))
    · rw [hins3, bind_ok]; exact (spec_ok _).mpr rfl
    rintro ⟨a5x, z3x⟩ heq
    simp only [Prod.mk.injEq] at heq; obtain ⟨h1, h2⟩ := heq; rw [h1, h2]
    show spec (Std.bind _ _) _
    have hz31 : z3.val ≠ z1.val := by intro h; rw [h, hview3, Function.update_of_ne hz21.symm, hview2] at hz3free; simp at hz3free
    have hz32 : z3.val ≠ z2.val := by intro h; rw [h, hview3] at hz3free; simp at hz3free
    have hz3a1 : nodesView a1 z3.val = none := by rw [← hview3' _ hz31 hz32]; exact hz3free
    have hchg5 : ∀ w, nodesView a5 w ≠ nodesView a1 w → nodesView a1 w = none := by
      intro w hw
      by_cases h3 : w = z3.val
      · subst h3; exact hz3a1
      · rw [hview5, Function.update_of_ne h3] at hw; exact hchg3 w hw
    have hne0 : Q.nibbles.take d ≠ [] := by intro h; simp [h] at hem
    have htn : abstract.wrap (Q.nibbles.take d) tb = .ext (Q.nibbles.take d) tb := by simp [abstract.wrap, hne0]
    rw [htn] at hsplit
    apply spec_bind (hk a5 z3 (.ext (Q.nibbles.take d) tb) flag hwf5
      ⟨a1, z1, z2, _, _, hA1, hz1free, hz2a1, hz21.symm, hz1T, hz2T, ⟨_, _, _, rfl⟩, hNBc _, hpop,
        Or.inr ⟨_, _, hne0, hz3a1, hz31, hz32, by rw [hview5, hview3, hview2]⟩⟩ (by rw [hbl5, hbl3a]) hz3T (hchg a5 hchg5) ?_ hsplit.1
      (fun hc => hsplit.2 hc hvs))
    · rintro ⟨c1, a6, r1⟩ hx; show spec (ok _) _; rw [spec_ok]; exact hx
    · intro a'' hb hag
      obtain ⟨g, h1, h2⟩ := hB'' a'' hb (fun w hw3 hw => by
        have h3 : w ≠ z3.val := fun h => hw3 (h ▸ hz3free)
        rw [hag w hw, hview5, Function.update_of_ne h3])
      have hz3'' := hag z3.val (hfresh _ hz3a1)
      rw [hview5, Function.update_self] at hz3''
      refine ⟨g + 1, ?_⟩
      unfold subtreeAt; rw [hz3'']; simp only; rw [h1]; simp only [h2, Option.map_some, htn]

end reth_trie_sparse.spec
