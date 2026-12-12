import RethTrieSparse.Spec.DelTrim

/-! # Promoting the remaining child

Collapsing a branch prepends a nonempty key to its sole child. A leaf or extension keeps
its index. For a branch child that index becomes an extension and the branch moves into a
fresh slot (possibly the slot of the leaf just deleted). -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

inductive Promoted (a b : Arena) (c : Idx) (K : List (Fin 16)) : Prop where
  | leaf {s v k k'} (old : nodesView a c.val = some (.Leaf s v k)) (key : k'.nibbles = K ++ k.nibbles)
      (view : nodesView b = Function.update (nodesView a) c.val (some (.Leaf .Dirty v k')))
  | ext {s k k' j B} (old : nodesView a c.val = some (.Extension k (.Revealed j) s))
      (br : nodesView a j.val = some (.Branch B)) (key : k'.nibbles = K ++ k.nibbles)
      (view : nodesView b = Function.update (Function.update (nodesView a) c.val
        (some (.Extension k' (.Revealed j) .Dirty))) j.val (some (withState (.Branch B) .Dirty)))
  | branch {B k z} (old : nodesView a c.val = some (.Branch B)) (free : nodesView a z.val = none)
      (key : k.nibbles = K) (view : nodesView b = Function.update (Function.update (nodesView a) c.val
        (some (.Extension k (.Revealed z) .Dirty))) z.val (some (withState (.Branch B) .Dirty)))

theorem move_branch_forest {a b : Arena} {root c j z : Idx} {B P : BranchData} {k : nybbles.nibbles.Nibbles}
    (ha : Forest a root) (hw : Wf b) (hroot : nodesView a root.val ≠ none)
    (hpar : nodesView a j.val = some (.Branch P)) (hpc : ChildOf a j.val c.val)
    (hold : nodesView a c.val = some (.Branch B)) (hz : nodesView a z.val = none) (hk : k.nibbles ≠ [])
    (hv : nodesView b = Function.update (Function.update (nodesView a) c.val
      (some (.Extension k (.Revealed z) .Dirty))) z.val (some (withState (.Branch B) .Dirty))) :
    Forest b root := by
  have hzc : z.val ≠ c.val := by intro he; rw [he, hold] at hz; cases hz
  have hz' : nodesView b z.val = some (withState (.Branch B) .Dirty) := by rw [hv, Function.update_self]
  have hc' : nodesView b c.val = some (.Extension k (.Revealed z) .Dirty) := by
    rw [hv, Function.update_of_ne hzc.symm, Function.update_self]
  have same : ∀ w, w ≠ z.val → w ≠ c.val → nodesView b w = nodesView a w := by
    intro w hw hc; rw [hv, Function.update_of_ne hw, Function.update_of_ne hc]
  have occ : ∀ w m, nodesView a w = some m → ∃ m', nodesView b w = some m' := by
    intro w m hm
    by_cases h : w = c.val
    · subst w; exact ⟨_, hc'⟩
    have hw : w ≠ z.val := by rintro rfl; rw [hz] at hm; cases hm
    exact ⟨_, (same _ hw h).trans hm⟩
  have edges : ∀ p y, ChildOf b p y → (p = c.val ∧ y = z.val) ∨
      (p = z.val ∧ ChildOf a c.val y) ∨ (p ≠ c.val ∧ ChildOf a p y) := by
    intro p y hp
    by_cases pc : p = c.val
    · subst p
      rcases hp with ⟨_, _, _, h, he⟩ | ⟨_, _, h, -⟩
      · rw [hc'] at h; cases h; exact .inl ⟨rfl, he.symm⟩
      · rw [hc'] at h; cases h
    by_cases pz : p = z.val
    · subst p
      rcases hp with ⟨_, _, _, h, -⟩ | ⟨_, t, h, hm, ht, he⟩
      · rw [hz'] at h; cases h
      · rw [hz'] at h; cases h
        exact .inr (.inl ⟨rfl, .inr ⟨B, t, hold, hm, ht, he⟩⟩)
    exact .inr (.inr ⟨pc, (childOf_eq (same p pz pc)).mp hp⟩)
  have hzNo : ∀ p, ¬ ChildOf a p z.val := fun _ h => child_occ ha.seek h hz
  refine ⟨hw, ?_, ?_, ?_, ?_, ?_⟩
  · intro w m hm
    by_cases hc : w = c.val
    · subst w; rw [hc'] at hm; cases hm
      refine ⟨by simp, by simp, ?_, by simp⟩
      rintro k0 u s he; cases he
      exact ⟨hk, fun y hy => by cases hy; exact ⟨_, hz'⟩⟩
    by_cases hwz : w = z.val
    · subst w; rw [hz'] at hm; cases hm
      refine ⟨by simp [withState], by simp [withState], by simp [withState], ?_⟩
      rintro C he; cases he
      obtain ⟨hlen, hocc⟩ := (ha.seek _ _ hold).2.2.2 _ rfl
      refine ⟨hlen, fun y hy ht => ?_⟩
      obtain ⟨m, h⟩ := hocc y hy ht; exact occ _ m h
    rw [same _ hwz hc] at hm
    refine seekOKAt_mono (ha.seek _ _ hm) ?_ (fun _ _ _ _ _ m0 hm0 => occ _ m0 hm0)
    intro l y s C he hC; subst m
    have hyc : y.val ≠ c.val := by
      intro he
      have heq := ha.uniq _ _ _ (.inl ⟨_, _, _, hm, he⟩) hpc
      rw [heq, hpar] at hm; cases hm
    have hyz : y.val ≠ z.val := by intro he; rw [he, hz] at hC; cases hC
    exact ⟨_, (same _ hyz hyc).trans hC⟩
  · intro p q y hp hq
    rcases edges _ _ hp with ⟨rfl, hy⟩ | ⟨rfl, hp'⟩ | ⟨hpc', hp'⟩ <;>
      rcases edges _ _ hq with ⟨rfl, hy'⟩ | ⟨rfl, hq'⟩ | ⟨hqc', hq'⟩
    · rfl
    · exact absurd (hy ▸ hq') (hzNo c.val)
    · exact absurd (hy ▸ hq') (hzNo _)
    · exact absurd (hy' ▸ hp') (hzNo c.val)
    · rfl
    · exact absurd (ha.uniq _ _ _ hq' hp') hqc'
    · exact absurd (hy' ▸ hp') (hzNo _)
    · exact absurd (ha.uniq _ _ _ hp' hq') hpc'
    · exact ha.uniq _ _ _ hp' hq'
  · intro w C hC
    by_cases he : w = c.val
    · subst w; rw [hc'] at hC; cases hC
    by_cases hz0 : w = z.val
    · subst w; rw [hz'] at hC; cases hC; exact ha.nodup _ B hold
    · rw [same _ hz0 he] at hC; exact ha.nodup _ _ hC
  · intro p hp
    rcases edges _ _ hp with ⟨-, he⟩ | ⟨-, hc⟩ | ⟨-, hc⟩
    · exact hroot (he.symm ▸ hz)
    · exact ha.free _ hc
    · exact ha.free _ hc
  · intro w s he
    rw [hv] at he
    exact noE_update (fun _ h => by cases h) (noE_update (fun _ h => by cases h) ha.noE) w s he

namespace Promoted

variable {a b : Arena} {c : Idx} {K : List (Fin 16)} (h : Promoted a b c K)
include h

theorem below : Below a b c := by
  intro w hw
  by_cases hc : w = c.val
  · subst w; exact .inl .refl
  cases h with
  | leaf _ _ hv =>
    rw [hv, Function.update_of_ne hc] at hw; exact absurd rfl hw
  | @ext s k k' j B hn _ _ hv =>
    by_cases hj : w = j.val
    · exact .inl (.single (.inl ⟨_, _, _, hn, hj.symm⟩))
    · rw [hv, Function.update_of_ne hj, Function.update_of_ne hc] at hw; exact absurd rfl hw
  | @branch B k z _ hz _ hv =>
    by_cases he : w = z.val
    · exact .inr (he.symm ▸ hz)
    · rw [hv, Function.update_of_ne he, Function.update_of_ne hc] at hw; exact absurd rfl hw

theorem dirty : DirtyAt b c.val := by
  cases h with
  | leaf _ _ hv => exact ⟨_, by rw [hv, Function.update_self], rfl⟩
  | @ext s k k' j B hn hB _ hv =>
    have hne : c.val ≠ j.val := by intro he; rw [he, hB] at hn; cases hn
    exact ⟨_, by rw [hv, Function.update_of_ne hne, Function.update_self], rfl⟩
  | @branch B k z hn hz _ hv =>
    have hne : c.val ≠ z.val := by intro he; rw [he, hz] at hn; cases hn
    exact ⟨_, by rw [hv, Function.update_of_ne hne, Function.update_self], rfl⟩

theorem forest {root j : Idx} {P : BranchData} (ha : Forest a root) (hw : Wf b)
    (hr : nodesView a root.val ≠ none) (hk : K ≠ [])
    (hp : nodesView a j.val = some (.Branch P)) (hc : ChildOf a j.val c.val) : Forest b root := by
  have byCase : A1Case a b c.val → Forest b root := by
    intro h1
    obtain ⟨hseek, hu, hd, -, -, hfree⟩ := a1_inv ha.seek ha.uniq ha.nodup h1
    refine ⟨hw, hseek, hu, hd, fun w hw => ?_, ?_⟩
    · obtain ⟨_, he⟩ := hfree w _ hw; exact ha.free _ he
    · intro w st hh
      rcases h1 with ⟨_, _, _, _, -, hv⟩ | ⟨_, _, _, _, _, -, -, -, hv⟩ | ⟨_, _, _, _, -, -, hv⟩
      · rw [hv] at hh; exact noE_update (by intros; simp) ha.noE w st hh
      · rw [hv] at hh
        exact noE_update (by intros; simp [withState]) (noE_update (by intros; simp) ha.noE) w st hh
      · rw [hv] at hh
        exact noE_update (by intros; simp [withState]) (noE_update_none ha.noE) w st hh
  cases h with
  | leaf hn _ hv => exact byCase (.inl ⟨_, _, _, _, hn, hv⟩)
  | ext hn hB hkey hv =>
    exact byCase (.inr (.inl ⟨_, _, _, _, _, hn, hB, by rw [hkey]; simp [hk], hv⟩))
  | branch hn hz hkey hv =>
    exact move_branch_forest ha hw hr hp hc hn hz (by rw [hkey]; exact hk) hv

/-- The promoted subtree keeps its meaning even after the incoming edge above it is rewritten. -/
theorem denote {f : Nat} {t : ATrie} (hok : SeekOK a) (ht : subtreeAt f a c = some t)
    (b' : Arena) (hb : BlindedLe a b')
    (ha : ∀ w, (Reach a c.val w ∨ nodesView a w = none) → nodesView b' w = nodesView b w) :
    ∃ g, subtreeAt g b' c = some (prependKey K t) := by
  have he := ha _ (.inl .refl)
  cases h with
  | leaf hn hkey hv =>
    rw [hv, Function.update_self] at he
    rw [subtreeAt_leaf hn ht]
    exact ⟨1, by simp [subtreeAt, he, hkey, prependKey]⟩
  | @ext s k k' j B hn hB hkey hv =>
    obtain ⟨g, B0, bt, rfl, hB0, hbt, heq⟩ := ext_tree hn ht
    rw [hB] at hB0; cases hB0; subst t
    have hcj : c.val ≠ j.val := by intro h; rw [h, hB] at hn; cases hn
    have hj := ha j.val (.inl (.single (.inl ⟨_, _, _, hn, rfl⟩)))
    rw [hv, Function.update_of_ne hcj, Function.update_self] at he
    rw [hv, Function.update_self] at hj
    have hother : ∀ w, w ≠ c.val → w ≠ j.val → nodesView b w = nodesView a w := by
      intro w h1 h2; rw [hv, Function.update_of_ne h2, Function.update_of_ne h1]
    refine ⟨g + 1, ?_⟩
    simp only [subtreeAt, he, hj, withState, branchTree_withState, hkey, prependKey]
    rw [branchTree_frame (frameP hb g) hb (desc_agree hok ht hn hB b b' hother
      (fun w hw _ => ha w (.inl hw))) hbt]; rfl
  | @branch B k z hn hz hkey hv =>
    obtain ⟨g, rfl⟩ := subtreeAt_pos ht
    have hbt : branchTree g a B = some t := by simpa only [subtreeAt, hn] using ht
    obtain ⟨ts, hts, rfl⟩ : ∃ ts, slotsTree g a B 16 0 = some ts ∧ .branch ts = t :=
      Option.map_eq_some_iff.mp (by rwa [branchTree] at hbt)
    have hcz : c.val ≠ z.val := by intro h; rw [h, hz] at hn; cases hn
    have hz' := ha z.val (.inr hz)
    rw [hv, Function.update_of_ne hcz, Function.update_self] at he
    rw [hv, Function.update_self] at hz'
    have hag : ∀ y ∈ childrenOf B, y.val < TAG → AgreeFrom a b' y.val := by
      intro y hm hT w hw
      have hcy : ChildOf a c.val y.val := .inr ⟨_, _, hn, hm, hT, rfl⟩
      have hr : Reach a c.val w := .head hcy hw
      have hwc : w ≠ c.val := by rintro rfl; exact no_cycle hok _ ht (.head' hcy hw)
      have hwz : w ≠ z.val := by
        intro heq; subst w; obtain ⟨_, h⟩ := reach_occ hok ht hr; rw [hz] at h; cases h
      rw [ha _ (.inl hr), hv, Function.update_of_ne hwz, Function.update_of_ne hwc]
    refine ⟨g + 1, ?_⟩
    simp only [subtreeAt, he, hz', withState, branchTree_withState, hkey, prependKey]
    rw [branchTree_frame (frameP hb g) hb hag hbt]; rfl

end Promoted

theorem Edit.release {a : Arena} {i D F w} (h : Edit a i F D) (hw : D w) :
    Edit a i (Function.update F w none) D := by
  refine ⟨h.head, h.boundary, ?_, ?_⟩
  · intro y hy
    by_cases he : y = w
    · rw [he, Function.update_self]; exact .free
    · rw [Function.update_of_ne he]; exact h.inside _ hy
  · intro y hy
    rw [Function.update_of_ne (show y ≠ w from fun he => hy (he.symm ▸ hw))]; exact h.outside _ hy

theorem Edit.small {a b : Arena} {i D} (h : Edit a i (nodesView b) D) (hs : SmallLeaves a) :
    SmallLeaves b := by
  intro w s v k hn
  by_cases hw : D w
  · exact (h.inside w hw).2 _ _ _ hn
  · rw [h.outside w hw] at hn; exact hs _ _ _ _ hn

/-- Promoting the child cannot modify the two old branch slots, even when the child
itself is a branch and its data moves into a recycled slot. -/
theorem Promoted.keep {a b : Arena} {c : Idx} {K} (h : Promoted a b c K) {i j : Idx} {n : Node}
    {B : BranchData} (hp : BranchAt a i j n B) (hc : ChildOf a j.val c.val)
    (hok : SeekOK a) {f t} (ht : subtreeAt f a i = some t) :
    BranchAt b i j n B ∧ c.val ≠ i.val ∧ c.val ≠ j.val := by
  obtain ⟨g, tj, htj⟩ := branchIdx_denotes ht hp.node hp.idx hp.branch
  have hci : ¬ Reach a c.val i.val := fun hr =>
    no_cycle hok _ ht (.trans_left (.tail' hp.reach hc) hr)
  have hcj : ¬ Reach a c.val j.val := fun hr => no_cycle hok _ htj (.head' hc hr)
  refine ⟨⟨?_, hp.idx, ?_⟩, fun he => hci (by rw [he]; exact .refl), fun he => hcj (by rw [he]; exact .refl)⟩
  · by_contra hne
    rcases h.below _ (fun he => hne (he.trans hp.node)) with hr | hnone
    · exact hci hr
    · rw [hp.node] at hnone; cases hnone
  · by_contra hne
    rcases h.below _ (fun he => hne (he.trans hp.branch)) with hr | hnone
    · exact hcj hr
    · rw [hp.branch] at hnone; cases hnone

namespace Pruned

variable {a b d : Arena} {i j leaf c : Idx} {n : Node} {B B' : BranchData} {x : Fin 16}
  (h : Pruned a b i j leaf n B B' x)
include h

theorem embed (hc : ChildOf b j.val c.val) (w : Nat) (hw : Reach b c.val w ∨ nodesView b w = none) :
    Reach a i.val w ∨ nodesView a w = none := by
  rcases hw with hr | hn
  · left
    have liftReach : Reach a c.val w := by
      induction hr with
      | refl => exact .refl
      | tail _ he ih => exact ih.tail (h.edge_old he)
    exact (h.atNode.reach.tail (h.edge_old hc)).trans liftReach
  · by_cases hx : nodesView a w = none
    · exact .inr hx
    · exact h.below w (fun he => hx (he.symm.trans hn))

theorem promote_below (hc : ChildOf b j.val c.val) {K} (hd : Promoted b d c K) : Below a d i := by
  intro w hw
  by_cases he : nodesView d w = nodesView b w
  · exact h.below w (fun h' => hw (he.trans h'))
  · exact h.embed hc _ (hd.below _ he)

/-- Include all the writes made by promotion and both freed slots in one edit.
The leaf's slot may be allocated a second time, so freshness is relative to b. -/
theorem promote_edit (hok : SeekOK a) (hu : UniqParent a) (hs : SmallLeaves a)
    (hc : ChildOf b j.val c.val) {K} (hd : Promoted b d c K) :
    ∃ D, Edit a i.val (dropView (nodesView d) i j) D := by
  let D := fun w => w = leaf.val ∨ w = j.val ∨ w = i.val
  have h0 : Edit a i.val (nodesView b) D := h.edit hu
  have hpc := h.edge_old hc
  have h1 : ∀ m, FreshWrite m → Edit a i.val (Function.update (nodesView b) c.val m)
      (fun w => w = c.val ∨ D w) :=
    fun _ hm => h0.child hu (.inr (.inl rfl)) hpc hm
  suffices ∃ D', Edit a i.val (nodesView d) D' ∧ D' j.val by
    obtain ⟨D', he, hj⟩ := this
    exact ⟨_, (he.release he.head).release hj⟩
  cases hd with
  | leaf hn _ hv =>
    rw [hv]
    exact ⟨_, h1 _ (.leaf (h0.small hs _ _ _ _ hn) _), .inr (.inr (.inl rfl))⟩
  | ext hn _ _ hv =>
    have he := h.edge_old (.inl ⟨_, _, _, hn, rfl⟩)
    rw [hv]
    exact ⟨_, (h1 _ (.ext _ _)).child hu (.inl rfl) he (.branch rfl), .inr (.inr (.inr (.inl rfl)))⟩
  | @branch C k z hn hz _ hv =>
    have hzc : z.val ≠ c.val := by intro he; rw [he, hn] at hz; cases hz
    rw [hv]
    exact ⟨_, (h1 _ (.ext _ _)).insert hok (by rw [Function.update_of_ne hzc]; exact hz) (.branch rfl),
      .inr (.inr (.inr (.inl rfl)))⟩

end Pruned

end reth_trie_sparse.spec
