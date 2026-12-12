import RethTrieSparse.Spec.DelSeek

/-! # Deleting the last leaf

The cursor is reset at the subtrie's own base, not at the full key. The freshly inserted
empty root has no parent even if the allocator reuses the old root's slot. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

theorem last_leaf_inv {a b : Arena} {root r : Idx} (ha : Forest a root)
    (hr : Function.update (nodesView a) root.val none r.val = none)
    (hv : nodesView b = Function.update (Function.update (nodesView a) root.val none) r.val
      (some (.EmptyRoot .Dirty))) :
    SeekOK b ∧ UniqParent b ∧ ChildNodup b ∧ (∀ p, ¬ ChildOf b p r.val) ∧
      (∀ w s, nodesView b w = some (.EmptyRoot s) → w = r.val) := by
  have hr0 : ∀ p, ¬ ChildOf a p r.val := by
    intro p hp
    by_cases h : r.val = root.val
    · exact ha.free _ (h ▸ hp)
    · rw [Function.update_of_ne h] at hr; exact child_occ ha.seek hp hr
  have keep : ∀ w m, nodesView b w = some m → w ≠ r.val → nodesView a w = some m := by
    intro w m hw hne
    rw [hv, Function.update_of_ne hne] at hw
    by_cases h : w = root.val
    · rw [h, Function.update_self] at hw; cases hw
    · rwa [Function.update_of_ne h] at hw
  have edge : ∀ p y, ChildOf b p y → ChildOf a p y := by
    intro p y hp
    by_cases h : p = r.val
    · rcases hp with ⟨_, _, _, hn, -⟩ | ⟨_, _, hn, -⟩ <;> rw [hv, h, Function.update_self] at hn <;> cases hn
    · rcases hp with ⟨_, _, _, hn, hy⟩ | ⟨_, _, hn, hm, ht, hy⟩
      · exact .inl ⟨_, _, _, keep _ _ hn h, hy⟩
      · exact .inr ⟨_, _, keep _ _ hn h, hm, ht, hy⟩
  have same : ∀ p y, ChildOf a p y → nodesView b y = nodesView a y := by
    intro p y hp
    have h1 : y ≠ r.val := fun he => hr0 p (he ▸ hp)
    have h2 : y ≠ root.val := fun he => ha.free p (he ▸ hp)
    rw [hv, Function.update_of_ne h1, Function.update_of_ne h2]
  refine ⟨?_, fun _ _ _ h1 h2 => ha.uniq _ _ _ (edge _ _ h1) (edge _ _ h2), ?_,
    fun p hp => hr0 p (edge _ _ hp), ?_⟩
  · intro w n hw
    by_cases he : w = r.val
    · rw [hv, he, Function.update_self] at hw; cases hw; exact ⟨by simp, by simp, by simp, by simp⟩
    have ho := keep _ _ hw he
    refine seekOKAt_mono (ha.seek _ _ ho) ?_ ?_
    · intro k j s B hn hB; subst n
      exact ⟨B, (same w j.val (.inl ⟨_, _, _, ho, rfl⟩)).trans hB⟩
    · intro B c hn hm ht m hc; subst n
      exact ⟨m, (same w c.val (.inr ⟨_, _, ho, hm, ht, rfl⟩)).trans hc⟩
  · intro w B hw
    have hne : w ≠ r.val := by intro h; rw [hv, h, Function.update_self] at hw; cases hw
    exact ha.nodup _ _ (keep _ _ hw hne)
  · intro w s hw; by_contra hne; exact ha.noE w s (keep _ _ hw hne)

theorem delete_last {a : Arena} {ac : Cursor} {root base L P0 t sparse} (h : LInv a root base L P0 ac t sparse)
    (hc : Canonical t) {e : Entry} (hst : ac.stack.val = [e])
    (hout : SeekOut a ac.path.nibbles .RevealedLeaf e)
    {path : nybbles.nibbles.Nibbles} (hp : path.nibbles = ac.path.nibbles.take e.path_len.val)
    (hcap : a.nodes.val.length + 1 ≤ TAG) :
    ∃ a1 r a2 ac', arena.node_arena.NodeArena.remove a e.index = ok (nodesView a e.index.val, a1) ∧
      arena.node_arena.NodeArena.insert a1 (.EmptyRoot .Dirty) = ok (r, a2) ∧
      arena.cursor.ArenaCursor.reset ac a2 r path = ok ac' ∧ Deleted a root ac base L P0 t a2 ac' r sparse := by
  obtain ⟨s, v, k, hn, hk⟩ := hout
  obtain ⟨e0, rest, he, hi, hb⟩ := h.sinv.bottom
  rw [hst] at he; simp only [List.cons.injEq] at he; obtain ⟨rfl, -⟩ := he
  subst root base
  obtain ⟨a1, hr, hw1, hv1, hb1, -, hl1⟩ := remove_spec_len _ e.index h.wf
  obtain ⟨r, a2, hins, hw2, -, hz, hv2, hb2⟩ := insert_spec _ (.EmptyRoot .Dirty) hw1 rfl (.inr (by omega))
  have hl2 := insert_len a1 hw1 _ _ _ hins
  obtain ⟨ac', e', hrs, hst', he', hpl, -, hp', -⟩ := cursor_reset_spec ac a2 r path
  have hroot : nodesView a2 r.val = some (.EmptyRoot .Dirty) := by rw [hv2, Function.update_self]
  have hb : path.nibbles.length = e.path_len.val := by
    rw [hp, List.length_take, Nat.min_eq_left h.sinv.base_le]
  have hpre : path.nibbles = P0 := hp.trans h.pre
  have hStack : SInv a2 r e.path_len.val ac'.path.nibbles ac'.stack.val := by
    refine ⟨by rw [hst']; trivial, ⟨_, [], hst', he', hpl.trans hb⟩, by rw [hp', hb], ?_⟩
    intro y hy; rw [hst', List.mem_singleton] at hy; subst y; rw [he']; exact ⟨_, hroot⟩
  rw [hv1] at hz hv2
  obtain ⟨ho, hu, hd, hf, hemp⟩ := last_leaf_inv (h.forest hc) hz hv2
  obtain ⟨f, u, ht, hview⟩ := h.den.unpack
  have hhid := hview.hides
  refine ⟨_, _, _, _, hr, hins, hrs, by omega, ?_,
    Protects.of_view ht (g := 1) (v := .empty) (by simp [subtreeAt, hroot]) (.empty _), .empty,
    ⟨hw2, ho, hu, hd, hf, hemp, hStack, ?_, ViewRel.present (f := 1) ⟨.refl _, fun _ => rfl⟩ (by simp [subtreeAt, hroot]),
      .inl rfl, by simp [KeysLen, ATrie.entries]⟩, ?_⟩
  · intro hcache
    have hedit : Edit a e.index.val (nodesView a2) (fun w => w = r.val ∨ w = e.index.val) := by
      rw [hv2]
      exact (Edit.start .free).insert h.seekok hz ⟨by intro n he; cases he; rfl, by simp⟩
    refine hedit.commit hcache h.sinv.chain (by simp [hst]) (e' := e') (by simp [hst']) ?_
      (hb2.trans hb1) (.inr (fun p hp => absurd hp (h.free p))) (fun _ => .inl rfl)
    rw [he']; exact ⟨_, hroot, rfl⟩
  · rw [hp', ← hb, List.take_length, hpre]
  · rw [subtreeAt_leaf hn ht] at hhid; cases hhid; rw [← hk]; exact del_leaf _ _

theorem depth_single (ac : Cursor) {e : Entry} (h : ac.stack.val = [e]) :
    arena.cursor.ArenaCursor.depth ac = ok 0#usize := by
  unfold arena.cursor.ArenaCursor.depth
  simp only [ok.injEq]
  apply UScalar.eq_of_val_eq
  have hl : ac.stack.length = 1 := by change ac.stack.val.length = 1; simp [h]
  rw [Usize.wrapping_sub_val_eq, alloc.vec.Vec.len_val, hl]
  have hs := seek_usize_size_ge
  have h1 : (1#usize : Usize).val = 1 := by simp
  rw [h1, show 1 + (UScalar.size .Usize - 1) = UScalar.size .Usize by omega, Nat.mod_self]; rfl

end reth_trie_sparse.spec
