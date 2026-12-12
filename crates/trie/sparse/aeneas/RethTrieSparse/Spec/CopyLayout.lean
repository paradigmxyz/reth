import RethTrieSparse.Spec.CopyFrame

/-! # Copy invariants independent of the stack frontier -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

/-- Pruning inspects the epochs of children in branch slots. The physical branch
under an extension is not a separate pruning decision. -/
def CachedChildren (A : Arena) : Prop :=
  ∀ i d c, RefAt A i d c → c.val < TAG →
    ∃ n r ep, nodesView A c.val = some n ∧ stateOf n = some (.Cached r ep)

structure Input (A : Arena) (σ : Image) (root : Idx) : Prop where
  sound : Sound A σ
  forest : Forest A root
  cached : CachedChildren A

theorem ref_child {A i d c} (h : RefAt A i d c) (ht : c.val < TAG) : ChildOf A i c.val := by
  obtain ⟨_, hn, B, rfl, hc⟩ := h
  exact .inr ⟨B, c, hn, List.mem_of_getElem? hc, ht, rfl⟩

theorem Input.unique {A σ root} (h : Input A σ root) {i j d k c}
    (h1 : RefAt A i d c) (h2 : RefAt A j k c) : i = j ∧ d = k := by
  by_cases ht : c.val < TAG
  · have he := h.forest.uniq _ _ _ (ref_child h1 ht) (ref_child h2 ht)
    subst j
    obtain ⟨_, hn, B, rfl, hc⟩ := h1
    obtain ⟨_, hn', _, rfl, hc'⟩ := h2
    rw [hn] at hn'; cases hn'
    exact ⟨rfl, h.forest.nodup _ _ hn _ _ _ hc hc' ht⟩
  · exact h.sound.own _ _ _ _ _ (Nat.le_of_not_lt ht) h1 h2

/-- Owners are expressed in source coordinates. Freshly allocated handles are
registered against the original parent index and the dense position of its child. -/
abbrev Owners := Nat → Nat × Nat

def Registered (A : Arena) (κ : Owners) : Prop :=
  ∀ i d c, RefAt A i d c → TAG ≤ c.val → κ (c.val - TAG) = (i, d)

theorem register {A} (h : PrivateRefs A) : ∃ κ, Registered A κ := by
  classical
  let uses := fun (s : Nat) (p : Nat × Nat) =>
    ∃ c : Child, RefAt A p.1 p.2 c ∧ TAG ≤ c.val ∧ c.val - TAG = s
  let κ : Owners := fun s => if e : ∃ p, uses s p then Classical.choose e else (0, 0)
  refine ⟨κ, ?_⟩
  intro i d c hu ht
  have ex : ∃ p, uses (c.val - TAG) p := ⟨(i, d), c, hu, ht, rfl⟩
  rw [show κ (c.val - TAG) = Classical.choose ex by simp only [κ, ex, ↓reduceDIte]]
  obtain ⟨z, hz, ht', he⟩ := Classical.choose_spec ex
  have heq : z = c := UScalar.eq_of_val_eq (by omega)
  subst z
  obtain ⟨hi, hd⟩ := h _ _ _ _ _ ht hz hu
  exact Prod.ext hi hd

/-- Copied headers never change. The only structural adjustment outside branch
slots is the new index of a revealed extension's physical branch. -/
inductive Header (b : Arena) (ρ : Origin) : Node → Node → Prop where
  | plain {n} (noExt : extSlot n = none) (noBranch : ∀ B, n ≠ .Branch B) : Header b ρ n n
  | ext {k s} {j q : Idx} (ref : ρ q.val = j.val)
      (branch : ∃ B, nodesView b q.val = some (.Branch B)) :
      Header b ρ (.Extension k (.Revealed j) s) (.Extension k (.Revealed q) s)
  | branch {B D : BranchData} (state : D.state = B.state) (mask : D.state_mask = B.state_mask)
      (masks : D.branch_masks = B.branch_masks) (len : (childrenOf D).length = (childrenOf B).length) :
      Header b ρ (.Branch B) (.Branch D)

theorem Header.stateEq {b ρ n m} (h : Header b ρ n m) : stateOf m = stateOf n := by
  cases h with
  | branch he _ _ _ => simp [stateOf, he]
  | _ => rfl

theorem Header.branchEq {b ρ n D} (h : Header b ρ n (.Branch D)) :
    ∃ B, n = .Branch B ∧ maskOf D = maskOf B ∧ (childrenOf D).length = (childrenOf B).length := by
  cases h with
  | plain _ hnb => exact absurd rfl (hnb _)
  | branch _ hm _ hl => exact ⟨_, rfl, by rw [maskOf, hm]; rfl, hl⟩

def Headers (A b : Arena) (ρ : Origin) : Prop :=
  ∀ i m, nodesView b i = some m → ∃ n, nodesView A (ρ i) = some n ∧ Header b ρ n m

theorem Headers.branch {A b ρ i D} (h : Headers A b ρ) (hd : nodesView b i = some (.Branch D)) :
    ∃ B, nodesView A (ρ i) = some (.Branch B) ∧ maskOf D = maskOf B ∧
      (childrenOf D).length = (childrenOf B).length := by
  obtain ⟨n, hn, he⟩ := h _ _ hd
  obtain ⟨_, rfl, rest⟩ := he.branchEq
  exact ⟨_, hn, rest⟩

theorem Header.transfer {b d ρ η n m} (h : Header b ρ n m)
    (old : ∀ i B, nodesView b i = some (.Branch B) →
      (∃ D, nodesView d i = some (.Branch D)) ∧ η i = ρ i) : Header d η n m := by
  cases h with
  | plain x y => exact .plain x y
  | branch a b c d => exact .branch a b c d
  | ext he hq =>
    obtain ⟨_, hn⟩ := hq
    obtain ⟨hb, he'⟩ := old _ _ hn
    exact .ext (he'.trans he) hb

theorem Header.identical {b ρ n} (hn : extSlot n = none) : Header b ρ n n := by
  by_cases hb : ∃ B, n = .Branch B
  · obtain ⟨_, rfl⟩ := hb; exact .branch rfl rfl rfl rfl
  · exact .plain hn (fun B he => hb ⟨B, he⟩)

/-- New physical branches are copied verbatim, so their outgoing children are
still the original source handles when the frame is pushed. -/
theorem Placed.fresh_node {A a a' b d ρ η y z n m} (h : Placed A a a' b d ρ η y z n m)
    (src : Source A a) {i : Nat} {v : Node} (hv : nodesView d i = some v) (hi : ¬ Live b i) :
    (∃ x, nodesView A (η i) = some x ∧ Header d η x v) ∧
      (∀ B, v = .Branch B → nodesView a (η i) = some (.Branch B)) := by
  rcases h.span i ⟨_, hv⟩ hi with rfl | ⟨q, hq, rfl⟩
  · rw [h.here] at hv; cases hv
    rw [h.root]
    have hmove := h.move
    cases hmove with
    | same he =>
      exact ⟨⟨n, src.old _ _ h.pull.head, Header.identical he⟩,
        fun _ hh => hh ▸ h.pull.head⟩
    | backed old _ new he =>
      exact ⟨⟨_, src.old _ _ h.pull.head, .ext he ⟨_, new⟩⟩, by simp⟩
  · have hmove := h.move
    cases hmove with
    | same he => rw [he] at hq; contradiction
    | backed old _ new he =>
      simp only [extSlot, Option.some.injEq] at hq
      subst q
      rw [new] at hv; cases hv
      rw [he]
      refine ⟨⟨_, old, .branch rfl rfl rfl rfl⟩, ?_⟩
      intro B heq; cases heq
      exact src.read (src.down _ _ ⟨_, h.pull.head⟩ (.inl ⟨_, _, _, src.old _ _ h.pull.head, rfl⟩)) old

theorem Placed.headers {A a a' b d ρ η y z n m} (h : Placed A a a' b d ρ η y z n m)
    (src : Source A a) (old : Headers A b ρ) : Headers A d η := by
  intro i v hv
  by_cases hi : Live b i
  · obtain ⟨he, ho⟩ := h.old _ hi
    rw [he] at hv
    obtain ⟨n, hn, hh⟩ := old _ _ hv
    exact ⟨n, by rwa [ho], hh.transfer (fun _ _ hx => ⟨⟨_, h.kept hx⟩, (h.old _ ⟨_, hx⟩).2⟩)⟩
  · exact (h.fresh_node src hv hi).1


/-- Ownership and remaining capacity. Every copied slot corresponds to one
drained slot. A newly blinded edge costs one side-table slot and drains at least
one node, so both budgets decrease monotonically. -/
structure Layout (A a b : Arena) (ρ : Origin) : Prop where
  src : Source A a
  wf : Wf b
  dense : Dense b
  origins : Origins a b ρ
  headers : Headers A b ρ
  bound : b.nodes.val.length + occupied a ≤ occupied A
  room : b.blinded.val.length + occupied a ≤ A.blinded.val.length + occupied A
  capSide : A.blinded.val.length + occupied A ≤ TAG

theorem Layout.cap {A a b ρ} (h : Layout A a b ρ) (hw : Wf A) :
    b.nodes.val.length + occupied a ≤ TAG := h.bound.trans ((occupied_le A).trans hw.nodes_le)

theorem Layout.place {A a b d ρ η a' y z n m} (h : Layout A a b ρ) (e : Placed A a a' b d ρ η y z n m) :
    Layout A a' d η := by
  have hsum := e.pull.count
  refine ⟨e.pull.source, e.wf, e.dense, e.origins, e.headers h.src h.headers, ?_, ?_, h.capSide⟩
  · rw [e.len]; have := h.bound; omega
  · rw [e.side]; have := h.room; omega

/-- Marks and the side table survive all copies until the final sweep. -/
structure Table (A b : Arena) (m : Marks) (κ : Owners) : Prop where
  legacy : BlindedLe A b
  owners : Registered A κ
  size : m.words.val.length * 64 ≤ TAG
  marked : ∀ i, Marked m.words.val i → ∃ r, blindedView b i = some r

theorem Table.live {A b m κ i d c} (h : Table A b m κ) {σ} (hr : Realizes A σ)
    (he : RefAt A i d c) (ht : TAG ≤ c.val) :
    ∃ r, blindedView b (c.val - TAG) = some r := by
  obtain ⟨r, hh⟩ := hr.live he ht
  exact ⟨r, h.legacy _ r hh⟩

theorem Table.same {A b m κ} {d : Arena} (h : Table A b m κ) (hv : blindedView d = blindedView b) :
    Table A d m κ :=
  ⟨fun s _ hs => by rw [hv]; exact h.legacy _ _ hs, h.owners, h.size, by rw [hv]; exact h.marked⟩

theorem Table.covers {A b m κ} (h : Table A b m κ) : sweep.Covers m.words.val b.blinded.val.length := by
  intro s hs
  obtain ⟨_, hv⟩ := h.marked _ hs
  exact (List.getElem?_eq_some_iff.mp (blindedView_some.mp hv).2).1

/-- The frame's children can change but not its backing branch, mask or identity. -/
structure Patch (b d : Arena) (w k : Nat) (z : Child) : Prop where
  branch : ∃ (B : BranchData) (cs : ChildVec), nodesView b w = some (.Branch B) ∧
    k < (childrenOf B).length ∧ cs.items.val = (childrenOf B).set k z ∧
    nodesView d = Function.update (nodesView b) w (some (.Branch { B with children := cs }))
  wf : Wf d
  len : d.nodes.val.length = b.nodes.val.length
  view : blindedView d = blindedView b
  side : d.blinded = b.blinded

namespace Patch
variable {b d : Arena} {w k : Nat} {z : Child} (p : Patch b d w k z)
include p

theorem other {i} (hi : i ≠ w) : nodesView d i = nodesView b i := by
  obtain ⟨_, _, _, _, _, hv⟩ := p.branch
  rw [hv, Function.update_of_ne hi]

theorem live (i : Nat) : Live d i ↔ Live b i := by
  by_cases he : i = w
  · subst i
    obtain ⟨_, _, hn, _, _, hv⟩ := p.branch
    exact iff_of_true ⟨_, by rw [hv, Function.update_self]⟩ ⟨_, hn⟩
  · rw [Live, p.other he]; rfl

theorem atBranch {i C} (hn : nodesView b i = some (.Branch C)) :
    ∃ D, nodesView d i = some (.Branch D) ∧ D.state_mask = C.state_mask ∧
      (childrenOf D).length = (childrenOf C).length := by
  by_cases he : i = w
  · subst i
    obtain ⟨B, cs, hB, _, hs, hv⟩ := p.branch
    rw [hB] at hn; cases hn
    exact ⟨{ C with children := cs }, by rw [hv, Function.update_self], rfl, by change cs.items.val.length = _; rw [hs, List.length_set]⟩
  · exact ⟨C, by rw [p.other he, hn], rfl, rfl⟩

theorem cell {i j c} (he : RefAt d i j c) : (i = w ∧ j = k ∧ c = z) ∨ RefAt b i j c := by
  by_cases hi : i = w
  · subst i
    obtain ⟨B, cs, hB, hlt, hs, hv⟩ := p.branch
    obtain ⟨_, hn, D, rfl, hc⟩ := he
    rw [hv, Function.update_self] at hn; cases hn
    change cs.items.val[j]? = some c at hc
    rw [hs] at hc
    by_cases hj : k = j
    · subst j; rw [List.getElem?_set_self hlt] at hc
      exact .inl ⟨rfl, rfl, (Option.some.inj hc).symm⟩
    · rw [List.getElem?_set_ne hj] at hc
      exact .inr ⟨_, hB, _, rfl, hc⟩
  · exact .inr (he.of_nodes (p.other hi))

theorem atCell {i j c} (he : RefAt d i j c) (hx : i = w ∧ j = k) : c = z := by
  obtain ⟨rfl, rfl⟩ := hx
  obtain ⟨B, cs, hB, hlt, hs, hv⟩ := p.branch
  obtain ⟨_, hn, D, rfl, hc⟩ := he
  rw [hv, Function.update_self] at hn; cases hn
  change cs.items.val[_]? = some c at hc
  rw [hs, List.getElem?_set_self hlt] at hc
  exact (Option.some.inj hc).symm

theorem header {A ρ} (hs : Headers A b ρ) : Headers A d ρ := by
  intro i m hm
  by_cases hi : i = w
  · subst i
    obtain ⟨B, cs, hB, _, he, hv⟩ := p.branch
    rw [hv, Function.update_self] at hm; cases hm
    obtain ⟨n, hn, hh⟩ := hs _ _ hB
    cases hh with
    | plain _ hnb => exact absurd rfl (hnb _)
    | branch state mask masks len =>
      exact ⟨_, hn, .branch state mask masks (by change cs.items.val.length = _; rw [he, List.length_set, len])⟩
  · rw [p.other hi] at hm
    obtain ⟨n, hn, hnm⟩ := hs _ _ hm
    refine ⟨_, hn, hnm.transfer ?_⟩
    intro j B hB
    obtain ⟨_, he, -⟩ := p.atBranch hB
    exact ⟨⟨_, he⟩, rfl⟩

theorem layout {A a ρ} (h : Layout A a b ρ) : Layout A a d ρ :=
  ⟨h.src, p.wf, h.dense.change p.len (fun i => (p.live i).mpr),
    h.origins.same (fun i => (p.live i).mp), p.header h.headers,
    by rw [p.len]; exact h.bound, by rw [p.side]; exact h.room, h.capSide⟩

theorem frame {σ ρ u} (h : FrameOK b σ ρ u) : FrameOK d σ ρ u := by
  obtain ⟨⟨n, B, hat, hm, hl⟩, hp, hpath⟩ := h
  obtain ⟨D, hn, hmask, hlen⟩ := p.atBranch hat.branch
  refine ⟨?_, hp, hpath⟩
  rcases hat.cases' with ⟨rfl, he⟩ | ⟨l, s, rfl, _⟩
  · exact ⟨.Branch D, D, ⟨by rw [he]; exact hn, by simp [branchIdxOf, he], hn⟩,
      hmask.trans hm, hlen.trans hl⟩
  · have hne : u.frame.new_idx.val ≠ w := by
      intro hh
      obtain ⟨_, _, hB, -⟩ := p.branch
      rw [← hh, hat.node] at hB; cases hB
    exact ⟨_, D, ⟨(p.other hne).trans hat.node, hat.idx, hn⟩, hmask.trans hm, hlen.trans hl⟩

theorem stack {σ ρ us} (h : StackOK b σ ρ us) : StackOK d σ ρ us :=
  ⟨h.unique, fun u hu => p.frame (h.frames u hu)⟩

end Patch


theorem patch_spec {b : Arena} {i j n B} (hw : Wf b) (hat : BranchAt b i j n B) (k : Usize)
    {y : Child} (hget : (childrenOf B)[k.val]? = some y) (z : Child) :
    ∃ (write : BranchData → Arena) (put : Child → ChildVec), arena.branch_data_mut b i = ok (B, write) ∧
      smallvec.SmallVec.Insts.CoreOpsIndexIndexMut.index_mut (Array.Insts.SmallvecArray Child 16#usize)
        (core.slice.index.SliceIndexUsizeSlice Child) B.children k = ok (y, put) ∧
      Patch b (write { B with children := put z }) j.val k.val z := by
  obtain ⟨write, hwrt, hpost⟩ := branch_write (i := i) (j := j) hat.node hat.idx hat.branch
  obtain ⟨put, hput, hset⟩ := sweep.mutable_child B.children k y hget
  obtain ⟨hw', hv, hb, hl, hs⟩ := hpost { B with children := put z } hw
  exact ⟨write, put, hwrt, hput, ⟨B, _, hat.branch, (List.getElem?_eq_some_iff.mp hget).1, hset _, hv⟩,
    hw', hl, hb, hs⟩

theorem FrameOK.later {b d σ ρ η u} (h : FrameOK b σ ρ u)
    (hold : ∀ i, Live b i → nodesView d i = nodesView b i ∧ η i = ρ i) : FrameOK d σ η u := by
  obtain ⟨n, B, ha, hm, hl⟩ := h.data
  obtain ⟨he, he'⟩ := hold _ ⟨_, ha.branch⟩
  exact ⟨⟨n, B, ⟨(hold _ ⟨_, ha.node⟩).1.trans ha.node, ha.idx, he.trans ha.branch⟩, hm, hl⟩,
    h.progress, by rw [he']; exact h.path⟩

theorem StackOK.later {b d σ ρ η us} (h : StackOK b σ ρ us)
    (hold : ∀ i, Live b i → nodesView d i = nodesView b i ∧ η i = ρ i) : StackOK d σ η us :=
  ⟨h.unique, fun u hu => (h.frames u hu).later hold⟩

theorem StackOK.add {b d σ ρ η us vs} (h : StackOK b σ ρ us)
    (hold : ∀ i, Live b i → nodesView d i = nodesView b i ∧ η i = ρ i)
    (hp : Prepared b d σ η vs) : StackOK d σ η (us ++ vs) := by
  refine ⟨?_, ?_⟩
  · rw [locations, List.map_append, List.nodup_append]
    refine ⟨h.unique, hp.valid.unique, ?_⟩
    intro i hi j hj he
    obtain ⟨u, hu, rfl⟩ := List.mem_map.mp hi
    obtain ⟨v, hv, rfl⟩ := List.mem_map.mp hj
    exact hp.fresh _ hv (he ▸ (h.frames u hu).live)
  · intro u hu
    rcases List.mem_append.mp hu with h1 | h1
    · exact (h.frames u h1).later hold
    · exact hp.valid.frames u h1

end pruning
end reth_trie_sparse.spec
