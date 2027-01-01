import RethTrieSparse.Spec.CopyStore

/-! # Moving a node and its optional backing branch -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

/-- The only node modified by the move is a revealed extension. Its branch moves
with it; no child of a newly installed branch has been rewritten yet. -/
inductive Moved (A b d : Arena) (η : Origin) : Node → Node → Prop where
  | same {n} (none : extSlot n = none) : Moved A b d η n n
  | backed {k s} {j q : Idx} {B}
      (old : nodesView A j.val = some (.Branch B)) (fresh : ¬ Live b q.val)
      (new : nodesView d q.val = some (.Branch B)) (origin : η q.val = j.val) :
      Moved A b d η (.Extension k (.Revealed j) s) (.Extension k (.Revealed q) s)

/-- An append-only change to the destination, recording the old index for each
new occupied slot. -/
structure Placed (A a a' b d : Arena) (ρ η : Origin) (y z : Idx) (n m : Node) : Prop where
  pull : Pulled A a a' y n
  wf : Wf d
  dense : Dense d
  origins : Origins a' d η
  here : nodesView d z.val = some m
  root : η z.val = y.val
  fresh : ¬ Live b z.val
  move : Moved A b d η n m
  old : ∀ i, Live b i → nodesView d i = nodesView b i ∧ η i = ρ i
  span : ∀ i, Live d i → ¬ Live b i → Within z m i
  blind : blindedView d = blindedView b
  side : d.blinded = b.blinded
  len : d.nodes.val.length = b.nodes.val.length + width n

theorem Appended.freshAt {b d z n} (h : Appended b d z n) : ¬ Live b z.val :=
  fun hl => Nat.lt_irrefl _ (h.fresh ▸ hl.lt)

theorem Appended.was {b d z n} (h : Appended b d z n) {i} (hi : Live d i) (hne : i ≠ z.val) : Live b i := by
  rwa [Live, h.nodes, Function.update_of_ne hne] at hi

theorem Origins.fresh {a b ρ} (h : Origins a b ρ) {y} (hy : Live a y) :
    ∀ i, Live b i → ρ i ≠ y := by
  rintro i hi rfl; exact h.disjoint i hi hy

theorem Placed.one {A a a' b d ρ y z n} (h : Origins a b ρ) (hp : Pulled A a a' y n)
    (hd : Appended b d z n) (hn : extSlot n = none) :
    Placed A a a' b d ρ (Function.update ρ z.val y.val) y z n n := by
  refine ⟨hp, hd.wf, hd.dense, (h.pull hp).put hd (hp.absent (.inl rfl)) (h.fresh ⟨_, hp.head⟩),
    hd.here, Function.update_self _ _ _, hd.freshAt, .same hn, ?_, ?_, hd.blind, hd.size, ?_⟩
  · intro i hi
    have hne : i ≠ z.val := by rintro rfl; exact hd.freshAt hi
    exact ⟨hd.old hi, Function.update_of_ne hne _ _⟩
  · intro i hi hnew
    exact .inl (by by_contra hne; exact hnew (hd.was hi hne))
  · simp [width, hn, hd.len]

theorem Placed.two {A a a' b b1 b2 d ρ} {y z j q : Idx} {k s B}
    (src : Source A a) (orig : Origins a b ρ)
    (hp : Pulled A a a' y (.Extension k (.Revealed j) s))
    (append1 : Appended b b1 z (.Extension k (.Revealed j) s))
    (append2 : Appended b1 b2 q (.Branch B))
    (hB : nodesView A j.val = some (.Branch B)) (hne : j.val ≠ y.val)
    (hw : Wf d) (hv : nodesView d =
      Function.update (nodesView b2) z.val (some (.Extension k (.Revealed q) s)))
    (hb : blindedView d = blindedView b2) (hl : d.nodes.val.length = b2.nodes.val.length)
    (hs : d.blinded = b2.blinded) :
    ∃ η, Placed A a a' b d ρ η y z (.Extension k (.Revealed j) s) (.Extension k (.Revealed q) s) := by
  have hz : Live b1 z.val := ⟨_, append1.here⟩
  have hqz : q.val ≠ z.val := by intro e; exact append2.freshAt (e.symm ▸ hz)
  have he : ChildOf A y.val j.val := .inl ⟨_, _, _, src.old _ _ hp.head, rfl⟩
  have hj := src.down _ _ ⟨_, hp.head⟩ he
  have h1 := (orig.pull hp).put append1 (hp.absent (.inl rfl)) (orig.fresh ⟨_, hp.head⟩)
  have h2 : ∀ i, Live b1 i → Function.update ρ z.val y.val i ≠ j.val := by
    intro i hi
    by_cases h : i = z.val
    · rw [h, Function.update_self]; exact hne.symm
    · rw [Function.update_of_ne h]; exact orig.fresh hj i (append1.was hi h)
  have h3 := h1.put append2 (hp.absent (.inr ⟨j, rfl, rfl⟩)) h2
  have hold : ∀ i, Live b i → Live b1 i := fun i hi => by rwa [Live, append1.old hi]
  have heq : ∀ i, Live d i ↔ Live b2 i := by
    intro i
    by_cases h : i = z.val
    · rw [h]
      exact iff_of_true ⟨_, by rw [hv, Function.update_self]⟩ ⟨_, by rw [append2.old hz, append1.here]⟩
    · rw [Live, hv, Function.update_of_ne h]; rfl
  refine ⟨_, hp, hw, append2.dense.change hl (fun i => (heq i).mpr),
    h3.same (fun i => (heq i).mp), by rw [hv, Function.update_self],
    by rw [Function.update_of_ne hqz.symm, Function.update_self], append1.freshAt, ?_, ?_, ?_,
    hb.trans (append2.blind.trans append1.blind), hs.trans (append2.size.trans append1.size), ?_⟩
  · exact .backed hB (fun h => append2.freshAt (hold _ h)) (by rw [hv, Function.update_of_ne hqz, append2.here])
      (Function.update_self _ _ _)
  · intro i hi
    have hzi : i ≠ z.val := by intro e; exact append1.freshAt (e ▸ hi)
    have hqi : i ≠ q.val := by intro e; exact append2.freshAt (e ▸ hold _ hi)
    rw [hv, Function.update_of_ne hzi, append2.old (hold _ hi), append1.old hi,
      Function.update_of_ne hqi, Function.update_of_ne hzi]
    exact ⟨rfl, rfl⟩
  · intro i hi hnew
    by_cases hzi : i = z.val
    · exact .inl hzi
    by_cases hqi : i = q.val
    · exact .inr ⟨q, rfl, hqi⟩
    exact absurd (append1.was (append2.was ((heq i).mp hi) hqi) hzi) hnew
  · rw [hl, append2.len, append1.len]; simp [width, extSlot, Nat.add_assoc]


/-- `move_node` drains exactly the slots it appends. The backing branch of a
revealed extension is present at the new index before the extension is repointed. -/
theorem move_node_spec {A a b ρ n} {y : Idx} (src : Source A a) (hok : SeekOK A) (hu : UniqParent A)
    (hw : Wf b) (hd : Dense b) (orig : Origins a b ρ)
    (hn : nodesView a y.val = some n) (hdet : Detached A a y.val)
    (cap : b.nodes.val.length + occupied a ≤ TAG) :
    ∃ z d a' η m, arena.move_node b a y = ok (z, d, a') ∧ Placed A a a' b d ρ η y z n m := by
  have hpos := Live.pos (a := a) (i := y.val) ⟨_, hn⟩
  obtain ⟨a1, he, h1⟩ := drain src y hn hdet
  obtain ⟨z, b1, hins, hz⟩ := append_spec hw hd n (nodesView_not_free hn) (by omega)
  unfold arena.move_node
  simp only [he, bind_ok, uncurry_apply_pair, hins, index_spec b1 z _ hz.here, extension_child_spec]
  cases hchild : extSlot n with
  | none => exact ⟨z, b1, a1, _, n, rfl, .one orig (h1.single hn hchild) hz hchild⟩
  | some j =>
    obtain ⟨B, a', hB, hj, hp, hne⟩ := h1.second src hok hu hn hchild
    have hwid : width n = 2 := by simp [width, hchild]
    have hroom : b1.nodes.val.length < TAG := by have := hp.width_le; rw [hz.len]; omega
    obtain ⟨q, b2, hins', hq⟩ := append_spec hz.wf hz.dense (.Branch B) rfl hroom
    have hnz := (hq.old (i := z.val) ⟨_, hz.here⟩).trans hz.here
    obtain ⟨put, hput, hpost⟩ := index_mut_spec b2 z n hnz
    obtain ⟨k, s, rfl⟩ := extSlot_some hchild
    let m : Node := .Extension k (.Revealed q) s
    obtain ⟨hw', hv, hb⟩ := hpost m rfl hq.wf
    obtain ⟨hl, hs⟩ := index_mut_sizes _ _ _ hnz _ _ hput m
    obtain ⟨η, h⟩ := Placed.two src orig hp hz hq hB hne hw' hv hb hl hs
    exact ⟨z, put m, a', η, m, by simp only [hj, bind_ok, hins', hput, uncurry_apply_pair, m], h⟩

/-- When a logical node is pruned rather than retained, the walker drains
the same one or two slots without copying them. -/
theorem discard_spec {A a n} {y : Idx} (src : Source A a) (hok : SeekOK A) (hu : UniqParent A)
    (hn : nodesView a y.val = some n) (hdet : Detached A a y.val) :
    ∃ a1 a', arena.node_arena.NodeArena.drain_node a y = ok (n, a1) ∧
      (match extSlot n with
       | none => a' = a1
       | some j => ∃ m, arena.node_arena.NodeArena.drain_node a1 j = ok (m, a')) ∧
      Pulled A a a' y n := by
  obtain ⟨a1, he, h1⟩ := drain src y hn hdet
  cases hchild : extSlot n with
  | none => exact ⟨a1, a1, he, rfl, h1.single hn hchild⟩
  | some j =>
    obtain ⟨B, a', _, hj, hp, _⟩ := h1.second src hok hu hn hchild
    exact ⟨a1, a', he, ⟨_, hj⟩, hp⟩

theorem Moved.state {A b d η n m} (h : Moved A b d η n m) : stateOf m = stateOf n := by
  cases h <;> rfl

theorem Placed.tag {A a a' b d ρ η y z n m} (h : Placed A a a' b d ρ η y z n m) :
    z.val < TAG := (nodesView_lt h.here).trans_le h.wf.nodes_le

theorem Placed.kept {A a a' b d ρ η y z n m} (h : Placed A a a' b d ρ η y z n m)
    {i v} (hv : nodesView b i = some v) : nodesView d i = some v := (h.old i ⟨_, hv⟩).1.trans hv

end pruning
end reth_trie_sparse.spec
