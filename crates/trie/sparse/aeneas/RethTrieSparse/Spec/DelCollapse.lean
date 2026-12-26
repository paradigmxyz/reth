import RethTrieSparse.Spec.DelPromote

/-! # The extracted collapse_branch

The mask iterator returns the sole remaining nibble. Prepend it (and the old short key)
to the child, replace the cursor head, then release one or two obsolete slots. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

theorem only_bit_next (B : BranchData) (x : Fin 16) (h : setBits (maskOf B) = [x.val]) :
    ∃ it', alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.next ⟨B.state_mask.bits⟩ =
      ok (some (model.nibbleU8 x), it') := by
  have hx : (maskOf B).testBit x.val = true :=
    (mem_setBits.mp (show x.val ∈ setBits (maskOf B) by rw [h]; simp)).2
  have hne : maskOf B ≠ 0 := by intro he; rw [he] at hx; simp at hx
  have hl : lowestBit (maskOf B) = x.val := by
    unfold lowestBit
    rw [find_range_eq hx (fun n hn => ?_) 16 x.isLt]; rfl
    cases hb : (maskOf B).testBit n with
    | false => rfl
    | true =>
      have hm := mem_setBits.mpr (And.intro (Nat.lt_trans hn x.isLt) hb)
      rw [h, List.mem_singleton] at hm; omega
  unfold alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.next
  simp only [maskOf] at hne hl
  rw [ite_eq_right hne]
  have heq : ∀ hp, u8OfNat (lowestBit B.state_mask.bits.val) hp = model.nibbleU8 x := by
    intro hp; apply UScalar.eq_of_val_eq; rw [u8OfNat_val, hl, model.nibbleU8, u8OfNat_val]
  simp [heq]

theorem child_at_index {B : BranchData} {i : Usize} {c : Idx} (h : (childrenOf B)[i.val]? = some c) :
    smallvec.SmallVec.Insts.CoreOpsIndexIndex.index (Array.Insts.SmallvecArray
      arena.node_arena.BranchChild 16#usize) (core.slice.index.SliceIndexUsizeSlice arena.node_arena.BranchChild)
      B.children i = ok c := by
  change Slice.index_usize B.children.items i = _
  unfold Slice.index_usize
  change B.children.items.val[i.val]? = some c at h
  simp [h]

theorem push_one (k : nybbles.nibbles.Nibbles) (x : Fin 16) (h : k.nibbles.length < 64) :
    ∃ k', nybbles.nibbles.Nibbles.push_unchecked k (model.nibbleU8 x) = ok k' ∧
      k'.nibbles = k.nibbles ++ [x] := by
  unfold nybbles.nibbles.Nibbles.push_unchecked; rw [dite_eq_left h]
  exact ⟨_, rfl, by simp [model.nibbleU8, u8OfNat_val]⟩

/-- The cursor's incoming path and the promoted short key fit the 64-nibble representation. -/
theorem prepend_bound {K : List (Fin 16)} {t T : ATrie} (hv : Hides (prependKey K t) T)
    (hc : Canonical T) {m : Nat} (hm : m ≤ 64) (hk : KeysLen T m) :
    ∀ k, ((∃ v, t = .leaf k v) ∨ (∃ b, t = .ext k b)) → K.length + k.length ≤ 64 := by
  rintro k (⟨v, rfl⟩ | ⟨b, rfl⟩)
  · rw [prependKey] at hv; cases hv
    have hh := hk (K ++ k) v (by simp [ATrie.entries])
    rw [List.length_append] at hh; omega
  · rw [prependKey] at hv
    obtain ⟨d, rfl, -⟩ := Hides.ext_iff.mp hv
    cases hc with
    | ext _ _ hbc =>
      obtain ⟨p, w, hp⟩ := canonical_entry hbc
      have hh := hk ((K ++ k) ++ p) w ((abstract.mem_ext_iff _ _ _ _).mpr ⟨p, rfl, hp⟩)
      simp only [List.length_append] at hh; omega

/-- The two final remove calls free the old node and, if distinct, its physical branch. -/
theorem free_branch_spec (a : Arena) (hw : Wf a) (i j : Idx) (flag : Bool) (c : Cursor) (root : Idx) :
    (do
      let (_, a1) ← arena.node_arena.NodeArena.remove a i
      let b ← core.cmp.PartialEq.ne.trait_default arena.node_arena.Index.Insts.CoreCmpPartialEqIndex i j
      if b then
        let (_, a2) ← arena.node_arena.NodeArena.remove a1 j
        ok (flag, a2, c, root, (none : Option traits.SparseTrieUpdates))
      else ok (flag, a1, c, root, none)) ⦃ r =>
      r.1 = flag ∧ r.2.2.1 = c ∧ r.2.2.2.1 = root ∧ r.2.2.2.2 = none ∧
      Wf r.2.1 ∧ nodesView r.2.1 = dropView (nodesView a) i j ∧ blindedView r.2.1 = blindedView a ∧
      r.2.1.nodes.val.length = a.nodes.val.length ⦄ := by
  obtain ⟨a1, hr1, hw1, hv1, hb1, -, hl1⟩ := remove_spec_len a i hw
  by_cases he : i = j
  · subst j
    simp [hr1, core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default,
      arena.node_arena.Index.Insts.CoreCmpPartialEqIndex.eq, hw1, hv1, hb1, hl1, dropView, Function.update_idem]
  · obtain ⟨a2, hr2, hw2, hv2, hb2, -, hl2⟩ := remove_spec_len a1 j hw1
    simp [hr1, core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default,
      arena.node_arena.Index.Insts.CoreCmpPartialEqIndex.eq, he, hr2, hw2, hv2, hv1, hb2, hb1, hl2, hl1, dropView]
abbrev CollapseOutput := Bool × Arena × Cursor × Idx × Option traits.SparseTrieUpdates

/-- Run the extracted compression. The continuation lets the caller use the old ancestors
to reason about replace_head_index, whose input has a temporary unary branch. -/
theorem collapse_branch_spec (a : Arena) (hw : Wf a) (hok : SeekOK a) (root : Idx)
    (ac : Cursor) (e : Entry) (hl : ac.stack.val.getLast? = some e)
    (hp : e.path_len.val ≤ ac.path.nibbles.length)
    {j : Idx} {n : Node} {B : BranchData} (h : BranchAt a e.index j n B)
    {f ts x y t} (hs : Sole a B f ts x y t)
    (hsk : (shortKeyOf n).length < 64) {m : Nat} (hm : m ≤ 64)
    {T : ATrie} (hv : Hides (prependKey (shortKeyOf n ++ [x]) t) T) (hc : Canonical T) (hlen : KeysLen T m)
    (hcap : a.nodes.val.length < TAG) (Q : CollapseOutput → Prop)
    (hk : ∀ d flag, Wf d → Promoted a d y (shortKeyOf n ++ [x]) → blindedView d = blindedView a →
      d.nodes.val.length ≤ a.nodes.val.length + 1 →
      arena.cursor.ArenaCursor.replace_head_index ac d root y ⦃ r =>
        Wf r.2.1 ∧ ∀ b, Wf b → nodesView b = dropView (nodesView r.2.1) e.index j →
          blindedView b = blindedView r.2.1 → b.nodes.val.length = r.2.1.nodes.val.length →
          Q (flag, b, r.1, r.2.2, none) ⦄) :
    spec (arena.ArenaParallelSparseTrie.collapse_branch a ac root none) Q := by
  obtain ⟨path, hpath⟩ := cursor_head_path_spec ac e hl hp
  obtain ⟨it, hnext⟩ := only_bit_next B x hs.bits
  obtain ⟨sk, hskn, hshort⟩ := short_key_spec n
  obtain ⟨K, hpush, hK⟩ := push_one sk x (by rw [hskn]; exact hsk)
  rw [hskn] at hK
  have hchild : (childrenOf B)[(0#usize : Usize).val]? = some y := by rw [hs.children]; rfl
  have htag : ¬ TAG ≤ y.val := Nat.not_le_of_gt hs.tag
  obtain ⟨child, hnode⟩ := subtreeAt_occ hs.sub
  obtain ⟨back, hmut, hback⟩ := index_mut_spec _ _ _ hnode
  obtain ⟨hw1, hv1, hb1⟩ := hback .TakenSubtrie rfl hw
  have hl1 := index_mut_len a y _ hnode _ back hmut .TakenSubtrie
  have htaken : nodesView (back .TakenSubtrie) y.val = some .TakenSubtrie := by rw [hv1, Function.update_self]
  have bound := prepend_bound hv hc hm hlen
  unfold arena.ArenaParallelSparseTrie.collapse_branch
  simp only [head_index_spec ac e hl, branch_idx_spec _ _ _ h.node, h.idx, bind_ok, core.option.Option.expect,
    Result.ofOption, hpath, index_spec _ _ _ h.branch, branch_ref_branch, alloy_trie.mask.TrieMask.iter, hnext,
    uncurry_apply_pair, index_spec _ _ _ h.node]
  rw [hshort]
  simp only [core.option.Option.as_mut, bind_ok, uncurry_apply_pair, hpush, child_at_index hchild,
    revealed_index_spec, htag, ite_false, hmut, core.mem.replace]
  refine spec_bind (Pₘ := fun p : Arena × Bool => Wf p.1 ∧ Promoted a p.1 y (shortKeyOf n ++ [x]) ∧
    blindedView p.1 = blindedView a ∧ p.1.nodes.val.length ≤ a.nodes.val.length + 1) ?_ ?_
  · cases child with
    | EmptyRoot s =>
      have he := hs.sub; obtain ⟨g, rfl⟩ := subtreeAt_pos he
      have : t = .empty := by simpa [subtreeAt, hnode] using he.symm
      exact absurd this hs.live
    | Subtrie s => exact absurd rfl ((hok _ _ hnode).2.1 s)
    | TakenSubtrie => exact absurd rfl (hok _ _ hnode).1
    | Free => cases (nodesView_some.mp hnode).2
    | Leaf s v k =>
      have hlt : K.nibbles.length + k.nibbles.length ≤ 64 := by
        rw [hK]; exact bound _ (.inl ⟨_, subtreeAt_leaf hnode hs.sub⟩)
      let k' : nybbles.nibbles.Nibbles := ⟨K.nibbles ++ k.nibbles, by simpa using hlt⟩
      have hext : nybbles.nibbles.Nibbles.extend K k = ok k' := by simp [nybbles.nibbles.Nibbles.extend, hlt, k']
      obtain ⟨back2, hm2, hback2⟩ := index_mut_spec _ _ _ htaken
      obtain ⟨hw2, hv2, hb2⟩ := hback2 (.Leaf .Dirty v k') rfl hw1
      have hl2 := index_mut_len _ y _ htaken _ back2 hm2 (.Leaf .Dirty v k')
      rw [hv1, Function.update_idem] at hv2
      have hprom : Promoted a (back2 (.Leaf .Dirty v k')) y (shortKeyOf n ++ [x]) :=
        .leaf hnode (by show K.nibbles ++ k.nibbles = _; rw [hK]) hv2
      cases s <;> (simp only [hext, bind_ok, uncurry_apply_pair, hm2, spec_ok]; exact
        ⟨hw2, hprom, hb2.trans hb1, by simp only [hl2, hl1]; omega⟩)
    | Extension k ch s =>
      cases ch with
      | Blinded r => exact absurd hnode (hs.ready.2 _ _ _)
      | Revealed z =>
        obtain ⟨g, C, tc, -, hC, -, heq⟩ := ext_tree hnode hs.sub
        have hlt : K.nibbles.length + k.nibbles.length ≤ 64 := by
          rw [hK]; exact bound _ (.inr ⟨_, heq⟩)
        let k' : nybbles.nibbles.Nibbles := ⟨K.nibbles ++ k.nibbles, by simpa using hlt⟩
        have hext : nybbles.nibbles.Nibbles.extend K k = ok k' := by simp [nybbles.nibbles.Nibbles.extend, hlt, k']
        have hzy : z.val ≠ y.val := by intro he; rw [he, hnode] at hC; cases hC
        have hC1 : nodesView (back .TakenSubtrie) z.val = some (.Branch C) := by
          rw [hv1, Function.update_of_ne hzy, hC]
        obtain ⟨back2, hm2, hback2⟩ := index_mut_spec _ _ _ hC1
        obtain ⟨_, hst⟩ := state_mut_spec (.Branch C) (.inl ⟨_, rfl⟩)
        obtain ⟨hw2, hv2, hb2⟩ := hback2 (withState (.Branch C) .Dirty) rfl hw1
        have hl2 := index_mut_len _ _ _ hC1 _ back2 hm2 (withState (.Branch C) .Dirty)
        have htaken2 : nodesView (back2 (withState (.Branch C) .Dirty)) y.val = some .TakenSubtrie := by
          rw [hv2, Function.update_of_ne hzy.symm, htaken]
        obtain ⟨back3, hm3, hback3⟩ := index_mut_spec _ _ _ htaken2
        obtain ⟨hw3, hv3, hb3⟩ := hback3 (.Extension k' (.Revealed z) .Dirty) rfl hw2
        have hl3 := index_mut_len _ _ _ htaken2 _ back3 hm3 (.Extension k' (.Revealed z) .Dirty)
        simp only [hext, arena.nodes.ExtensionChild.revealed_index, bind_ok, uncurry_apply_pair, hm2, hst, hm3, spec_ok]
        refine ⟨hw3, .ext (k' := k') hnode hC (by show K.nibbles ++ k.nibbles = _; rw [hK]) ?_,
          hb3.trans (hb2.trans hb1), by simp only [hl3, hl2, hl1]; omega⟩
        rw [hv3, hv2, hv1, Function.update_comm hzy, Function.update_idem]
    | Branch C =>
      obtain ⟨z, a2, hins, hw2, -, hfree, hv2, hb2⟩ := insert_spec _ (.Branch C) hw1 rfl (.inr (by omega))
      have hl2 := insert_len _ hw1 _ _ _ hins
      have hzy : z.val ≠ y.val := by intro he; rw [he, htaken] at hfree; cases hfree
      have hz : nodesView a z.val = none := by rwa [hv1, Function.update_of_ne hzy] at hfree
      have hC2 : nodesView a2 z.val = some (.Branch C) := by rw [hv2, Function.update_self]
      obtain ⟨back3, hm3, hback3⟩ := index_mut_spec _ _ _ hC2
      obtain ⟨_, hst⟩ := state_mut_spec (.Branch C) (.inl ⟨_, rfl⟩)
      obtain ⟨hw3, hv3, hb3⟩ := hback3 (withState (.Branch C) .Dirty) rfl hw2
      have hl3 := index_mut_len _ _ _ hC2 _ back3 hm3 (withState (.Branch C) .Dirty)
      have htaken3 : nodesView (back3 (withState (.Branch C) .Dirty)) y.val = some .TakenSubtrie := by
        rw [hv3, Function.update_of_ne hzy.symm, hv2, Function.update_of_ne hzy.symm, htaken]
      obtain ⟨back4, hm4, hback4⟩ := index_mut_spec _ _ _ htaken3
      obtain ⟨hw4, hv4, hb4⟩ := hback4 (.Extension K (.Revealed z) .Dirty) rfl hw3
      have hl4 := index_mut_len _ _ _ htaken3 _ back4 hm4 (.Extension K (.Revealed z) .Dirty)
      simp only [hins, bind_ok, uncurry_apply_pair, hm3, hst, hm4, spec_ok]
      refine ⟨hw4, .branch hnode hz hK ?_, hb4.trans (hb3.trans (hb2.trans hb1)), ?_⟩
      · rw [hv4, hv3, hv2, hv1, Function.update_idem, Function.update_comm hzy, Function.update_idem]
      · simp only [hl4, hl3]; omega
  · rintro ⟨d, flag⟩ ⟨hwd, hprom, hbd, hld⟩
    simp only [uncurry_apply_pair]
    apply spec_bind (hk d flag hwd hprom hbd hld)
    rintro ⟨ac', q, root'⟩ ⟨hwq, hq⟩
    simp only [uncurry_apply_pair]
    apply spec_mono (free_branch_spec q hwq e.index j flag ac' root')
    rintro ⟨flag', b, ac'', root'', u⟩ ⟨he, he', he'', he''', hw, hv, hb, hl'⟩
    simp only at he he' he'' he''' hw hv hb hl' ⊢
    subst flag' ac'' root'' u
    exact hq b hw hv hb hl'

end reth_trie_sparse.spec
