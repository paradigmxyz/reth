import RethTrieSparse.Spec.Sweep

/-! # Draining a source forest into a dense destination -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

def Live (a : Arena) (i : Nat) := ∃ n, nodesView a i = some n

theorem live_iff {a i} : Live a i ↔ nodesView a i ≠ none :=
  Option.ne_none_iff_exists'.symm

theorem Live.lt {a i} (h : Live a i) : i < a.nodes.val.length := by
  obtain ⟨_, hn⟩ := h; exact nodesView_lt hn

def liveSet (a : Arena) := (Finset.range a.nodes.val.length).filter (fun i => (nodesView a i).isSome)

theorem mem_liveSet {a i} : i ∈ liveSet a ↔ Live a i := by
  rw [liveSet, Finset.mem_filter, Finset.mem_range, Option.isSome_iff_ne_none, ← live_iff]
  exact and_iff_right_of_imp Live.lt

theorem occupied_le (a : Arena) : occupied a ≤ a.nodes.val.length := by
  unfold occupied
  exact (Finset.card_filter_le _ _).trans_eq (Finset.card_range _)

theorem Live.pos {a i} (h : Live a i) : 0 < occupied a :=
  Finset.card_pos.mpr ⟨i, mem_liveSet.mpr h⟩

theorem occupied_drop {a b i} (h : Live a i) (hv : nodesView b = Function.update (nodesView a) i none) :
    occupied b + 1 = occupied a := by
  have he : liveSet b = (liveSet a).erase i := by
    ext j
    rw [Finset.mem_erase, mem_liveSet, mem_liveSet, live_iff, live_iff, hv]
    by_cases hij : j = i <;> simp [Function.update, hij]
  change (liveSet b).card + 1 = (liveSet a).card
  rw [he]; exact Finset.card_erase_add_one (mem_liveSet.mpr h)

theorem occupied_eq {a b} (he : nodesView b = nodesView a) : occupied b = occupied a := by
  have h : liveSet b = liveSet a := by ext i; simp only [mem_liveSet, live_iff, he]
  exact congrArg Finset.card h

/-- Occupied slots are an upper bound on how many nodes can be appended. The
arena length computed by the code is at least this count even if not tight. -/
theorem old_count (a : Arena) (h : Wf a) :
    ∃ n, arena.node_arena.NodeArena.len a = ok n ∧ occupied a ≤ n.val ∧ n.val ≤ a.nodes.val.length := by
  obtain ⟨n, hn, he, hl⟩ := len_spec a h
  refine ⟨n, hn, ?_, by omega⟩
  let vacant := (Finset.range a.nodes.val.length).filter (fun i => ¬(nodesView a i).isSome)
  have hsub : (a.free.val.map (·.val)).toFinset ⊆ vacant := by
    intro i hi
    obtain ⟨j, hj, rfl⟩ := List.mem_map.mp (List.mem_toFinset.mp hi)
    have hf := h.free_slot j hj
    exact Finset.mem_filter.mpr ⟨Finset.mem_range.mpr (List.getElem?_eq_some_iff.mp hf).1,
      by rw [nodesView_none.mpr (.inr hf)]; simp⟩
  have hle := Finset.card_le_card hsub
  rw [List.toFinset_card_of_nodup h.free_nodup, List.length_map] at hle
  have ht : occupied a + vacant.card = a.nodes.val.length := by
    unfold occupied vacant
    rw [Finset.card_filter_add_card_filter_not, Finset.card_range]
  omega

/-- The live source nodes are unmodified and closed under the original child
relation. After moving the side table away, only node slots are read here. -/
structure Source (A a : Arena) : Prop where
  wf : Wf a
  old : ∀ i n, nodesView a i = some n → nodesView A i = some n
  down : ∀ i j, Live a i → ChildOf A i j → Live a j

def Detached (A a : Arena) (y : Nat) : Prop :=
  ∀ p, Live a p → ¬ ChildOf A p y

theorem Source.read {A a i n} (h : Source A a) (ho : Live a i) (hn : nodesView A i = some n) :
    nodesView a i = some n := by
  obtain ⟨_, hm⟩ := ho
  rw [← hn, h.old _ _ hm, hm]

structure Drained (A a b : Arena) (y : Idx) : Prop where
  source : Source A b
  nodes : nodesView b = Function.update (nodesView a) y.val none
  count : occupied b + 1 = occupied a

theorem drain {A a} (h : Source A a) (y : Idx) {n} (hn : nodesView a y.val = some n)
    (hd : Detached A a y.val) :
    ∃ b, arena.node_arena.NodeArena.drain_node a y = ok (n, b) ∧ Drained A a b y := by
  obtain ⟨b, he, hw, hv, _⟩ := drain_node_spec _ _ _ h.wf hn
  have old : ∀ i, Live b i → Live a i ∧ i ≠ y.val := by
    rintro i ⟨_, hi⟩
    rw [hv] at hi
    by_cases hy : i = y.val
    · rw [hy, Function.update_self] at hi; contradiction
    · rw [Function.update_of_ne hy] at hi; exact ⟨⟨_, hi⟩, hy⟩
  refine ⟨b, he, ⟨hw, ?_, ?_⟩, hv, occupied_drop ⟨_, hn⟩ hv⟩
  · intro i m hm
    have hne := (old i ⟨m, hm⟩).2
    rw [hv, Function.update_of_ne hne] at hm; exact h.old _ _ hm
  · intro i j hi hij
    have hi' := (old _ hi).1
    have hne : j ≠ y.val := by rintro rfl; exact hd _ hi' hij
    rw [Live, hv, Function.update_of_ne hne]
    exact h.down _ _ hi' hij

theorem Drained.live {A a b y} (h : Drained A a b y) (i : Nat) : Live b i ↔ Live a i ∧ i ≠ y.val := by
  rw [live_iff, live_iff, h.nodes]
  by_cases he : i = y.val <;> simp [he, Function.update]

/-- A logical node occupies one slot and, for a revealed extension, one extra
physical branch. -/
def width (n : Node) := 1 + (extSlot n).toList.length

def Within (y : Idx) (n : Node) (i : Nat) :=
  i = y.val ∨ ∃ j, extSlot n = some j ∧ i = j.val

structure Pulled (A a b : Arena) (y : Idx) (n : Node) : Prop where
  source : Source A b
  head : nodesView a y.val = some n
  live : ∀ i, Live b i ↔ Live a i ∧ ¬ Within y n i
  count : occupied b + width n = occupied a

theorem Drained.single {A a b y n} (h : Drained A a b y) (hn : nodesView a y.val = some n)
    (he : extSlot n = none) : Pulled A a b y n := by
  refine ⟨h.source, hn, ?_, ?_⟩
  · intro i; simp [h.live, Within, he]
  · simpa [width, he] using h.count

theorem Drained.second {A a b y n} (h : Drained A a b y) (src : Source A a) (hok : SeekOK A) (hu : UniqParent A)
    (hn : nodesView a y.val = some n) {j} (he : extSlot n = some j) :
    ∃ B d, nodesView A j.val = some (.Branch B) ∧
      arena.node_arena.NodeArena.drain_node b j = ok (.Branch B, d) ∧ Pulled A a d y n ∧ j.val ≠ y.val := by
  obtain ⟨k, s, rfl⟩ := extSlot_some he
  have h0 := src.old _ _ hn
  obtain ⟨B, hB⟩ := ((hok _ _ h0).2.2.1 _ _ _ rfl).2 j rfl
  have hj : j.val ≠ y.val := by intro hne; rw [hne, h0] at hB; cases hB
  have child : ChildOf A y.val j.val := .inl ⟨_, _, _, h0, rfl⟩
  have hl := (h.live _).mpr ⟨src.down _ _ ⟨_, hn⟩ child, hj⟩
  have hd : Detached A b j.val := fun i hi hc => (h.live i |>.mp hi).2 (hu _ _ _ hc child)
  obtain ⟨d, hdr, h2⟩ := drain h.source j (h.source.read hl hB) hd
  refine ⟨B, d, hB, hdr, ⟨h2.source, hn, ?_, ?_⟩, hj⟩
  · intro i; rw [h2.live, h.live]; simp [Within, extSlot, and_assoc]
  · have := h.count; have := h2.count
    simp only [width, he, Option.toList_some, List.length_singleton]; omega


theorem Pulled.below {A a b y n} (h : Pulled A a b y n) {i} (hi : Live b i) : Live a i :=
  ((h.live i).mp hi).1

theorem Pulled.absent {A a b y n} (h : Pulled A a b y n) {i} (hi : Within y n i) : ¬ Live b i :=
  fun hb => ((h.live i).mp hb).2 hi

theorem Pulled.not_child {A a b y n} (h : Pulled A a b y n) (ha : Source A a)
    {p : Nat} {B : BranchData} {z : Child} (hB : nodesView A p = some (.Branch B))
    (hz : z ∈ childrenOf B) (ht : z.val < TAG) (h0 : Live a z.val) (hne : z.val ≠ y.val)
    (hu : UniqParent A) : Live b z.val := by
  refine (h.live _).mpr ⟨h0, ?_⟩
  rintro (he | ⟨j, hj, he⟩)
  · contradiction
  · obtain ⟨_, _, rfl⟩ := extSlot_some hj
    have hn := ha.old _ _ h.head
    have hh := hu p y.val z.val (.inr ⟨B, z, hB, hz, ht, rfl⟩) (.inl ⟨_, j, _, hn, he.symm⟩)
    subst p; rw [hn] at hB; cases hB

theorem Pulled.width_le {A a b y n} (h : Pulled A a b y n) : width n ≤ occupied a := by
  have := h.count; omega

/-- The destination never recycles a node index. -/
def Dense (b : Arena) := ∀ i, i < b.nodes.val.length → Live b i

theorem Dense.free {b} (hd : Dense b) (hw : Wf b) : b.free.val = [] := by
  by_contra h
  obtain ⟨i, hi⟩ := List.exists_mem_of_ne_nil _ h
  have he := hw.free_slot i hi
  exact live_iff.mp (hd _ (List.getElem?_eq_some_iff.mp he).1) (nodesView_none.mpr (.inr he))

theorem Dense.size {b} (hd : Dense b) (hw : Wf b) :
    ∃ n, arena.node_arena.NodeArena.len b = ok n ∧ n.val = b.nodes.val.length := by
  obtain ⟨n, he, hl, -⟩ := len_spec b hw
  exact ⟨n, he, by rw [hl, hd.free hw]; simp⟩

theorem Dense.change {a b} (hd : Dense a) (hl : b.nodes.val.length = a.nodes.val.length)
    (h : ∀ i, Live a i → Live b i) : Dense b :=
  fun i hi => h _ (hd i (hl ▸ hi))

structure Appended (b d : Arena) (z : Idx) (n : Node) : Prop where
  wf : Wf d
  dense : Dense d
  fresh : z.val = b.nodes.val.length
  len : d.nodes.val.length = b.nodes.val.length + 1
  nodes : nodesView d = Function.update (nodesView b) z.val (some n)
  blind : blindedView d = blindedView b
  size : d.blinded = b.blinded

theorem append_spec {b : Arena} (hw : Wf b) (hd : Dense b) (n : Node) (hn : isFree n = false)
    (cap : b.nodes.val.length < TAG) :
    ∃ z d, arena.node_arena.NodeArena.insert b n = ok (z, d) ∧ Appended b d z n := by
  obtain ⟨z, d, he, hw', _, ho, hv, hb⟩ := insert_spec b n hw hn (.inr cap)
  obtain ⟨hl, hs⟩ := insert_sizes b hw n z d he
  have hz : nodesView d z.val = some n := by rw [hv, Function.update_self]
  have hlt := nodesView_lt hz
  have hgeq : b.nodes.val.length ≤ z.val := by
    by_contra hh; exact live_iff.mp (hd _ (by omega)) ho
  refine ⟨z, d, he, hw', ?_, by omega, by omega, hv, hb, hs⟩
  intro i hi
  by_cases h : i = z.val
  · rw [h]; exact ⟨_, hz⟩
  · rw [Live, hv, Function.update_of_ne h]; exact hd i (by omega)

theorem Appended.here {b d z n} (h : Appended b d z n) : nodesView d z.val = some n := by
  rw [h.nodes, Function.update_self]

theorem Appended.old {b d z n} (h : Appended b d z n) {i} (hi : Live b i) :
    nodesView d i = nodesView b i := by
  have := hi.lt; have := h.fresh
  rw [h.nodes, Function.update_of_ne (by omega : i ≠ z.val)]

/-- The source index behind each copied slot. Only the values at occupied
destination indices matter. -/
abbrev Origin := Nat → Nat

structure Origins (a b : Arena) (ρ : Origin) : Prop where
  disjoint : ∀ i, Live b i → ¬ Live a (ρ i)
  inj : ∀ i j, Live b i → Live b j → ρ i = ρ j → i = j

theorem Origins.same {a b ρ d} (h : Origins a b ρ) (hl : ∀ i, Live d i → Live b i) : Origins a d ρ :=
  ⟨fun i hi => h.disjoint _ (hl i hi), fun i j hi hj => h.inj i j (hl i hi) (hl j hj)⟩

theorem Origins.pull {A a a' b ρ y n} (h : Origins a b ρ) (hp : Pulled A a a' y n) : Origins a' b ρ :=
  ⟨fun _ hi hx => h.disjoint _ hi (hp.below hx), h.inj⟩

theorem Origins.put {a b ρ d z n} (h : Origins a b ρ) (hd : Appended b d z n)
    {y} (hy : ¬ Live a y) (hne : ∀ i, Live b i → ρ i ≠ y) :
    Origins a d (Function.update ρ z.val y) := by
  have old : ∀ i, Live d i → i ≠ z.val → Live b i := by
    intro i hi he; rwa [Live, hd.nodes, Function.update_of_ne he] at hi
  constructor
  · intro i hi
    by_cases he : i = z.val
    · rw [he, Function.update_self]; exact hy
    · rw [Function.update_of_ne he]; exact h.disjoint _ (old _ hi he)
  · intro i j hi hj he
    by_cases hx : i = z.val <;> by_cases hk : j = z.val
    · exact hx.trans hk.symm
    · rw [hx, Function.update_self, Function.update_of_ne hk] at he
      exact absurd he.symm (hne _ (old _ hj hk))
    · rw [hk, Function.update_self, Function.update_of_ne hx] at he
      exact absurd he (hne _ (old _ hi hx))
    · rw [Function.update_of_ne hx, Function.update_of_ne hk] at he
      exact h.inj _ _ (old _ hi hx) (old _ hj hk) he

end pruning
end reth_trie_sparse.spec
