import RethTrieSparse.Spec.UpdLift

/-! # Leaf updates on the arena: updating a revealed leaf

upsert_revealed_root: when seek finds the leaf at the sought path, upsert_leaf rewrites its value
in place and the root denotes the update of its trie at the key. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

theorem extend_from_slice_u8 (v : alloc.vec.Vec U8) (s : Slice U8) (h : v.length + s.length ≤ Usize.max) :
    alloc.vec.Vec.extend_from_slice core.clone.CloneU8 v s ⦃ v' => v'.val = v.val ++ s.val ⦄ := by
  unfold alloc.vec.Vec.extend_from_slice
  rw [dif_pos h]
  apply spec_bind (List.clone_spec (fun x _ => rfl))
  rintro l' ⟨hl', -⟩
  simp [hl']

theorem upsert_leaf_revealed_spec (a : Arena) (hwf : Wf a) (c : Cursor) (e : Entry)
    (hl : c.stack.val.getLast? = some e) {s : State} {v : alloc.vec.Vec U8} {k : nybbles.nibbles.Nibbles}
    (hn : nodesView a e.index.val = some (.Leaf s v k)) (root : arena.node_arena.Index)
    (fp : nybbles.nibbles.Nibbles) (value : Slice U8) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .RevealedLeaf ⦃ r =>
      r.2.2.1 = c ∧ r.2.2.2 = root ∧ Wf r.2.1 ∧ blindedView r.2.1 = blindedView a ∧
      r.2.1.nodes.val.length = a.nodes.val.length ∧ ∃ v2 : alloc.vec.Vec U8, v2.val = value.val ∧
        nodesView r.2.1 = Function.update (nodesView a) e.index.val (some (.Leaf .Dirty v2 k)) ⦄ := by
  obtain ⟨back, hback, hbp⟩ := index_mut_spec a e.index _ hn
  unfold arena.ArenaParallelSparseTrie.upsert_leaf
  simp only [cursor_head_spec c e hl, core.option.Option.expect, Result.ofOption, bind_ok, hback,
    alloc.vec.Vec.clear]
  have hlen : (alloc.vec.Vec.new U8).length + value.length ≤ Usize.max := by
    have := value.property; simp [alloc.vec.Vec.new]
  apply spec_bind (extend_from_slice_u8 _ value hlen)
  intro v2 hv2
  obtain ⟨hwf', hview, hbl⟩ := hbp (.Leaf .Dirty v2 k) rfl hwf
  have post : ∀ (i : Std.I64), spec (ok ((arena.UpsertLeafResult.Updated,
      ({ num_leaves_delta := 0#i64, num_dirty_leaves_delta := i } : arena.SubtrieCounterDeltas)),
      back (.Leaf .Dirty v2 k), c, root)) (fun r : (arena.UpsertLeafResult × arena.SubtrieCounterDeltas) ×
        arena.node_arena.NodeArena × arena.cursor.ArenaCursor × arena.node_arena.Index =>
      r.2.2.1 = c ∧ r.2.2.2 = root ∧ Wf r.2.1 ∧ blindedView r.2.1 = blindedView a ∧
      r.2.1.nodes.val.length = a.nodes.val.length ∧ ∃ v2 : alloc.vec.Vec U8, v2.val = value.val ∧
        nodesView r.2.1 = Function.update (nodesView a) e.index.val (some (.Leaf .Dirty v2 k))) := by
    intro i
    rw [spec_ok]
    exact ⟨rfl, rfl, hwf', hbl, index_mut_len a e.index _ hn _ back hback _, v2, by rw [hv2]; simp [alloc.vec.Vec.new], hview⟩
  cases s <;> simp only [bind_ok, lift] <;> exact post _

theorem SLink.child_denotes {a : Arena} {P : List (Fin 16)} {x y : Entry} (hl : SLink a P x y) {f : Nat}
    {t : ATrie} (ht : subtreeAt f a x.index = some t) : ∃ f' ty, subtreeAt f' a y.index = some ty := by
  obtain ⟨nod, j, B, xn, hn, hj, hB, -, -, htb, hch, hlt, -⟩ := hl
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht hn hj
  rw [hB] at hB0; cases hB0
  obtain ⟨c, hc, hslot⟩ := slot_of_dense hts (rank_lt_of_testBit xn.isLt htb)
  rw [hch] at hc; cases hc
  rw [setBits_getElem_rank xn.isLt htb, if_neg (show ¬ TAG ≤ y.index.val by omega)] at hslot
  obtain ⟨hl16, -⟩ := slotsTree_get hts
  rw [List.getElem?_eq_getElem (by omega)] at hslot
  exact ⟨F, _, hslot.symm⟩

/-- Along the stack, when only the head's node changed and the head is a leaf, every entry keeps
its shape and every sibling its subtree. -/
theorem keptAlong_of_head {a a' : Arena} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    {P : List (Fin 16)} {e : Entry} (hkind : ∀ nod, nodesView a e.index.val = some nod →
      ∀ i, branchIdxOf nod i = none ∧ ∀ B, nod ≠ .Branch B)
    (hchg : ∀ z, nodesView a' z ≠ nodesView a z → z = e.index.val) :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [e]) → ∀ f t, subtreeAt f a r.index = some t →
      KeptAlong a a' P (r :: l ++ [e]) := by
  have shape : ∀ x y : Entry, SLink a P x y → ShapeKept a a' x := by
    intro x y hl nod j B hn hj hB
    have hx : x.index.val ≠ e.index.val := by
      intro h; rw [h] at hn; have := (hkind nod hn x.index).1; rw [hj] at this; simp at this
    have hjv : j.val ≠ e.index.val := by
      intro h; rw [h] at hB; exact (hkind _ hB j).2 B rfl
    have h1 : nodesView a' x.index.val = nodesView a x.index.val := by
      by_contra hc; exact hx (hchg _ hc)
    have h2 : nodesView a' j.val = nodesView a j.val := by
      by_contra hc; exact hjv (hchg _ hc)
    exact ⟨nod, B, by rw [h1, hn], rfl, by rw [h2, hB], rfl, rfl⟩
  intro l
  induction l with
  | nil =>
    intro r hc f t ht
    refine ⟨shape r e hc.1, sibAgree_of hok hU hnd hc.1 ht (fun z hz => by rw [hchg z hz]; exact .refl), trivial⟩
  | cons y l ih =>
    intro r hc f t ht
    obtain ⟨f', ty, hty⟩ := hc.1.child_denotes ht
    refine ⟨shape r y hc.1, sibAgree_of hok hU hnd hc.1 ht (fun z hz => by
      rw [hchg z hz]; exact SChain.reach_last l y hc.2), ih y hc.2 f' ty hty⟩

theorem upsert_revealed_root (a : Arena) (hwf : Wf a) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor) (fp : nybbles.nibbles.Nibbles)
    (hinv : SInv a root base fp.nibbles c.stack.val) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hout : SeekOut a fp.nibbles .RevealedLeaf e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .RevealedLeaf ⦃ r =>
      Wf r.2.1 ∧ ∃ g t', subtreeAt g r.2.1 root = some t' ∧ Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧
        Put t t' (fp.nibbles.drop base) (model.toBytes value.val) ⦄ := by
  obtain ⟨s, v, k, hn, hk⟩ := hout
  apply spec_mono (upsert_leaf_revealed_spec a hwf c e hl hn root fp value)
  rintro ⟨res, a', c', root'⟩ ⟨-, -, hwf', hbl, -, v2, hv2, hview⟩
  simp only at hwf' hbl hview ⊢
  refine ⟨hwf', ?_⟩
  have hb : BlindedLe a a' := fun s r h => by rw [hbl]; exact h
  have hhead : ∀ fe te, subtreeAt fe a e.index = some te → ∃ g te', subtreeAt g a' e.index = some te' ∧
      Upd te te' (fp.nibbles.drop e.path_len.val) (model.toBytes value.val) ∧ Put te te' (fp.nibbles.drop e.path_len.val) (model.toBytes value.val) := by
    intro fe te hlte
    have := subtreeAt_leaf hn hlte
    subst this
    rw [← hk]
    refine ⟨1, .leaf k.nibbles (model.toBytes value.val), ?_, abstract.upd_leaf _ _ _,
      Patch.on_visible (fun _ h => by cases h; rfl) (.leaf ?_) (abstract.upd_leaf _ _ _)⟩
    · unfold subtreeAt; rw [hview]; simp [hv2]
    · intro h; apply hv
      simpa [ByteArray.size, model.toBytes] using h
  have hchg : ∀ z, nodesView a' z ≠ nodesView a z → z = e.index.val := by
    intro z hz; by_contra hne; rw [hview, Function.update_of_ne hne] at hz; exact hz rfl
  have hkind : ∀ nod, nodesView a e.index.val = some nod → ∀ i, branchIdxOf nod i = none ∧ ∀ B, nod ≠ .Branch B := by
    intro nod h i; rw [hn] at h; cases h; exact ⟨rfl, fun B h => by cases h⟩
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
  -- the stack is [e], or e0 :: l ++ [e]
  obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  cases es with
  | nil =>
    simp at hes; rw [hes] at h0; simp at h0; obtain ⟨rfl, -⟩ := h0
    rw [← h0i] at ht ⊢
    obtain ⟨g, te', h1, h2, h3⟩ := hhead f t ht
    exact ⟨g, te', h1, h0p ▸ h2, h0p ▸ h3⟩
  | cons r l =>
    rw [hes] at h0; simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    have hc : SChain a fp.nibbles (r :: l ++ [e]) := hes ▸ hinv.chain
    rw [← h0i] at ht ⊢
    have hka := keptAlong_of_head (a' := a') hok hU hnd hkind hchg l r hc f t ht
    have hne : ∀ y ∈ l ++ [e], ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st) := by
      intro y hy; apply hnoE; rw [hes]; simpa using hy
    obtain ⟨g, tr', h1, h2, h3⟩ := lift_chain hb hok hnd hhead l r hc hka hne f t ht
    exact ⟨g, tr', h1, h0p ▸ h2, h0p ▸ h3⟩

/-! ## Upsert into an empty root -/

theorem upsert_empty_root (a : Arena) (hwf : Wf a) (root : arena.node_arena.Index) (base : Nat) (c : Cursor)
    (fp : nybbles.nibbles.Nibbles) (hinv : SInv a root base fp.nibbles c.stack.val) (e : Entry)
    (hl : c.stack.val.getLast? = some e) (hout : SeekOut a fp.nibbles .EmptyRoot e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .EmptyRoot ⦃ r =>
      r.2.2.1 = c ∧ r.2.2.2 = root ∧ Wf r.2.1 ∧ blindedView r.2.1 = blindedView a ∧
      r.2.1.nodes.val.length = a.nodes.val.length ∧ (∃ v2 : alloc.vec.Vec U8, ∃ k : nybbles.nibbles.Nibbles, v2.val = value.val ∧ k.nibbles = fp.nibbles.drop base ∧
        nodesView r.2.1 = Function.update (nodesView a) root.val (some (.Leaf .Dirty v2 k))) ∧
      ∃ g t', subtreeAt g r.2.1 root = some t' ∧ Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧
        (Canonical t → Canonical t') ⦄ := by
  obtain ⟨s, hn⟩ := hout
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
  obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  have hes0 : es = [] := by
    cases es with
    | nil => rfl
    | cons r l => exact absurd hn (hnoE e (by rw [hes]; simp) s)
  subst hes0
  simp only [List.nil_append] at hes
  rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
  subst h0i h0p
  have hle := hinv.base_le
  obtain ⟨back, hback, hbp⟩ := index_mut_spec a e.index _ hn
  have ht0 : t = .empty := by
    obtain ⟨F, rfl⟩ := subtreeAt_pos ht
    unfold subtreeAt at ht; rw [hn] at ht; simp at ht; exact ht.symm
  subst ht0
  unfold arena.ArenaParallelSparseTrie.upsert_leaf
  simp only [cursor_head_spec c e hl, core.option.Option.expect, Result.ofOption, bind_ok,
    arena.cursor.ArenaCursor.head_path_len, head_entry_spec c e hl, nybbles.nibbles.Nibbles.slice,
    core.ops.range.RangeFrom.Insts.CoreOpsRangeRangeBounds, u8_cast_usize_val]
  simp only [core.ops.range.RangeFrom.Insts.CoreOpsRangeRangeBounds.start_bound,
    core.ops.range.RangeFrom.Insts.CoreOpsRangeRangeBounds.end_bound, bind_ok, u8_cast_usize_val,
    List.take_length, le_refl, and_true]
  rw [if_pos hle, bind_ok]
  apply spec_bind (alloc.slice.Slice.to_vec_spec _ value (fun x _ => rfl))
  intro v2 hv2
  simp only [hback, bind_ok]
  obtain ⟨hwf', hview, hbl⟩ := hbp (.Leaf .Dirty v2 ⟨fp.nibbles.drop e.path_len.val, by
    have := fp.length_le; simp; omega⟩) rfl hwf
  show spec (ok _) _
  rw [spec_ok]
  refine ⟨rfl, rfl, hwf', hbl, index_mut_len a e.index _ hn _ back hback _, ⟨v2, _, by rw [hv2]; rfl, rfl, hview⟩, 1, .leaf (fp.nibbles.drop e.path_len.val)
    (model.toBytes value.val), ?_, abstract.upd_empty _ _, fun _ => .leaf ?_⟩
  · unfold subtreeAt; rw [hview]; simp [hv2]; rfl
  · intro h; apply hv
    simpa [ByteArray.size, model.toBytes] using h


end reth_trie_sparse.spec
