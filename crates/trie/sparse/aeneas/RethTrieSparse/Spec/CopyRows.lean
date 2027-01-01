import RethTrieSparse.Spec.CopyLayout

/-! # Which arena each child handle belongs to during a copy -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

abbrev Epoch := traits.TrieNodeEpoch

/-- Only the active prefix of a physical branch points into the new arena.
The remaining slots still hold source indices. -/
inductive Finished (A : Arena) (cutoff : Epoch) (b : Arena) (ρ : Origin) (m : Marks) (κ : Owners)
    (p d : Nat) : Child → Child → Prop where
  | hidden {c : Child} (tag : TAG ≤ c.val) (mark : Marked m.words.val (c.val - TAG)) :
      Finished A cutoff b ρ m κ p d c c
  | pruned {c z : Child} {n r ep} (src : c.val < TAG) (cached : nodesView A c.val = some n)
      (state : stateOf n = some (.Cached r ep)) (old : ep < cutoff)
      (tag : TAG ≤ z.val) (value : blindedView b (z.val - TAG) = some r)
      (mark : Marked m.words.val (z.val - TAG)) (owner : κ (z.val - TAG) = (p, d)) :
      Finished A cutoff b ρ m κ p d c z
  | copied {c z : Child} {n r ep} (src : c.val < TAG) (cached : nodesView A c.val = some n)
      (state : stateOf n = some (.Cached r ep)) (young : ¬ ep < cutoff)
      (tag : z.val < TAG) (live : Live b z.val) (origin : ρ z.val = c.val) :
      Finished A cutoff b ρ m κ p d c z

structure Later (b d : Arena) (ρ η : Origin) (m m' : Marks) (κ κ' : Owners) : Prop where
  nodes : ∀ i, Live b i → Live d i ∧ η i = ρ i
  table : ∀ s r, blindedView b s = some r → blindedView d s = some r ∧ κ' s = κ s
  marks : ∀ s, Marked m.words.val s → Marked m'.words.val s

theorem Finished.later {A cutoff b d ρ η m m' κ κ' i k c z} (h : Finished A cutoff b ρ m κ i k c z)
    (hg : Later b d ρ η m m' κ κ') : Finished A cutoff d η m' κ' i k c z := by
  cases h with
  | hidden htag hm => exact .hidden htag (hg.marks _ hm)
  | pruned hs hn hst he ht hv hm ho =>
    obtain ⟨hr, hκ⟩ := hg.table _ _ hv
    exact .pruned hs hn hst he ht hr (hg.marks _ hm) (hκ.trans ho)
  | copied hs hn hst he ht hl ho =>
    obtain ⟨hl', hρ⟩ := hg.nodes _ hl
    exact .copied hs hn hst he ht hl' (hρ.trans ho)

theorem Patch.later {b d i k z} (h : Patch b d i k z) (ρ m κ) : Later b d ρ ρ m m κ κ :=
  ⟨fun _ hi => ⟨(h.live _).mpr hi, rfl⟩, fun s _ hr => ⟨by rwa [h.view], rfl⟩, fun _ he => he⟩

theorem RefAt_unique {a i d x y} (h : RefAt a i d x) (g : RefAt a i d y) : x = y := by
  obtain ⟨_, hn, B, rfl, hx⟩ := h
  obtain ⟨_, hn', D, rfl, hy⟩ := g
  rw [hn] at hn'; cases hn'; rw [hx] at hy; exact Option.some.inj hy

theorem RefAt_live {a i d x} (h : RefAt a i d x) : Live a i := by
  obtain ⟨_, hn, _⟩ := h; exact ⟨_, hn⟩

theorem todo_append (us vs : List Job) (i k : Nat) :
    Todo (us ++ vs) i k ↔ Todo us i k ∨ Todo vs i k := by
  constructor
  · rintro ⟨u, hu, he⟩
    rcases List.mem_append.mp hu with h | h
    · exact .inl ⟨_, h, he⟩
    · exact .inr ⟨_, h, he⟩
  · rintro (⟨u, h, he⟩ | ⟨u, h, he⟩)
    · exact ⟨_, List.mem_append_left _ h, he⟩
    · exact ⟨_, List.mem_append_right _ h, he⟩

/-- On a pending edge, do not interpret the handle in the destination: even an
in-bounds index may refer to an unrelated object there. -/
def Row (A : Arena) (cutoff : Epoch) (a b : Arena) (ρ : Origin) (m : Marks) (κ : Owners)
    (us : List Job) (i d : Nat) (c : Child) : Prop :=
  (Todo us i d ∧ RefAt A (ρ i) d c ∧ (c.val < TAG → Live a c.val)) ∨
  (¬ Todo us i d ∧ ∃ x, RefAt A (ρ i) d x ∧ Finished A cutoff b ρ m κ (ρ i) d x c)

def Rows (A : Arena) (cutoff : Epoch) (a b : Arena) (ρ : Origin) (m : Marks) (κ : Owners)
    (us : List Job) : Prop := ∀ i d c, RefAt b i d c → Row A cutoff a b ρ m κ us i d c

theorem Rows.pending {A t a b ρ m κ us i k c} (hs : Rows A t a b ρ m κ us)
    (h : RefAt b i k c) (ht : Todo us i k) :
    RefAt A (ρ i) k c ∧ (c.val < TAG → Live a c.val) :=
  ((hs _ _ _ h).resolve_right (fun hh => hh.1 ht)).2

theorem Row.later {A t a b ρ m κ us i k c d η m' κ' vs} (h : Row A t a b ρ m κ us i k c)
    (hi : Live b i) (hg : Later b d ρ η m m' κ κ') (ht : Todo vs i k ↔ Todo us i k) :
    Row A t a d η m' κ' vs i k c := by
  rw [Row, (hg.nodes _ hi).2, ht]
  rcases h with h | ⟨hne, x, hx, he⟩
  · exact .inl h
  · exact .inr ⟨hne, _, hx, he.later hg⟩

theorem Rows.place {A t a a' b d ρ η m κ us vs y z n v σ} (hs : Rows A t a b ρ m κ us)
    (src : Source A a) (h : Placed A a a' b d ρ η y z n v) (hp : Prepared b d σ η vs) :
    Rows A t a d η m κ (us ++ vs) := by
  have hg : Later b d ρ η m m κ κ := by
    refine ⟨?_, fun s r he => ⟨by rwa [h.blind], rfl⟩, fun _ he => he⟩
    intro i hi
    obtain ⟨hv, ho⟩ := h.old _ hi
    exact ⟨by rwa [Live, hv], ho⟩
  intro i k c hc
  by_cases hi : Live b i
  · have hold := hc.of_nodes (h.old _ hi).1
    exact (hs _ _ _ hold).later hi hg (by rw [todo_append, or_iff_left (hp.not_old hi k)])
  · obtain ⟨_, hn, B, rfl, hget⟩ := hc
    have hBa := (h.fresh_node src hn hi).2 B rfl
    have orig : RefAt A (η i) k c := ⟨_, src.old _ _ hBa, B, rfl, hget⟩
    exact .inl ⟨(todo_append _ _ _ _).mpr (.inr (hp.pending _ _ hn hi k)), orig,
      fun hlt => src.down _ _ ⟨_, hBa⟩ (ref_child orig hlt)⟩

theorem Rows.complete {A t a b ρ m κ us i k c} (hs : Rows A t a b ρ m κ us)
    (h : RefAt b i k c) (ht : ¬ Todo us i k) :
    ∃ x, RefAt A (ρ i) k x ∧ Finished A t b ρ m κ (ρ i) k x c :=
  ((hs _ _ _ h).resolve_left (fun hh => ht hh.1)).2

theorem Rows.pop {A t a b ρ m κ us u σ} (hs : Rows A t a b ρ m κ (us ++ [u]))
    (hf : FrameOK b σ ρ u) (hd : u.pos = (setBits u.mask).length) :
    Rows A t a b ρ m κ us := by
  obtain ⟨_, B, hat, _, hlen⟩ := hf.data
  intro i k c hc
  have hne : ¬ (u.branch.val = i ∧ u.pos ≤ k) := by
    rintro ⟨rfl, hle⟩
    obtain ⟨_, hn, _, rfl, hx⟩ := hc
    rw [hat.branch] at hn; cases hn
    have := (List.getElem?_eq_some_iff.mp hx).1
    omega
  have h0 := hs _ _ _ hc
  rwa [Row, Todo.last, or_iff_left hne] at h0


/-- Advancing one cursor removes exactly one pending edge. On a move, the fresh
frame is already present in both lists here. -/
def Advance (us vs : List Job) (w d : Nat) :=
  ∀ i k, Todo vs i k ↔ Todo us i k ∧ ¬ (i = w ∧ k = d)

theorem Stepped.add {b σ ρ us u v d η more} (h : Stepped u v) (hs : StackOK b σ ρ (us ++ [u]))
    (hp : Prepared b d σ η more) :
    Advance ((us ++ [u]) ++ more) ((us ++ [v]) ++ more) u.branch.val u.pos := by
  intro i k
  rw [todo_append (us ++ [v]) more, todo_append (us ++ [u]) more, h.todo hs]
  have hl := (hs.frames u (by simp)).live
  by_cases hi : i = u.branch.val
  · subst i; simp [hp.not_old hl]
  · simp [hi]

/-- A pruned slot and a copied slot repair the same kind of frontier hole. In
particular a second pending slot cannot name the drained child, nor the physical
branch that was drained with it. -/
theorem Rows.repair {A t a b ρ m κ us vs w d z a' b' y n σ root} (hs : Rows A t a b ρ m κ us)
    (h : Input A σ root) (src : Source A a) (orig : Origins a' b ρ) (adv : Advance us vs w d)
    (hp : Pulled A a a' y n) (old : RefAt A (ρ w) d y) (hw : Live b w)
    (patch : Patch b b' w d z) (hf : Finished A t b ρ m κ (ρ w) d y z) :
    Rows A t a' b' ρ m κ vs := by
  intro i k c hc
  by_cases hit : i = w ∧ k = d
  · obtain ⟨rfl, rfl⟩ := hit
    have heq := patch.atCell hc ⟨rfl, rfl⟩
    subst c
    exact .inr ⟨fun hh => ((adv _ _).mp hh).2 ⟨rfl, rfl⟩, y, old, hf.later (patch.later _ _ _)⟩
  have hbefore := (patch.cell hc).resolve_left (fun he => hit ⟨he.1, he.2.1⟩)
  have ht : Todo vs i k ↔ Todo us i k := by rw [adv, and_iff_left hit]
  rcases hs _ _ _ hbefore with ⟨hraw, hA, hl⟩ | ⟨hclosed, x, hx, he⟩
  · refine .inl ⟨ht.mpr hraw, hA, ?_⟩
    intro hlt
    have hne : c.val ≠ y.val := by
      intro eq
      have hcy : c = y := UScalar.eq_of_val_eq eq
      subst c
      obtain ⟨hi, hk⟩ := h.unique hA old
      exact hit ⟨orig.inj _ _ (RefAt_live hbefore) hw hi, hk⟩
    obtain ⟨_, hn, _, rfl, hget⟩ := hA
    exact hp.not_child src hn (List.mem_of_getElem? hget) hlt (hl hlt) hne h.forest.uniq
  · exact .inr ⟨mt ht.mp hclosed, _, hx, he.later (patch.later _ _ _)⟩

theorem Rows.mark {A t a b ρ m κ us vs w d c} {m' : Marks} (hs : Rows A t a b ρ m κ us)
    (had : Advance us vs w d) (hc : RefAt b w d c) (hraw : Todo us w d) (ht : TAG ≤ c.val)
    (hm : ∀ i, Marked m'.words.val i ↔ Marked m.words.val i ∨ i = c.val - TAG) :
    Rows A t a b ρ m' κ vs := by
  have hg : Later b b ρ ρ m m' κ κ :=
    ⟨fun _ hl => ⟨hl, rfl⟩, fun _ _ he => ⟨he, rfl⟩, fun i hi => (hm i).mpr (.inl hi)⟩
  intro i k z hz
  by_cases hit : i = w ∧ k = d
  · obtain ⟨rfl, rfl⟩ := hit
    have he := RefAt_unique hz hc; subst z
    exact .inr ⟨fun he => ((had _ _).mp he).2 ⟨rfl, rfl⟩, c, (hs.pending hc hraw).1,
      .hidden ht ((hm _).mpr (.inr rfl))⟩
  · exact (hs _ _ _ hz).later (RefAt_live hz) hg (by rw [had, and_iff_left hit])

theorem Rows.table {A t a b ρ m κ us d m' κ'} (h : Rows A t a b ρ m κ us)
    (hv : nodesView d = nodesView b) (hg : Later b d ρ ρ m m' κ κ') : Rows A t a d ρ m' κ' us := by
  intro i k c hc
  have hx := hc.of_nodes (a := b) (by rw [hv])
  exact (h _ _ _ hx).later (RefAt_live hx) hg Iff.rfl

theorem tracked_at_end {A t a b ρ m κ} (h : Rows A t a b ρ m κ []) : sweep.Tracked b m.words.val := by
  intro i k c hc ht
  obtain ⟨x, -, he⟩ := h.complete hc (by simp [Todo])
  cases he with
  | hidden _ hmark | pruned _ _ _ _ _ _ hmark _ => exact hmark
  | copied _ _ _ _ hlt => exact absurd hlt (Nat.not_lt.mpr ht)


theorem Layout.drop {A a b a' d ρ y n} (h : Layout A a b ρ) (hp : Pulled A a a' y n)
    (hw : Wf d) (hv : nodesView d = nodesView b) (hn : d.nodes = b.nodes)
    (hs : d.blinded.val.length ≤ b.blinded.val.length + 1) : Layout A a' d ρ := by
  have hcount := hp.count
  have hwidth : 1 ≤ width n := Nat.le_add_right _ _
  refine ⟨hp.source, hw, h.dense.change (by rw [hn]) (fun i hi => by rwa [Live, hv]),
    (h.origins.pull hp).same (fun i hi => by rwa [Live, hv] at hi), ?_, ?_, ?_, h.capSide⟩
  · intro i v hi
    rw [hv] at hi
    obtain ⟨u, hu, he⟩ := h.headers _ _ hi
    exact ⟨_, hu, he.transfer (fun _ _ hx => ⟨⟨_, by rwa [hv]⟩, rfl⟩)⟩
  · rw [hn]; have := h.bound; omega
  · have := h.room; omega

theorem Table.mark {A b m κ s} {m' : Marks} (h : Table A b m κ) (ht : ∃ r, blindedView b s = some r)
    (hl : m'.words.val.length * 64 ≤ TAG)
    (hm : ∀ i, Marked m'.words.val i ↔ Marked m.words.val i ∨ i = s) : Table A b m' κ := by
  refine ⟨h.legacy, h.owners, hl, ?_⟩
  intro i hi
  rcases (hm i).mp hi with hi | rfl
  · exact h.marked i hi
  · exact ht

theorem Table.insert {A b m κ d s r} {m' : Marks} {σ} (h : Table A b m κ) (hr : Realizes A σ)
    (hv : nodesView d = nodesView b) (hf : blindedView b s = none)
    (he : blindedView d = Function.update (blindedView b) s (some r))
    (hl : m'.words.val.length * 64 ≤ TAG)
    (hm : ∀ i, Marked m'.words.val i ↔ Marked m.words.val i ∨ i = s)
    (ρ : Origin) (p k : Nat) :
    let κ' := Function.update κ s (p, k)
    Table A d m' κ' ∧ Later b d ρ ρ m m' κ κ' := by
  let κ' := Function.update κ s (p, k)
  have le := blind_extends hf he
  have old : ∀ i v, blindedView b i = some v → κ' i = κ i := by
    intro i v hi
    have hne : i ≠ s := by rintro rfl; rw [hf] at hi; contradiction
    exact Function.update_of_ne hne _ _
  refine ⟨⟨fun _ _ hi => le _ _ (h.legacy _ _ hi), ?_, hl, ?_⟩, ⟨?_, ?_, fun i hi => (hm i).mpr (.inl hi)⟩⟩
  · intro i j c hc ht
    obtain ⟨_, h0⟩ := h.live hr hc ht
    exact (old _ _ h0).trans (h.owners _ _ _ hc ht)
  · intro i hi
    rcases (hm i).mp hi with hi | rfl
    · obtain ⟨_, h0⟩ := h.marked i hi
      exact ⟨_, le _ _ h0⟩
    · exact ⟨_, by rw [he, Function.update_self]⟩
  · exact fun i hi => ⟨by rwa [Live, hv], rfl⟩
  · exact fun _ _ hi => ⟨le _ _ hi, old _ _ hi⟩

/-- The copying invariant, including the never-pruned destination root. -/
structure Copying (A : Arena) (σ : Image) (root : Idx) (cutoff : Epoch) (newRoot : Idx)
    (a b : Arena) (ρ : Origin) (m : Marks) (κ : Owners) (us : List Job) : Prop where
  layout : Layout A a b ρ
  table : Table A b m κ
  stack : StackOK b σ ρ us
  rows : Rows A cutoff a b ρ m κ us
  live : Live b newRoot.val
  rootEq : ρ newRoot.val = root.val

/-- At most one new frame of weight 17 is created when we drain a node.
Even visiting an existing blinded edge strictly reduces the remaining work. -/
def budget (a : Arena) (us : List Job) := 18 * occupied a + work us

theorem work_append (us vs : List Job) : work (us ++ vs) = work us + work vs := by
  simp [work]

theorem work_last (us : List Job) (u : Job) : work (us ++ [u]) = work us + u.weight := by
  simp [work]

theorem Stepped.less {us : List Job} {u v} (h : Stepped u v) (hl : u.pos < (setBits u.mask).length)
    {a a' : Arena} (hle : occupied a' ≤ occupied a) : budget a' (us ++ [v]) < budget a (us ++ [u]) := by
  rw [budget, budget, work_last, work_last]
  have := h.decreases hl; omega

theorem Stepped.more {us : List Job} {u v} (h : Stepped u v) (hl : u.pos < (setBits u.mask).length)
    {A a a' b d σ η more y n} (hp : Pulled A a a' y n) (hnew : Prepared b d σ η more) :
    budget a' ((us ++ [v]) ++ more) < budget a (us ++ [u]) := by
  rw [budget, budget, work_append, work_last, work_last]
  have := h.decreases hl
  have := hp.count
  have := hnew.weight
  have : 1 ≤ width n := Nat.le_add_right _ _
  omega

end pruning
end reth_trie_sparse.spec
