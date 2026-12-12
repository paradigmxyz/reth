import RethTrieSparse.Spec.DelLift

/-! # Seek results for deletion

A miss really is absence, and a hit under a two-child branch does not request a sibling
proof in a fully revealed trie. Popping a found leaf preserves the update invariant. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

theorem SInv.head_le {a : Arena} {root base P st} (h : SInv a root base P st) {e : Entry}
    (hl : st.getLast? = some e) : e.path_len.val ≤ P.length := by
  obtain ⟨es, rfl⟩ := List.getLast?_eq_some_iff.mp hl
  cases es with
  | nil =>
    obtain ⟨r, rest, h0, -, hp⟩ := h.bottom
    simp at h0; obtain ⟨rfl, -⟩ := h0
    rw [hp]; exact h.base_le
  | cons r l => exact SChain.last_pl_le l r h.chain

theorem seek_miss_head {a : Arena} {e : Entry} {P : List (Fin 16)} {f t} {res : arena.cursor.SeekResult}
    (hout : SeekOut a P res e) (hmiss : res = .EmptyRoot ∨ res = .Diverged ∨ ∃ x, res = .NoChild x)
    (hok : SeekOK a) (ht : subtreeAt f a e.index = some t) (hc : Canonical t)
    (hk : KeysLen t (P.length - e.path_len.val)) (hle : e.path_len.val ≤ P.length) :
    Del t t (P.drop e.path_len.val) := by
  apply del_miss
  intro w hw
  rcases hmiss with rfl | rfl | ⟨nib, rfl⟩
  · obtain ⟨s, hn⟩ := hout
    obtain ⟨g, rfl⟩ := subtreeAt_pos ht
    simp [subtreeAt, hn] at ht; subst t; cases hc
  · obtain ⟨n, hn, hcase⟩ := hout
    rcases hcase with ⟨s, v, k, rfl, hne⟩ | ⟨k, ch, s, rfl, hne⟩ | ⟨hkind, hgeq, -⟩
    · rw [subtreeAt_leaf hn ht] at hw
      simp only [ATrie.entries, List.mem_singleton, Prod.mk.injEq] at hw; exact hne hw.1.symm
    · cases ch with
      | Blinded r => exact canon_not_extBlinded ht hc _ _ _ hn
      | Revealed j =>
        obtain ⟨_, _, _, -, -, -, he⟩ := ext_tree hn ht
        rw [he] at hw
        obtain ⟨p, hp, -⟩ := (abstract.mem_ext_iff _ _ _ _).mp hw
        apply hne; rw [hp]; simp
    · exact Nat.not_lt_of_ge hgeq ((diverged_depth ht hc hk hle).2 _ hn hkind
        (fun _ _ _ he => canon_not_extBlinded ht hc _ _ _ (he ▸ hn)))
  · obtain ⟨n, j, B, x, hn, hj, hB, hpre, hx, -, hb⟩ := hout
    obtain ⟨g, rfl⟩ := subtreeAt_pos ht
    obtain ⟨C, ts, hC, hts, -⟩ := denotes_branchlike ht hn hj
    rw [hB] at hC; cases hC
    have hbr : BranchAt a e.index j n B := ⟨hn, hj, hB⟩
    rw [subtreeAt_det ht (hbr.denote hok hts), drop_split hpre hx, abstract.mem_wrap_iff] at hw
    obtain ⟨p, he, hp⟩ := hw
    have heq := List.append_cancel_left he
    subst p
    obtain ⟨y, c, r, hy, hxy, hm⟩ := (abstract.mem_branch_iff (slotsTree_get hts).1 _ _).mp hp
    have := (List.cons.inj hxy).1; subst y
    rw [slot_absent hts x.isLt hb] at hy; cases hy; simp [ATrie.entries] at hm

theorem delete_miss {a : Arena} {ac : Cursor} {root base L P0 t} (h : LInv a root base L P0 ac t)
    (hL : ac.path.nibbles.length = L) {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {res : arena.cursor.SeekResult} (hout : SeekOut a ac.path.nibbles res e)
    (hmiss : res = .EmptyRoot ∨ res = .Diverged ∨ ∃ x, res = .NoChild x) :
    Deleted a ac base L P0 t a ac root := by
  rcases h.canon with rfl | hc
  · exact ⟨by omega, id, .empty, h, del_miss (by simp [ATrie.entries])⟩
  obtain ⟨f, ht⟩ := h.den
  obtain ⟨g, te, he, hcan, hk⟩ := head_depth h.seekok h.sinv hl (fun y _ s => h.noE hc _ s)
    ht hc (hL ▸ h.keys)
  have hd := seek_miss_head hout hmiss h.seekok he hcan hk (h.sinv.head_le hl)
  exact same_head_delete h hc hl he he hd hcan (h.forest hc) (fun _ he => absurd rfl he) rfl (by omega) id

theorem cursor_head_path_eq (ac : Cursor) (e : Entry) (hl : ac.stack.val.getLast? = some e)
    (h : e.path_len.val ≤ ac.path.nibbles.length) :
    ∃ path, arena.cursor.ArenaCursor.head_path ac = ok path ∧
      path.nibbles = ac.path.nibbles.take e.path_len.val := by
  unfold arena.cursor.ArenaCursor.head_path arena.cursor.ArenaCursor.entry_path
  simp only [head_entry_spec _ _ hl, lift, bind_ok, nybbles.nibbles.Nibbles.slice_unchecked, u8_cast_usize_val]
  simp [h]

theorem path_last {P : List (Fin 16)} {d l : Nat} {x : Fin 16} (hx : P[d]? = some x)
    (hpl : l = d + 1) {path : nybbles.nibbles.Nibbles}
    (he : path.nibbles = P.take l) :
    nybbles.nibbles.Nibbles.last path = ok (some (model.nibbleU8 x)) := by
  simp [nybbles.nibbles.Nibbles.last, he, hpl, List.getLast?_take, hx]

theorem depth_nonzero (ac : Cursor) (h : 2 ≤ ac.stack.val.length) :
    ∃ d, arena.cursor.ArenaCursor.depth ac = ok d ∧ d ≠ 0#usize := by
  refine ⟨_, rfl, ?_⟩
  intro he
  have hv := congrArg UScalar.val he
  rw [Usize.wrapping_sub_val_eq, alloc.vec.Vec.len_val] at hv
  have hl : ac.stack.val.length ≤ Usize.max := ac.stack.property
  have := usize_max_lt_size
  have h1 : (1#usize : Usize).val = 1 := by simp
  rw [h1, show ac.stack.val.length + (UScalar.size UScalarTy.Usize - 1) =
    ac.stack.val.length - 1 + UScalar.size UScalarTy.Usize by omega, Nat.add_mod_right,
    Nat.mod_eq_of_lt (by omega)] at hv
  simp at hv; omega

theorem count_eq (B : BranchData) (m : Nat) (hm : m < 2 ^ 8) :
    u8OfNat (popcount16 B.state_mask.bits.val) (by have := popcount16_le B.state_mask.bits.val; omega) =
      u8OfNat m hm ↔ popcount16 (maskOf B) = m := by
  constructor
  · intro h; have hv := congrArg UScalar.val h
    rw [u8OfNat_val, u8OfNat_val] at hv; exact hv
  · intro h; apply UScalar.eq_of_val_eq; rw [u8OfNat_val, u8OfNat_val]; exact h

theorem sibling_child_spec {a : Arena} {B : BranchData} {f ts} (h : FullSlots a B f ts) (hok : SeekOK a)
    {x : Fin 16} (hx : (maskOf B).testBit x.val = true) (h2 : popcount16 (maskOf B) = 2) :
    ∃ c, arena.nodes.ArenaSparseNodeBranch.sibling_child B (model.nibbleU8 x) = ok c ∧
      arena.child_needs_collapse_proof a c = ok false := by
  have hv : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  obtain ⟨r, hr, hnew⟩ := branch_child_idx_new_spec B.state_mask (model.nibbleU8 x) (by rw [hv]; exact x.isLt)
  rw [hv] at hr hnew
  have hbit : B.state_mask.bits.val.testBit x.val = true := hx
  have hr2 := rank_lt_of_testBit x.isLt hx
  rw [setBits_length, h2] at hr2
  let d := Usize.wrapping_sub 1#usize (UScalar.cast .Usize r)
  have hlt : d.val < (childrenOf B).length := by
    rw [h.len, h2]
    have hs := seek_usize_size_ge
    have h1 : (1#usize : Usize).val = 1 := by simp
    change rank (maskOf B) x.val < 2 at hr2
    unfold d
    rw [Usize.wrapping_sub_val_eq, u8_cast_usize_val, h1, hr]
    change (1 + (UScalar.size .Usize - rank (maskOf B) x.val)) % UScalar.size .Usize < 2
    rw [show 1 + (UScalar.size .Usize - rank (maskOf B) x.val) =
        1 - rank (maskOf B) x.val + UScalar.size .Usize by omega, Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]
    omega
  have hd := List.getElem?_eq_getElem hlt
  obtain ⟨ht, t, hsub, hc⟩ := h.live _ (List.getElem_mem hlt)
  obtain ⟨n, hn⟩ := subtreeAt_occ hsub
  have hproof := has_blinded_false hn (hok _ _ hn).2.1
    (fun k r s he => canon_not_extBlinded hsub hc k r s (he ▸ hn))
  refine ⟨(childrenOf B)[d.val], ?_, ?_⟩
  · unfold arena.nodes.ArenaSparseNodeBranch.sibling_child
    simp only [hnew, hbit, ite_true, bind_ok, lift, core.option.Option.expect, Result.ofOption,
      arena.branch_child_idx.BranchChildIdx.get]
    exact child_at_index hd
  · simp [arena.child_needs_collapse_proof, revealed_index_spec, show ¬ TAG ≤ (childrenOf B)[d.val].val by omega,
      core.option.Option.is_none_or,
      arena.child_needs_collapse_proof.closure.Insts.CoreOpsFunctionFnOnceTupleIndexBool.call_once, hproof]

theorem pop_leaf {a : Arena} {ac : Cursor} {root base L P0 t} (h : LInv a root base L P0 ac t)
    {es : List Entry} {p e : Entry} (hst : ac.stack.val = es ++ [p, e])
    (hout : SeekOut a ac.path.nibbles .RevealedLeaf e) :
    ∃ ac' a', arena.cursor.ArenaCursor.pop ac a = ok (e, ac', a') ∧
      ac'.stack.val = es ++ [p] ∧ ac'.path = ac.path ∧ a'.nodes.val.length = a.nodes.val.length ∧
      LInv a' root base L P0 ac' t ∧ SLink a' ac'.path.nibbles p e ∧
      SeekOut a' ac'.path.nibbles .RevealedLeaf e ∧
      (CacheInv a ac.stack.val → CacheInv a' ac'.stack.val) := by
  obtain ⟨s, v, k, hn, hk⟩ := hout
  have hst' : ac.stack.val = (es ++ [p]) ++ [e] := by simp [hst]
  have hchain := h.sinv.chain
  rw [hst] at hchain
  obtain ⟨hlink, -⟩ := SChain.split2 es hchain
  have hpar : ∀ q, (es ++ [p]).getLast? = some q → ∃ n j B, nodesView a q.index.val = some n ∧
      branchIdxOf n q.index = some j ∧ nodesView a j.val = some (.Branch B) := by
    intro q hq; simp at hq; subst q
    obtain ⟨n, j, B, _, hn, hj, hB, -⟩ := hlink
    exact ⟨_, _, _, hn, hj, hB⟩
  obtain ⟨ac', a', hpop, hs, hp, -, hw, shape, clean, mark⟩ :=
    cursor_pop_spec ac a h.wf _ e _ hst' hn (by simp) hpar
  have hS : SInv a root base ac.path.nibbles ((es ++ [p]) ++ [e]) := hst' ▸ h.sinv
  have moves : StackMoves a ac.stack.val a' ac'.stack.val := by
    rw [hst', hs]
    exact StackMoves.of_pop .start hn hS.chain (by simp) shape clean mark
  obtain ⟨f, ht⟩ := h.den
  refine ⟨_, _, hpop, hs, hp, shape.length, ⟨hw, h.seekok.sameShape shape, shape.uniqParent h.uniq,
    shape.childNodup h.nodup, fun _ hc => h.free _ (shape.childOf hc), ?_, ?_, by rw [hp]; exact h.pre,
    ⟨f, by rw [shape.subtreeAt_eq]; exact ht⟩, h.canon, h.keys⟩, by rw [hp]; exact hlink.sameShape shape,
    ?_, fun hi => (moves.cache h.uniq hi).2⟩
  · intro w s hw
    obtain ⟨s0, h0⟩ := shape.empty hw; exact h.emp w _ h0
  · rw [hs, hp]; exact (hS.pop (by simp)).sameShape shape
  · obtain ⟨n, hn', he⟩ := shape.symm.nodesView_some hn
    cases n with
    | Leaf s' v' k' =>
      simp only [erase, arena.nodes.ArenaSparseNode.Leaf.injEq, true_and] at he
      obtain ⟨rfl, rfl⟩ := he
      exact ⟨_, _, _, hn', by rw [hp]; exact hk⟩
    | _ => simp [erase] at he

theorem Deleted.after_pop {a a' b : Arena} {ac ac' ac'' : Cursor} {base L P0 t r}
    (hd : Deleted a' ac' base L P0 t b ac'' r) (hp : ac'.path = ac.path)
    (hl : a'.nodes.val.length = a.nodes.val.length)
    (hc : CacheInv a ac.stack.val → CacheInv a' ac'.stack.val) : Deleted a ac base L P0 t b ac'' r := by
  obtain ⟨hlen, hcache, t', hi, hu⟩ := hd
  exact ⟨by omega, fun h => hcache (hc h), t', hi, by rw [hp] at hu; exact hu⟩

end reth_trie_sparse.spec
