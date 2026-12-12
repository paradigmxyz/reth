import RethTrieSparse.Spec.DelLift

/-! # Seek results for deletion

A miss really is absence, including in the completed trie. Popping a found leaf
preserves the update invariant. -/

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

theorem seek_miss_head {a : Arena} {e : Entry} {P : List (Fin 16)} {f t u} {res : arena.cursor.SeekResult}
    (hout : SeekOut a P res e) (hmiss : res = .EmptyRoot ∨ res = .Diverged ∨ ∃ x, res = .NoChild x)
    (hok : SeekOK a) (ht : subtreeAt f a e.index = some u) (hv : Hides u t) (hc : Canonical t)
    (hk : KeysLen t (P.length - e.path_len.val)) (hle : e.path_len.val ≤ P.length) :
    Del t t (P.drop e.path_len.val) := by
  apply del_miss
  intro w hw
  rcases hmiss with rfl | rfl | ⟨nib, rfl⟩
  · obtain ⟨s, hn⟩ := hout
    obtain ⟨g, rfl⟩ := subtreeAt_pos ht
    simp [subtreeAt, hn] at ht; subst u; rw [hv.empty_iff.mp rfl] at hc; cases hc
  · obtain ⟨n, hn, hcase⟩ := hout
    rcases hcase with ⟨s, v, k, rfl, hne⟩ | ⟨k, ch, s, rfl, hne⟩ | ⟨hkind, hgeq, -⟩
    · rw [subtreeAt_leaf hn ht] at hv; cases hv
      simp only [ATrie.entries, List.mem_singleton, Prod.mk.injEq] at hw; exact hne hw.1.symm
    · obtain ⟨_, rfl⟩ := hv.extension_node ht hc hn
      obtain ⟨p, hp, -⟩ := (abstract.mem_ext_iff _ _ _ _).mp hw
      apply hne; rw [hp]; simp
    · exact Nat.not_lt_of_ge hgeq ((diverged_depth ht hv hc hk hle).2 _ hn hkind)
  · obtain ⟨n, j, B, x, hn, hj, hB, hpre, hx, -, hb⟩ := hout
    obtain ⟨g, rfl⟩ := subtreeAt_pos ht
    obtain ⟨C, ts, hC, hts, -⟩ := denotes_branchlike ht hn hj
    rw [hB] at hC; cases hC
    have hbr : BranchAt a e.index j n B := ⟨hn, hj, hB⟩
    rw [subtreeAt_det ht (hbr.denote hok hts)] at hv
    obtain ⟨ds, rfl, hd, -⟩ := hv.unwrap hc
    obtain ⟨_, hh, hl, hs⟩ := Hides.branch_iff.mp hd
    cases hh
    rw [drop_split hpre hx, abstract.mem_wrap_iff] at hw
    obtain ⟨p, he, hp⟩ := hw
    have heq := List.append_cancel_left he
    subst p
    obtain ⟨y, c, r, hy, hxy, hm⟩ := (abstract.mem_branch_iff (hl.symm.trans (slotsTree_get hts).1) _ _).mp hp
    have := (List.cons.inj hxy).1; subst y
    rw [(hs _ _ _ (slot_absent hts x.isLt hb) hy).empty_iff.mp rfl] at hm; simp [ATrie.entries] at hm

theorem delete_miss {a : Arena} {ac : Cursor} {root base L P0 t sparse} (h : LInv a root base L P0 ac t sparse)
    (hL : ac.path.nibbles.length = L) {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {res : arena.cursor.SeekResult} (hout : SeekOut a ac.path.nibbles res e)
    (hmiss : res = .EmptyRoot ∨ res = .Diverged ∨ ∃ x, res = .NoChild x) :
    Deleted a root ac base L P0 t a ac root sparse := by
  rcases h.canon with rfl | hc
  · exact ⟨by omega, id, .refl _ _, .empty, h, del_miss (by simp [ATrie.entries])⟩
  obtain ⟨f, u, ht, hv⟩ := h.den.unpack
  obtain ⟨g, view, te, he, hrel, hcan, hk, hmem⟩ := view_depth h.seekok h.sinv hl
    (fun _ _ s => h.noE hc _ s) ht hv hc (hL ▸ h.keys)
  have hd := seek_miss_head hout hmiss h.seekok he hrel.hides hcan hk (h.sinv.head_le hl)
  refine ⟨by omega, id, .refl _ _, t, h, del_miss ?_⟩
  intro w hw
  have hh := (abstract.del_iff.mp hd _ _).mp (hmem w hw)
  exact hh.1 rfl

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

theorem pop_leaf {a : Arena} {ac : Cursor} {root base L P0 t sparse} (h : LInv a root base L P0 ac t sparse)
    {es : List Entry} {p e : Entry} (hst : ac.stack.val = es ++ [p, e])
    (hout : SeekOut a ac.path.nibbles .RevealedLeaf e) :
    ∃ ac' a', arena.cursor.ArenaCursor.pop ac a = ok (e, ac', a') ∧
      ac'.stack.val = es ++ [p] ∧ ac'.path = ac.path ∧ a'.nodes.val.length = a.nodes.val.length ∧ SameShape a a' ∧
      LInv a' root base L P0 ac' t sparse ∧ SLink a' ac'.path.nibbles p e ∧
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
  refine ⟨_, _, hpop, hs, hp, shape.length, shape, ⟨hw, h.seekok.sameShape shape, shape.uniqParent h.uniq,
    shape.childNodup h.nodup, fun _ hc => h.free _ (shape.childOf hc), ?_, ?_, by rw [hp]; exact h.pre,
    h.den.sameShape shape, h.canon, h.keys⟩, by rw [hp]; exact hlink.sameShape shape,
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

theorem Deleted.after_pop {a a' b : Arena} {ac ac' ac'' : Cursor} {base L P0 t r root sparse}
    (hd : Deleted a' root ac' base L P0 t b ac'' r sparse) (hp : ac'.path = ac.path)
    (hl : a'.nodes.val.length = a.nodes.val.length)
    (hc : CacheInv a ac.stack.val → CacheInv a' ac'.stack.val) (hs : SameShape a a') : Deleted a root ac base L P0 t b ac'' r sparse := by
  obtain ⟨hlen, hcache, hkeep, t', hi, hu⟩ := hd
  exact ⟨by omega, fun h => hcache (hc h), (hs.protects root).trans hkeep, t', hi, by rw [hp] at hu; exact hu⟩

end reth_trie_sparse.spec
