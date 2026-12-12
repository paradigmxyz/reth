import RethTrieSparse.Spec.UpdInv

/-! # Shape invariants across a split

`split_and_insert_leaf` shortens the node at the cursor head, adds a leaf, a branch over the two and
possibly an extension above it, and `replace_head_index` then points the parent slot (or the root)
at the new node. `SplitShape` records the nodes the split leaves behind; `split_root_inv` and
`split_parent_inv` show the arena then satisfies `SeekOK`, `UniqParent` and `ChildNodup` again. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse

def SeekOKAt (a : Arena) (n : Node) : Prop :=
  n ≠ .TakenSubtrie ∧ (∀ s, n ≠ .Subtrie s) ∧
    (∀ k c s, n = .Extension k c s → k.nibbles ≠ [] ∧
      ∀ j : arena.node_arena.Index, c = .Revealed j → ∃ B, nodesView a j.val = some (.Branch B)) ∧
    (∀ B, n = .Branch B → (childrenOf B).length = popcount16 (maskOf B) ∧
      ∀ c ∈ childrenOf B, c.val < TAG → ∃ m, nodesView a c.val = some m)

theorem seekOKAt_mono {a a1 : Arena} {n : Node} (h : SeekOKAt a n)
    (hbr : ∀ k (j : arena.node_arena.Index) s B, n = .Extension k (.Revealed j) s →
      nodesView a j.val = some (.Branch B) → ∃ B', nodesView a1 j.val = some (.Branch B'))
    (hocc : ∀ B (c : arena.node_arena.BranchChild), n = .Branch B → c ∈ childrenOf B → c.val < TAG →
      ∀ m, nodesView a c.val = some m → ∃ m', nodesView a1 c.val = some m') : SeekOKAt a1 n := by
  obtain ⟨g1, g2, g3, g4⟩ := h
  refine ⟨g1, g2, fun k c s he => ⟨(g3 k c s he).1, fun j hj => ?_⟩, fun B hB => ⟨(g4 B hB).1, fun c hc hcT => ?_⟩⟩
  · subst hj; obtain ⟨B, hB⟩ := (g3 k _ s he).2 j rfl
    exact hbr k j s B he hB
  · obtain ⟨m, hm⟩ := (g4 B hB).2 c hc hcT
    exact hocc B c hB hc hcT m hm

def A1Case (a a1 : Arena) (ei : Nat) : Prop :=
  (∃ s v k k', nodesView a ei = some (.Leaf s v k) ∧
      nodesView a1 = Function.update (nodesView a) ei (some (.Leaf .Dirty v k'))) ∨
  (∃ (k : nybbles.nibbles.Nibbles) (ch : arena.node_arena.Index) (s : State) (B : BranchData)
      (k' : nybbles.nibbles.Nibbles), nodesView a ei = some (.Extension k (.Revealed ch) s) ∧
      nodesView a ch.val = some (.Branch B) ∧ k'.nibbles ≠ [] ∧
      nodesView a1 = Function.update (Function.update (nodesView a) ei (some (.Extension k' (.Revealed ch) .Dirty)))
        ch.val (some (withState (.Branch B) .Dirty))) ∨
  (∃ (k : nybbles.nibbles.Nibbles) (ch : arena.node_arena.Index) (s : State) (B : BranchData), nodesView a ei = some (.Extension k (.Revealed ch) s) ∧
      nodesView a ch.val = some (.Branch B) ∧
      nodesView a1 = Function.update (Function.update (nodesView a) ch.val none) ei
        (some (withState (.Branch B) .Dirty)))


theorem a1_inv_ext {a a1 : Arena} {ei : Nat} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    {k k' : nybbles.nibbles.Nibbles} {ch : arena.node_arena.Index} {s s' : State} {B : BranchData}
    (hn : nodesView a ei = some (.Extension k (.Revealed ch) s)) (hB : nodesView a ch.val = some (.Branch B))
    (hk' : k'.nibbles ≠ [])
    (hv1 : nodesView a1 = Function.update (Function.update (nodesView a) ei (some (.Extension k' (.Revealed ch) s')))
        ch.val (some (withState (.Branch B) .Dirty))) :
    SeekOK a1 ∧ UniqParent a1 ∧ ChildNodup a1 ∧ ∀ p q, ChildOf a1 p q ↔ ChildOf a p q := by
  have hce : ch.val ≠ ei := by intro h; rw [h, hn] at hB; cases hB
  have hc : ∀ p q, ChildOf a1 p q ↔ ChildOf a p q := by
    intro p q; unfold ChildOf
    by_cases hpc : p = ch.val
    · subst hpc; rw [hv1, Function.update_self, hB]; simp [withState, childrenOf]
    by_cases hpEi : p = ei
    · subst hpEi; rw [hv1, Function.update_of_ne hpc, Function.update_self, hn]; simp
    · rw [hv1, Function.update_of_ne hpc, Function.update_of_ne hpEi]
  have hocc : ∀ (j : Nat) m, nodesView a j = some m → ∃ m', nodesView a1 j = some m' := by
    intro j m hj
    by_cases h1 : j = ch.val
    · subst h1; rw [hv1, Function.update_self]; exact ⟨_, rfl⟩
    by_cases h2 : j = ei
    · subst h2; rw [hv1, Function.update_of_ne h1, Function.update_self]; exact ⟨_, rfl⟩
    · rw [hv1, Function.update_of_ne h1, Function.update_of_ne h2]; exact ⟨m, hj⟩
  have hbr : ∀ (j : Nat) B0, nodesView a j = some (.Branch B0) → ∃ B', nodesView a1 j = some (.Branch B') := by
    intro j B0 hj
    by_cases h1 : j = ch.val
    · subst h1; rw [hv1, Function.update_self]; exact ⟨_, rfl⟩
    by_cases h2 : j = ei
    · subst h2; rw [hn] at hj; cases hj
    · rw [hv1, Function.update_of_ne h1, Function.update_of_ne h2]; exact ⟨B0, hj⟩
  refine ⟨fun w n hw => ?_, fun p q y h1 h2 => hU p q y ((hc p y).mp h1) ((hc q y).mp h2), fun w B0 hB0 => ?_, hc⟩
  · by_cases h1 : w = ch.val
    · subst h1; rw [hv1, Function.update_self] at hw; cases hw
      obtain ⟨-, -, -, g4⟩ := hok _ _ hB
      refine ⟨by simp [withState], by simp [withState], by simp [withState], fun B1 hB1 => ?_⟩
      simp only [withState, arena.nodes.ArenaSparseNode.Branch.injEq] at hB1; subst hB1
      refine ⟨(g4 B rfl).1, fun c hc hcT => ?_⟩
      obtain ⟨m, hm⟩ := (g4 B rfl).2 c hc hcT
      exact hocc _ _ hm
    by_cases h2 : w = ei
    · subst h2; rw [hv1, Function.update_of_ne h1, Function.update_self] at hw; cases hw
      refine ⟨by simp, by simp, fun k0 c0 s0 he => ?_, by simp⟩
      simp only [arena.nodes.ArenaSparseNode.Extension.injEq] at he; obtain ⟨rfl, rfl, rfl⟩ := he
      refine ⟨hk', fun j hj => ?_⟩
      cases hj; rw [hv1, Function.update_self]; exact ⟨_, rfl⟩
    · rw [hv1, Function.update_of_ne h1, Function.update_of_ne h2] at hw
      exact seekOKAt_mono (hok w n hw) (fun _ j _ B0 _ hj => hbr j.val B0 hj) (fun _ c _ _ _ m hm => hocc _ m hm)
  · by_cases h1 : w = ch.val
    · subst h1; rw [hv1, Function.update_self] at hB0
      simp only [withState, Option.some.injEq, arena.nodes.ArenaSparseNode.Branch.injEq] at hB0; subst hB0
      exact fun d1 d2 c h1 h2 hT => hnd _ _ hB d1 d2 c h1 h2 hT
    by_cases h2 : w = ei
    · subst h2; rw [hv1, Function.update_of_ne h1, Function.update_self] at hB0; cases hB0
    · rw [hv1, Function.update_of_ne h1, Function.update_of_ne h2] at hB0; exact hnd _ _ hB0


theorem a1_inv_merge {a a1 : Arena} {ei : Nat} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    {k : nybbles.nibbles.Nibbles} {ch : arena.node_arena.Index} {s : State} {B : BranchData}
    (hn : nodesView a ei = some (.Extension k (.Revealed ch) s)) (hB : nodesView a ch.val = some (.Branch B))
    (hv1 : nodesView a1 = Function.update (Function.update (nodesView a) ch.val none) ei
        (some (withState (.Branch B) .Dirty))) :
    SeekOK a1 ∧ UniqParent a1 ∧ ChildNodup a1 ∧ ∀ p y, ChildOf a1 p y → ∃ p', ChildOf a p' y := by
  have hce : ch.val ≠ ei := by intro h; rw [h, hn] at hB; cases hB
  have hec : ChildOf a ei ch.val := Or.inl ⟨k, ch, s, hn, rfl⟩
  have honly : ∀ p, ChildOf a p ch.val → p = ei := fun p hp => hU p ei _ hp hec
  have hcase : ∀ p q, ChildOf a1 p q → (p ≠ ei ∧ p ≠ ch.val ∧ ChildOf a p q) ∨ (p = ei ∧ ChildOf a ch.val q) := by
    intro p q hpq
    by_cases hpEi : p = ei
    · subst hpEi; right; refine ⟨rfl, ?_⟩
      rcases hpq with ⟨k0, j, s0, hp, -⟩ | ⟨b, j, hp, hm, hT, hj⟩
      · rw [hv1, Function.update_self] at hp; simp [withState] at hp
      · rw [hv1, Function.update_self] at hp
        simp only [withState, Option.some.injEq, arena.nodes.ArenaSparseNode.Branch.injEq] at hp; subst hp
        exact Or.inr ⟨B, j, hB, hm, hT, hj⟩
    by_cases hpc : p = ch.val
    · subst hpc; exfalso
      rcases hpq with ⟨k0, j, s0, hp, -⟩ | ⟨b, j, hp, -⟩ <;>
        rw [hv1, Function.update_of_ne hpEi, Function.update_self] at hp <;> cases hp
    · left; refine ⟨hpEi, hpc, ?_⟩
      have hv : nodesView a1 p = nodesView a p := by rw [hv1, Function.update_of_ne hpEi, Function.update_of_ne hpc]
      unfold ChildOf at hpq ⊢; rw [hv] at hpq; exact hpq
  have hocc : ∀ (j : Nat) m, j ≠ ch.val → nodesView a j = some m → ∃ m', nodesView a1 j = some m' := by
    intro j m h1 hj
    by_cases h2 : j = ei
    · subst h2; rw [hv1, Function.update_self]; exact ⟨_, rfl⟩
    · rw [hv1, Function.update_of_ne h2, Function.update_of_ne h1]; exact ⟨m, hj⟩
  refine ⟨fun w n hw => ?_, fun p q y h1 h2 => ?_, fun w B0 hB0 => ?_, fun p y h => ?_⟩
  rotate_left 3
  · rcases hcase p y h with ⟨-, -, h'⟩ | ⟨-, h'⟩
    · exact ⟨p, h'⟩
    · exact ⟨_, h'⟩
  · by_cases h2 : w = ei
    · subst h2; rw [hv1, Function.update_self] at hw; cases hw
      obtain ⟨-, -, -, g4⟩ := hok _ _ hB
      refine ⟨by simp [withState], by simp [withState], by simp [withState], fun B1 hB1 => ?_⟩
      simp only [withState, arena.nodes.ArenaSparseNode.Branch.injEq] at hB1; subst hB1
      refine ⟨(g4 B rfl).1, fun c hc hcT => ?_⟩
      obtain ⟨m, hm⟩ := (g4 B rfl).2 c hc hcT
      have hcc : c.val ≠ ch.val := by
        intro h
        have := honly ch.val (Or.inr ⟨B, c, hB, hc, hcT, h⟩)
        exact hce this
      exact hocc _ _ hcc hm
    by_cases h1 : w = ch.val
    · subst h1; rw [hv1, Function.update_of_ne h2, Function.update_self] at hw; cases hw
    · rw [hv1, Function.update_of_ne h2, Function.update_of_ne h1] at hw
      refine seekOKAt_mono (hok w n hw) (fun k0 j s0 B0 he hj => ?_) (fun B0 c he hc hcT m hm => ?_)
      · subst he
        have hjc : j.val ≠ ch.val := fun h => h2 (honly w (Or.inl ⟨k0, j, s0, hw, h⟩))
        have hje : j.val ≠ ei := by intro h; rw [h, hn] at hj; cases hj
        exact ⟨B0, by rw [hv1, Function.update_of_ne hje, Function.update_of_ne hjc]; exact hj⟩
      · subst he
        have hcc : c.val ≠ ch.val := fun h => h2 (honly w (Or.inr ⟨B0, c, hw, hc, hcT, h⟩))
        exact hocc _ _ hcc hm
  · rcases hcase p y h1 with ⟨hp1, hp2, hp3⟩ | ⟨rfl, hp3⟩ <;> rcases hcase q y h2 with ⟨hq1, hq2, hq3⟩ | ⟨rfl, hq3⟩
    · exact hU p q y hp3 hq3
    · exact absurd (hU p ch.val y hp3 hq3) hp2
    · exact absurd (hU q ch.val y hq3 hp3) hq2
    · rfl
  · by_cases h2 : w = ei
    · subst h2; rw [hv1, Function.update_self] at hB0
      simp only [withState, Option.some.injEq, arena.nodes.ArenaSparseNode.Branch.injEq] at hB0; subst hB0
      exact fun d1 d2 c h1 h2 hT => hnd _ _ hB d1 d2 c h1 h2 hT
    by_cases h1 : w = ch.val
    · subst h1; rw [hv1, Function.update_of_ne h2, Function.update_self] at hB0; cases hB0
    · rw [hv1, Function.update_of_ne h2, Function.update_of_ne h1] at hB0; exact hnd _ _ hB0


theorem a1_inv {a a1 : Arena} {ei : Nat} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (h : A1Case a a1 ei) :
    SeekOK a1 ∧ UniqParent a1 ∧ ChildNodup a1 ∧ (∃ m, nodesView a1 ei = some m) ∧
      (∀ w, nodesView a1 w ≠ nodesView a w → w = ei ∨ ChildOf a ei w) ∧
      ∀ p y, ChildOf a1 p y → ∃ p', ChildOf a p' y := by
  rcases h with ⟨s, v, k, k', hn, hv1⟩ | ⟨k, ch, s, B, k', hn, hB, hk', hv1⟩ | ⟨k, ch, s, B, hn, hB, hv1⟩
  · obtain ⟨h1, h2, h3⟩ := inv_update_leaf hv1 hn (by intros; simp) (by intros; simp) hok hU hnd
    have hc := childOf_update_leaf hv1 hn (by intros; simp) (by intros; simp)
    refine ⟨h1, h2, h3, ⟨_, by rw [hv1, Function.update_self]⟩, fun w hw => ?_, fun p y h => ⟨p, (hc p y).mp h⟩⟩
    by_cases hw' : w = ei
    · exact Or.inl hw'
    · rw [hv1, Function.update_of_ne hw'] at hw; exact absurd rfl hw
  · obtain ⟨h1, h2, h3, hc⟩ := a1_inv_ext hok hU hnd hn hB hk' hv1
    have hce : ch.val ≠ ei := by intro h; rw [h, hn] at hB; cases hB
    refine ⟨h1, h2, h3, ⟨_, by rw [hv1, Function.update_of_ne hce.symm, Function.update_self]⟩, fun w hw => ?_,
      fun p y h => ⟨p, (hc p y).mp h⟩⟩
    by_cases hw' : w = ei
    · exact Or.inl hw'
    by_cases hwc : w = ch.val
    · exact Or.inr (Or.inl ⟨k, ch, s, hn, hwc.symm⟩)
    · rw [hv1, Function.update_of_ne hwc, Function.update_of_ne hw'] at hw; exact absurd rfl hw
  · obtain ⟨h1, h2, h3, hc⟩ := a1_inv_merge hok hU hnd hn hB hv1
    refine ⟨h1, h2, h3, ⟨_, by rw [hv1, Function.update_self]⟩, fun w hw => ?_, hc⟩
    by_cases hw' : w = ei
    · exact Or.inl hw'
    by_cases hwc : w = ch.val
    · exact Or.inr (Or.inl ⟨k, ch, s, hn, hwc.symm⟩)
    · rw [hv1, Function.update_of_ne hw', Function.update_of_ne hwc] at hw; exact absurd rfl hw


def SplitShape (a a4 : Arena) (ei nb : arena.node_arena.Index) : Prop :=
  ∃ (a1 : Arena) (z1 z2 : arena.node_arena.Index) (lf : Node) (NB : BranchData),
    A1Case a a1 ei.val ∧ nodesView a1 z1.val = none ∧ nodesView a1 z2.val = none ∧ z1.val ≠ z2.val ∧
    z1.val < TAG ∧ z2.val < TAG ∧ (∃ s v k, lf = .Leaf s v k) ∧
    (childrenOf NB = [ei, z1] ∨ childrenOf NB = [z1, ei]) ∧ popcount16 (maskOf NB) = 2 ∧
    ((nb = z2 ∧ nodesView a4 = Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
        (some (.Branch NB))) ∨
     (∃ k s, k.nibbles ≠ [] ∧ nodesView a1 nb.val = none ∧ nb.val ≠ z1.val ∧ nb.val ≠ z2.val ∧
       nodesView a4 = Function.update (Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
         (some (.Branch NB))) nb.val (some (.Extension k (.Revealed z2) s))))

/-- What the split leaves behind: the arena after the split, before the parent is repointed. -/
theorem split4_inv {a1 a4 : Arena} (hok : SeekOK a1) (hnd : ChildNodup a1)
    {ei nb z1 z2 : arena.node_arena.Index} {lf : Node} {NB : BranchData}
    (he1 : ∃ m, nodesView a1 ei.val = some m) (heT : ei.val < TAG)
    (hz1 : nodesView a1 z1.val = none) (hz2 : nodesView a1 z2.val = none) (hz12 : z1.val ≠ z2.val)
    (hz1T : z1.val < TAG) (hz2T : z2.val < TAG) (hlf : ∃ s v k, lf = .Leaf s v k)
    (hNB : childrenOf NB = [ei, z1] ∨ childrenOf NB = [z1, ei]) (hpop : popcount16 (maskOf NB) = 2)
    (h4 : (nb = z2 ∧ nodesView a4 = Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
        (some (.Branch NB))) ∨
     (∃ k s, k.nibbles ≠ [] ∧ nodesView a1 nb.val = none ∧ nb.val ≠ z1.val ∧ nb.val ≠ z2.val ∧
       nodesView a4 = Function.update (Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
         (some (.Branch NB))) nb.val (some (.Extension k (.Revealed z2) s)))) :
    SeekOK a4 ∧ ChildNodup a4 ∧ nodesView a1 nb.val = none ∧ nb.val ≠ z1.val ∧ (∃ m, nodesView a4 nb.val = some m) ∧
      (∀ w m, nodesView a1 w = some m → nodesView a4 w = some m) ∧
      (∀ p y, ChildOf a4 p y → (nodesView a1 p ≠ none ∧ ChildOf a1 p y) ∨ (p = z2.val ∧ (y = ei.val ∨ y = z1.val)) ∨
        (p = nb.val ∧ nb.val ≠ z2.val ∧ y = z2.val)) := by
  obtain ⟨m1, hm1⟩ := he1
  have he1 : ei.val ≠ z1.val := by intro h; rw [h, hz1] at hm1; cases hm1
  have he2 : ei.val ≠ z2.val := by intro h; rw [h, hz2] at hm1; cases hm1
  -- a common description of a4 off the fresh slots
  obtain ⟨hnb1, hv4z1, hv4z2, hv4nb, hv4o, hnbx⟩ : nodesView a1 nb.val = none ∧ nodesView a4 z1.val = some lf ∧
      nodesView a4 z2.val = some (.Branch NB) ∧
      (nb.val ≠ z2.val → ∃ k s, k.nibbles ≠ [] ∧ nb.val ≠ z1.val ∧ nodesView a4 nb.val = some (.Extension k (.Revealed z2) s)) ∧
      (∀ w, w ≠ z1.val → w ≠ z2.val → w ≠ nb.val → nodesView a4 w = nodesView a1 w) ∧ (nb.val = z2.val ∨ nb.val ≠ z2.val) := by
    rcases h4 with ⟨rfl, hv⟩ | ⟨k, s, hk, hnb, hn1, hn2, hv⟩
    · refine ⟨hz2, by rw [hv, Function.update_of_ne hz12, Function.update_self], by rw [hv, Function.update_self],
        fun h => absurd rfl h, fun w h1 h2 _ => by rw [hv, Function.update_of_ne h2, Function.update_of_ne h1], Or.inl rfl⟩
    · refine ⟨hnb, by rw [hv, Function.update_of_ne hn1.symm, Function.update_of_ne hz12, Function.update_self],
        by rw [hv, Function.update_of_ne hn2.symm, Function.update_self], fun _ => ⟨k, s, hk, hn1, by rw [hv, Function.update_self]⟩,
        fun w h1 h2 h3 => by rw [hv, Function.update_of_ne h3, Function.update_of_ne h2, Function.update_of_ne h1], Or.inr hn2⟩
  have hkeep : ∀ w m, nodesView a1 w = some m → nodesView a4 w = some m := by
    intro w m hw
    have h1 : w ≠ z1.val := by intro h; rw [h, hz1] at hw; cases hw
    have h2 : w ≠ z2.val := by intro h; rw [h, hz2] at hw; cases hw
    have h3 : w ≠ nb.val := by intro h; rw [h, hnb1] at hw; cases hw
    rw [hv4o w h1 h2 h3]; exact hw
  have hnbocc : ∃ m, nodesView a4 nb.val = some m := by
    by_cases h : nb.val = z2.val
    · rw [h]; exact ⟨_, hv4z2⟩
    · obtain ⟨k, s, -, -, hx⟩ := hv4nb h; exact ⟨_, hx⟩
  have hNBm : ∀ c ∈ childrenOf NB, c.val = ei.val ∨ c.val = z1.val := by
    intro c hc; rcases hNB with h | h <;> rw [h] at hc <;> simp at hc <;> rcases hc with rfl | rfl <;> simp
  have hnbz1 : nb.val ≠ z1.val := by
    by_cases h : nb.val = z2.val
    · rw [h]; exact hz12.symm
    · exact (hv4nb h).choose_spec.choose_spec.2.1
  refine ⟨fun w n hw => ?_, fun w B hB => ?_, hnb1, hnbz1, hnbocc, hkeep, fun p y hpy => ?_⟩
  · by_cases h1 : w = z1.val
    · subst h1; rw [hv4z1] at hw; cases hw; obtain ⟨s, v, k, rfl⟩ := hlf; exact ⟨by simp, by simp, by simp, by simp⟩
    by_cases h2 : w = z2.val
    · subst h2; rw [hv4z2] at hw; cases hw
      refine ⟨by simp, by simp, by simp, fun B hB => ?_⟩
      simp only [arena.nodes.ArenaSparseNode.Branch.injEq] at hB; subst hB
      refine ⟨by rcases hNB with h | h <;> rw [h, hpop] <;> rfl, fun c hc _ => ?_⟩
      rcases hNBm c hc with h | h <;> rw [h]
      · exact ⟨_, hkeep _ _ hm1⟩
      · exact ⟨_, hv4z1⟩
    by_cases h3 : w = nb.val
    · subst h3
      obtain ⟨k, s, hk, -, hx⟩ := hv4nb h2
      rw [hx] at hw; cases hw
      refine ⟨by simp, by simp, fun k0 c0 s0 he => ?_, by simp⟩
      simp only [arena.nodes.ArenaSparseNode.Extension.injEq] at he; obtain ⟨rfl, rfl, rfl⟩ := he
      exact ⟨hk, fun j hj => by cases hj; exact ⟨_, hv4z2⟩⟩
    · rw [hv4o w h1 h2 h3] at hw
      exact seekOKAt_mono (hok w n hw) (fun _ j _ B0 _ hj => ⟨B0, hkeep _ _ hj⟩) (fun _ c _ _ _ m hm => ⟨m, hkeep _ _ hm⟩)
  · by_cases h1 : w = z1.val
    · subst h1; rw [hv4z1] at hB; obtain ⟨s, v, k, rfl⟩ := hlf; cases hB
    by_cases h2 : w = z2.val
    · subst h2; rw [hv4z2] at hB; cases hB
      intro d1 d2 c g1 g2 _
      rcases hNB with h | h <;> rw [h] at g1 g2 <;>
        (match d1, d2 with
         | 0, 0 => rfl
         | 0, 1 => simp at g1 g2; subst g1; subst g2; exact absurd rfl he1
         | 1, 0 => simp at g1 g2; subst g1; subst g2; exact absurd rfl he1
         | 1, 1 => rfl
         | d1 + 2, _ => simp at g1
         | _, d2 + 2 => simp at g2)
    by_cases h3 : w = nb.val
    · subst h3
      obtain ⟨k, s, hk, -, hx⟩ := hv4nb h2
      rw [hx] at hB; cases hB
    · rw [hv4o w h1 h2 h3] at hB; exact hnd w B hB
  · by_cases h1 : p = z1.val
    · subst h1; exfalso; obtain ⟨s, v, k, rfl⟩ := hlf
      rcases hpy with ⟨k0, j, s0, hp, -⟩ | ⟨b, j, hp, -⟩ <;> rw [hv4z1] at hp <;> cases hp
    by_cases h2 : p = z2.val
    · subst h2; right; left; refine ⟨rfl, ?_⟩
      rcases hpy with ⟨k0, j, s0, hp, -⟩ | ⟨b, j, hp, hm, -, rfl⟩ <;> rw [hv4z2] at hp <;> cases hp
      exact hNBm j hm
    by_cases h3 : p = nb.val
    · subst h3; right; right
      obtain ⟨k, s, hk, -, hx⟩ := hv4nb h2
      rcases hpy with ⟨k0, j, s0, hp, rfl⟩ | ⟨b, j, hp, -⟩ <;> rw [hx] at hp <;> cases hp
      exact ⟨rfl, h2, rfl⟩
    · left
      have hv := hv4o p h1 h2 h3
      refine ⟨fun hn => ?_, ?_⟩
      · rcases hpy with ⟨k0, j, s0, hp, -⟩ | ⟨b, j, hp, -⟩ <;> rw [hv, hn] at hp <;> cases hp
      · unfold ChildOf at hpy ⊢; rw [hv] at hpy; exact hpy


theorem split_root_inv {a1 a4 : Arena} (hok : SeekOK a1) (hU : UniqParent a1) (hnd : ChildNodup a1)
    {ei nb z1 z2 : arena.node_arena.Index} {lf : Node} {NB : BranchData}
    (he1 : ∃ m, nodesView a1 ei.val = some m) (heT : ei.val < TAG)
    (hz1 : nodesView a1 z1.val = none) (hz2 : nodesView a1 z2.val = none) (hz12 : z1.val ≠ z2.val)
    (hz1T : z1.val < TAG) (hz2T : z2.val < TAG) (hlf : ∃ s v k, lf = .Leaf s v k)
    (hNB : childrenOf NB = [ei, z1] ∨ childrenOf NB = [z1, ei]) (hpop : popcount16 (maskOf NB) = 2)
    (h4 : (nb = z2 ∧ nodesView a4 = Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
        (some (.Branch NB))) ∨
     (∃ k s, k.nibbles ≠ [] ∧ nodesView a1 nb.val = none ∧ nb.val ≠ z1.val ∧ nb.val ≠ z2.val ∧
       nodesView a4 = Function.update (Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
         (some (.Branch NB))) nb.val (some (.Extension k (.Revealed z2) s))))
    (hnp : ∀ p, ¬ ChildOf a1 p ei.val) :
    SeekOK a4 ∧ UniqParent a4 ∧ ChildNodup a4 ∧ ∀ p, ¬ ChildOf a4 p nb.val := by
  obtain ⟨hok4, hnd4, hnb1, hnbz1, -, -, hc⟩ :=
    split4_inv hok hnd he1 heT hz1 hz2 hz12 hz1T hz2T hlf hNB hpop h4
  obtain ⟨m1, hm1⟩ := he1
  have he2 : ei.val ≠ z2.val := by intro h; rw [h, hz2] at hm1; cases hm1
  have hf1 : ∀ p, ¬ ChildOf a1 p z1.val := fun p h => child_occ hok h hz1
  have hf2 : ∀ p, ¬ ChildOf a1 p z2.val := fun p h => child_occ hok h hz2
  refine ⟨hok4, fun p q y h1 h2 => ?_, hnd4, fun p h => ?_⟩
  · have C1 := hc p y h1
    have C2 := hc q y h2
    rcases C1 with ⟨-, a1p⟩ | ⟨rfl, hy⟩ | ⟨rfl, hn2, rfl⟩ <;>
      rcases C2 with ⟨-, a1q⟩ | ⟨rfl, hy'⟩ | ⟨rfl, hn2', hy''⟩
    · exact hU p q y a1p a1q
    · rcases hy' with rfl | rfl
      · exact absurd a1p (hnp p)
      · exact absurd a1p (hf1 p)
    · subst hy''; exact absurd a1p (hf2 p)
    · rcases hy with rfl | rfl
      · exact absurd a1q (hnp q)
      · exact absurd a1q (hf1 q)
    · rfl
    · rcases hy with h | h <;> rw [hy''] at h <;>
        first | exact absurd h.symm he2 | exact absurd h.symm hz12
    · exact absurd a1q (hf2 q)
    · rcases hy' with h | h <;>
        first | exact absurd h.symm he2 | exact absurd h.symm hz12
    · rfl
  · rcases hc p _ h with ⟨-, a1p⟩ | ⟨-, hy | hy⟩ | ⟨-, hn2, hy⟩
    · exact child_occ hok a1p hnb1
    · rw [hy, hm1] at hnb1; cases hnb1
    · exact hnbz1 hy
    · exact hn2 hy


theorem idxNodup_set {l : List arena.node_arena.BranchChild} (h : IdxNodup l)
    {z : arena.node_arena.BranchChild} (hz : z ∉ l) (r : Nat) : IdxNodup (l.set r z) := by
  intro d1 d2 c h1 h2 hT
  rw [List.getElem?_set] at h1 h2
  by_cases e1 : r = d1 <;> by_cases e2 : r = d2
  · omega
  · rw [ite_eq_left e1] at h1; rw [ite_eq_right e2] at h2
    split at h1 <;> simp at h1; subst h1; exact absurd (List.mem_of_getElem? h2) hz
  · rw [ite_eq_right e1] at h1; rw [ite_eq_left e2] at h2
    split at h2 <;> simp at h2; subst h2; exact absurd (List.mem_of_getElem? h1) hz
  · rw [ite_eq_right e1] at h1; rw [ite_eq_right e2] at h2; exact h d1 d2 c h1 h2 hT

theorem split_parent_inv {a1 a4 a' : Arena} (hok : SeekOK a1) (hU : UniqParent a1) (hnd : ChildNodup a1)
    {ei nb z1 z2 : arena.node_arena.Index} {lf : Node} {NB : BranchData}
    (he1 : ∃ m, nodesView a1 ei.val = some m) (heT : ei.val < TAG)
    (hz1 : nodesView a1 z1.val = none) (hz2 : nodesView a1 z2.val = none) (hz12 : z1.val ≠ z2.val)
    (hz1T : z1.val < TAG) (hz2T : z2.val < TAG) (hlf : ∃ s v k, lf = .Leaf s v k)
    (hNB : childrenOf NB = [ei, z1] ∨ childrenOf NB = [z1, ei]) (hpop : popcount16 (maskOf NB) = 2)
    (h4 : (nb = z2 ∧ nodesView a4 = Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
        (some (.Branch NB))) ∨
     (∃ k s, k.nibbles ≠ [] ∧ nodesView a1 nb.val = none ∧ nb.val ≠ z1.val ∧ nb.val ≠ z2.val ∧
       nodesView a4 = Function.update (Function.update (Function.update (nodesView a1) z1.val (some lf)) z2.val
         (some (.Branch NB))) nb.val (some (.Extension k (.Revealed z2) s))))
    (hnbT : nb.val < TAG) {j : arena.node_arena.Index} {B B'' : BranchData} {r : Nat}
    (hjB : nodesView a1 j.val = some (.Branch B)) (hr : (childrenOf B)[r]? = some ei)
    (hc'' : childrenOf B'' = (childrenOf B).set r nb) (hm'' : maskOf B'' = maskOf B)
    (hv' : nodesView a' = Function.update (nodesView a4) j.val (some (.Branch B''))) :
    SeekOK a' ∧ UniqParent a' ∧ ChildNodup a' ∧
      ∀ w, nodesView a1 w ≠ none → w ≠ ei.val → (∀ p, ¬ ChildOf a1 p w) → ∀ p, ¬ ChildOf a' p w := by
  obtain ⟨hok4, hnd4, hnb1, hnbz1, ⟨mnb, hmnb⟩, hkeep, hc⟩ :=
    split4_inv hok hnd he1 heT hz1 hz2 hz12 hz1T hz2T hlf hNB hpop h4
  obtain ⟨m1, hm1⟩ := he1
  have he2 : ei.val ≠ z2.val := by intro h; rw [h, hz2] at hm1; cases hm1
  have hf1 : ∀ p, ¬ ChildOf a1 p z1.val := fun p h => child_occ hok h hz1
  have hf2 : ∀ p, ¬ ChildOf a1 p z2.val := fun p h => child_occ hok h hz2
  have hfn : ∀ p, ¬ ChildOf a1 p nb.val := fun p h => child_occ hok h hnb1
  have hj4 := hkeep _ _ hjB
  have hen : ei.val ≠ nb.val := by intro h; rw [h, hnb1] at hm1; cases hm1
  have he1z : ei.val ≠ z1.val := by intro h; rw [h, hz1] at hm1; cases hm1
  have hjei : ChildOf a1 j.val ei.val := Or.inr ⟨B, ei, hjB, List.mem_of_getElem? hr, heT, rfl⟩
  have hjz2 : j.val ≠ z2.val := by intro h; rw [h, hz2] at hjB; cases hjB
  have hjnb : j.val ≠ nb.val := by intro h; rw [h, hnb1] at hjB; cases hjB
  have hnbB : nb ∉ childrenOf B := fun hm => hfn j.val (Or.inr ⟨B, nb, hjB, hm, hnbT, rfl⟩)
  have hrl : r < (childrenOf B).length := (List.getElem?_eq_some_iff.mp hr).1
  -- children of the repointed branch
  have hmemj : ∀ c, c ∈ childrenOf B'' → c.val < TAG → c = nb ∨ (c ∈ childrenOf B ∧ c.val ≠ ei.val) := by
    intro c hc hcT
    rw [hc''] at hc
    obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hc
    rw [List.getElem?_set] at hd
    by_cases hdr : r = d
    · subst hdr; rw [ite_eq_left rfl, ite_eq_left hrl] at hd; simp at hd; exact Or.inl hd.symm
    · rw [ite_eq_right hdr] at hd
      refine Or.inr ⟨List.mem_of_getElem? hd, fun hce => hdr ?_⟩
      have hce' : c = ei := UScalar.eq_of_val_eq hce
      subst hce'
      exact hnd _ _ hjB r d c hr hd hcT
  have hc' : ∀ p y, ChildOf a' p y → (p = j.val ∧ (y = nb.val ∨ (ChildOf a1 j.val y ∧ y ≠ ei.val))) ∨
      (p ≠ j.val ∧ ChildOf a4 p y) := by
    intro p y h
    by_cases hpj : p = j.val
    · subst hpj; left; refine ⟨rfl, ?_⟩
      rcases h with ⟨k0, c, s0, hp, -⟩ | ⟨b, c, hp, hm, hT, rfl⟩
      · rw [hv', Function.update_self] at hp; cases hp
      · rw [hv', Function.update_self] at hp; cases hp
        rcases hmemj c hm hT with rfl | ⟨hm', hne⟩
        · exact Or.inl rfl
        · exact Or.inr ⟨Or.inr ⟨B, c, hjB, hm', hT, rfl⟩, hne⟩
    · right; refine ⟨hpj, ?_⟩
      unfold ChildOf at h ⊢; rw [hv', Function.update_of_ne hpj] at h; exact h
  refine ⟨fun w n hw => ?_, fun p q y h1 h2 => ?_, fun w B0 hB0 => ?_, fun w hw hwe hwp p hp => ?_⟩
  rotate_left 3
  · rcases hc' p w hp with ⟨-, h | ⟨h, -⟩⟩ | ⟨-, h⟩
    · subst h; exact hw hnb1
    · exact hwp _ h
    · rcases hc p w h with ⟨-, h'⟩ | ⟨-, h' | h'⟩ | ⟨-, -, h'⟩
      · exact hwp _ h'
      · exact hwe h'
      · subst h'; exact hw hz1
      · subst h'; exact hw hz2
  · by_cases hwj : w = j.val
    · subst hwj; rw [hv', Function.update_self] at hw; cases hw
      obtain ⟨-, -, -, g4⟩ := hok4 _ _ hj4
      refine ⟨by simp, by simp, by simp, fun B1 hB1 => ?_⟩
      simp only [arena.nodes.ArenaSparseNode.Branch.injEq] at hB1; subst hB1
      refine ⟨by rw [hc'', List.length_set, hm'']; exact (g4 B rfl).1, fun c hc hcT => ?_⟩
      have hocc' : ∀ w m, nodesView a4 w = some m → w ≠ j.val → ∃ m', nodesView a' w = some m' :=
        fun w m hw hne => ⟨m, by rw [hv', Function.update_of_ne hne]; exact hw⟩
      rcases hmemj c hc hcT with rfl | ⟨hm', -⟩
      · exact hocc' _ _ hmnb (Ne.symm hjnb)
      · obtain ⟨m, hm⟩ := (g4 B rfl).2 c hm' hcT
        by_cases hcj : c.val = j.val
        · rw [hcj, hv', Function.update_self]; exact ⟨_, rfl⟩
        · exact hocc' _ _ hm hcj
    · rw [hv', Function.update_of_ne hwj] at hw
      refine seekOKAt_mono (hok4 w n hw) (fun _ j0 _ B0 _ hj0 => ?_) (fun _ c _ _ _ m hm => ?_)
      · by_cases h : j0.val = j.val
        · rw [h, hv', Function.update_self]; exact ⟨_, rfl⟩
        · exact ⟨B0, by rw [hv', Function.update_of_ne h]; exact hj0⟩
      · by_cases h : c.val = j.val
        · rw [h, hv', Function.update_self]; exact ⟨_, rfl⟩
        · exact ⟨m, by rw [hv', Function.update_of_ne h]; exact hm⟩
  ·     -- every parent in a' of y, as seen through a1 and the fresh nodes
    have key : ∀ p, ChildOf a' p y → (p = j.val ∧ (y = nb.val ∨ (ChildOf a1 j.val y ∧ y ≠ ei.val))) ∨
        (p ≠ j.val ∧ ((nodesView a1 p ≠ none ∧ ChildOf a1 p y) ∨ (p = z2.val ∧ (y = ei.val ∨ y = z1.val)) ∨
          (p = nb.val ∧ nb.val ≠ z2.val ∧ y = z2.val))) := by
      intro p h
      rcases hc' p y h with h' | ⟨hpj, h'⟩
      · exact Or.inl h'
      · exact Or.inr ⟨hpj, hc p y h'⟩
    rcases key p h1 with ⟨rfl, hy | ⟨hjy, hye⟩⟩ | ⟨hpj, ⟨-, a1p⟩ | ⟨rfl, hy | hy⟩ | ⟨rfl, hn2, hy⟩⟩ <;>
      rcases key q h2 with ⟨rfl, hy' | ⟨hjy', hye'⟩⟩ | ⟨hqj, ⟨-, a1q⟩ | ⟨rfl, hy' | hy'⟩ | ⟨rfl, hn2', hy'⟩⟩ <;>
      first
      | rfl
      | (subst_vars; first
          | exact absurd ‹ChildOf a1 _ nb.val› (hfn _)
          | exact absurd ‹ChildOf a1 _ z1.val› (hf1 _)
          | exact absurd ‹ChildOf a1 _ z2.val› (hf2 _)
          | exact absurd (hU _ _ _ ‹ChildOf a1 _ ei.val› hjei) ‹_ ≠ j.val›
          | exact absurd (hU _ _ _ ‹ChildOf a1 _ _› ‹ChildOf a1 j.val _›) ‹_ ≠ j.val›
          | exact hU _ _ _ ‹_› ‹_›
          | omega)
  · by_cases hwj : w = j.val
    · subst hwj; rw [hv', Function.update_self] at hB0; cases hB0
      intro d1 d2 c g1 g2 hT
      rw [hc''] at g1 g2
      exact idxNodup_set (fun d1 d2 c h1 h2 hT => hnd _ _ hjB d1 d2 c h1 h2 hT) hnbB r d1 d2 c g1 g2 hT
    · rw [hv', Function.update_of_ne hwj] at hB0; exact hnd4 w B0 hB0


theorem popcount16_two {lo hi : Fin 16} (h : lo.val < hi.val) : popcount16 (2 ^ lo.val ||| 2 ^ hi.val) = 2 := by
  revert lo hi; decide

end reth_trie_sparse.spec
