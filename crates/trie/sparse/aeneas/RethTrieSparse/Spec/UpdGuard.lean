import RethTrieSparse.Spec.DelLeaf

/-! # A hidden child or an extension that cannot yet be split -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

theorem has_blinded_true {a : Arena} {i : Idx} {k r s}
    (hn : nodesView a i.val = some (.Extension k (.Blinded r) s)) :
    arena.has_blinded_branch a i = ok true := by
  unfold arena.has_blinded_branch; rw [index_spec _ _ _ hn, bind_ok]

/-- For an opaque extension, the parent of the extension is the last known
branch. At the very root the target must instead start with no known parent. -/
theorem proof_parent_ext {a : Arena} {ac : Cursor} {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {k r s} (hn : nodesView a e.index.val = some (.Extension k (.Blinded r) s)) (hp : e.path_len.val ≤ 64) :
    ∃ p, arena.blinded_proof_parent a ac = ok p ∧ (p.len = none ↔ e.path_len.val = 0) ∧
      ∀ d, p.len = some d → d.val + 1 = e.path_len.val := by
  unfold arena.blinded_proof_parent
  simp only [cursor_head_spec _ _ hl, core.option.Option.expect, Result.ofOption, bind_ok, has_blinded_true hn,
    ite_true, arena.cursor.ArenaCursor.head_path_len, head_entry_spec ac _ hl, lift,
    reth_trie_common.target_v2.ProofV2TargetParent.NONE]
  have hs := Usize.checked_sub_bv_spec (UScalar.cast UScalarTy.Usize e.path_len) 1#usize
  have hcv : (UScalar.cast UScalarTy.Usize e.path_len).val = e.path_len.val := u8_cast_usize_val _
  have h1 : (1#usize : Usize).val = 1 := by simp
  split at hs <;> rename_i z hz <;> rw [hz]
  · obtain ⟨h2, h3, -⟩ := hs
    rw [hcv, h1] at h2 h3
    simp only [core.option.Option.map_or,
      P.Insts.CoreOpsFunctionFnOnceTupleUsizeProofV2TargetParent.call_once,
      reth_trie_common.target_v2.ProofV2TargetParent.new]
    rw [dite_eq_left (by omega)]
    simp; omega
  · rw [hcv, h1] at hs
    simp [core.option.Option.map_or]; omega

theorem proof_parent_slot {a : Arena} {ac : Cursor} {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {n j} (hn : nodesView a e.index.val = some n) (hj : branchIdxOf n e.index = some j)
    (hp : e.path_len.val + (shortKeyOf n).length < 64) :
    ∃ p d, arena.blinded_proof_parent a ac = ok p ∧ p.len = some d ∧
      d.val = e.path_len.val + (shortKeyOf n).length := by
  have hh := has_blinded_false hn (by
    rintro s rfl; cases hj) (by rintro k r s rfl; cases hj)
  unfold arena.blinded_proof_parent
  simp only [cursor_head_spec _ _ hl, core.option.Option.expect, Result.ofOption, bind_ok, hh,
    Bool.false_eq_true, ite_false, arena.cursor.ArenaCursor.head_logical_branch_path_len, head_entry_spec ac _ hl,
    lift, index_spec _ _ _ hn, extension_key_len_spec]
  have he : (Usize.wrapping_add (UScalar.cast .Usize e.path_len)
      (⟨BitVec.ofNat _ (shortKeyOf n).length⟩ : Usize)).val = e.path_len.val + (shortKeyOf n).length := by
    have hs : (⟨BitVec.ofNat _ (shortKeyOf n).length⟩ : Usize).val = (shortKeyOf n).length :=
      usize_ofNat_val _ (by omega)
    rw [Usize.wrapping_add_val_eq, u8_cast_usize_val, hs, Nat.mod_eq_of_lt (by have := seek_usize_size_ge; omega)]
  unfold reth_trie_common.target_v2.ProofV2TargetParent.new
  rw [dite_eq_left (by omega)]
  exact ⟨_, _, rfl, rfl, he⟩

theorem LInv.hidden_head {a root base L P0 ac t sparse} (h : LInv a root base L P0 ac t sparse)
    {e : Entry} (hl : ac.stack.val.getLast? = some e) {n} (hn : nodesView a e.index.val = some n)
    (hk : ∀ s, n ≠ .EmptyRoot s) : Canonical t := by
  rcases h.canon with rfl | hc
  · obtain ⟨s, hs⟩ := h.head_empty hl
    rw [hn] at hs; exact absurd (Option.some.inj hs) (hk _)
  · exact hc

theorem blinded_request {a root base L P0 ac t sparse} (h : LInv a root base L P0 ac t sparse)
    {e : Entry} (hl : ac.stack.val.getLast? = some e) (hout : SeekOut a ac.path.nibbles .Blinded e)
    (key : LeafKey) : ∃ parent, arena.blinded_proof_parent a ac = ok parent ∧
      Waiting a root P0 ac.path.nibbles key ⟨key, parent⟩ := by
  obtain ⟨n, hn, hpre, hpl, hk⟩ := hout
  have h64 := ac.path.length_le
  have he := h.sinv.head_le hl
  have hc := h.hidden_head hl hn (by
    rintro s rfl
    rcases hk with ⟨_, _, _, h0⟩ | ⟨_, _, _, _, hj, -⟩
    · cases h0
    · cases hj)
  obtain ⟨_, _, ht, -⟩ := h.den.unpack
  obtain ⟨g, u, hu⟩ := head_denotes h.sinv hl ht
  rcases hk with ⟨k, r, s, rfl⟩ | ⟨j, B, x, c, hj, hB, hx, hb, hch, hT⟩
  · have hkey := ((h.seekok _ _ hn).2.2.1 _ _ _ rfl).1
    obtain ⟨parent, hp, -, hd⟩ := proof_parent_ext hl hn (by omega)
    rw [subtreeAt_extBlinded hn hu] at hu
    refine ⟨_, hp, h.waiting h.sinv hl hc hu (r := model.toBytes r.bytes) (p := k.nibbles)
      (by simpa [blindedTree] using Route.ext hkey (.here (blindedTree r))) ?_⟩
    simp only [shortKeyOf] at hpre
    refine ⟨.inl ⟨rfl, ?_⟩, ?_⟩
    · rw [← hpre, ← List.take_add]; exact List.take_prefix _ _
    · intro d hd'; have := hd d hd'; rw [List.length_append, List.length_take]; omega
  · obtain ⟨F, rfl⟩ := subtreeAt_pos hu
    obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike hu hn hj
    rw [hB] at hB0; cases hB0
    have hat : BranchAt a e.index j n B := ⟨hn, hj, hB⟩
    have hf := liveSlots_of h.seekok (h.noE hc) hB hts
    obtain ⟨c', v, hc', hs, hne, -, hr⟩ := hf.at_bit hb
    rw [hch] at hc'; cases hc'
    obtain ⟨r, rfl⟩ := hr hT
    have hlt := (List.getElem?_eq_some_iff.mp hx).1
    obtain ⟨parent, d, hp, hd, hlen⟩ := proof_parent_slot hl hn hj (by omega)
    refine ⟨_, hp, h.waiting h.sinv hl hc (hat.denote h.seekok hts)
      (route_wrap (.slot hs hne (.here _))) ?_⟩
    refine ⟨.inl ⟨rfl, ?_⟩, ?_⟩
    · have hh : ac.path.nibbles.take (e.path_len.val + (shortKeyOf n).length + 1) =
          ac.path.nibbles.take e.path_len.val ++ (shortKeyOf n ++ [x]) := by
        rw [List.take_add_one, hx, List.take_add, hpre]; simp
      rw [← hh]; exact List.take_prefix _ _
    · intro d' hd'; have hde : d = d' := Option.some.inj (hd.symm.trans hd')
      subst d'; simp only [List.length_append, List.length_take, List.length_cons, List.length_nil]; omega

/-- A diverging insertion may need the extension's backing branch. In this case
the requested key must follow the extension, not the diverging search path. -/
theorem split_request {a root base L P0 ac t sparse} (h : LInv a root base L P0 ac t sparse)
    (hL : ac.path.nibbles.length = L) {e : Entry} (hl : ac.stack.val.getLast? = some e)
    {res : arena.cursor.SeekResult} (hout : SeekOut a ac.path.nibbles res e)
    (key : LeafKey) (upd : traits.LeafUpdate) :
    (arena.split_needs_proof a ac res upd = ok false ∧
      (∀ v, upd = .Changed v → v.val ≠ [] → res = .Diverged →
        ∀ k r s, nodesView a e.index.val ≠ some (.Extension k (.Blinded r) s))) ∨
    (res = .Diverged ∧ arena.split_needs_proof a ac res upd = ok true ∧
      ∃ p target parent, arena.cursor.ArenaCursor.head_logical_branch_path ac a = ok p ∧
        arena.ArenaParallelSparseTrie.nibbles_to_padded_b256 p = ok target ∧
        arena.blinded_proof_parent a ac = ok parent ∧ Waiting a root P0 ac.path.nibbles key ⟨target, parent⟩) := by
  by_cases hd : res = .Diverged
  case neg => exact .inl ⟨split_needs_proof_false a ac _ upd e hl (fun he => absurd he hd),
    fun _ _ _ he => absurd he hd⟩
  subst res
  obtain ⟨n, hn, -⟩ := hout
  by_cases he : ∀ k r s, n ≠ .Extension k (.Blinded r) s
  · refine .inl ⟨split_needs_proof_false a ac _ upd e hl
      (fun _ => ⟨n, hn, (h.seekok _ _ hn).2.1, he⟩), ?_⟩
    intro v _ _ _ k r s hh; rw [hn] at hh; exact he _ _ _ (Option.some.inj hh)
  push Not at he
  obtain ⟨k, r, s, rfl⟩ := he
  cases upd with
  | Touched => exact .inl ⟨by simp [arena.split_needs_proof], by simp⟩
  | Changed v =>
    by_cases hnil : v.val = []
    · exact .inl ⟨by simp [arena.split_needs_proof, alloc.vec.Vec.is_empty, alloc.vec.Vec.length, hnil],
        by simp [hnil]⟩
    have hc := h.hidden_head hl hn (by simp)
    obtain ⟨f, u, ht, hv⟩ := h.den.unpack
    obtain ⟨g, view, te, he, hrel, hcan, hkeys, -⟩ := view_depth h.seekok h.sinv hl
      (fun _ _ => h.noE hc _) ht hv hc (hL ▸ h.keys)
    have hle := h.sinv.head_le hl
    have h64 := ac.path.length_le
    have hlt := (diverged_depth he hrel.hides hcan hkeys hle).2 _ hn rfl
    obtain ⟨p, hp, hp'⟩ := logical_entry (ac := ac) hn hle (by omega) (.inr ⟨_, _, _, rfl⟩)
    obtain ⟨target, hpad, htarget⟩ := padded_spec p
    obtain ⟨parent, hparent, -, hd⟩ := proof_parent_ext hl hn (by omega)
    have hkey := ((h.seekok _ _ hn).2.2.1 _ _ _ rfl).1
    refine .inr ⟨rfl, ?_, p, target, parent, ?_, hpad, hparent, ?_⟩
    · simp [arena.split_needs_proof, alloc.vec.Vec.is_empty, alloc.vec.Vec.length, hnil,
        cursor_head_spec ac e hl, core.option.Option.expect, has_blinded_true hn]
    · simp [arena.cursor.ArenaCursor.head_logical_branch_path, head_entry_spec ac e hl, hp]
    · rw [subtreeAt_extBlinded hn he] at he
      apply h.waiting h.sinv hl hc he (r := model.toBytes r.bytes) (p := k.nibbles)
        (by simpa [blindedTree] using Route.ext hkey (.here (blindedTree r)))
      rw [hp'] at htarget
      refine ⟨.inr htarget, ?_⟩
      intro d hd'
      have := hd d hd'; rw [List.length_append, List.length_take]; omega

end reth_trie_sparse.spec
