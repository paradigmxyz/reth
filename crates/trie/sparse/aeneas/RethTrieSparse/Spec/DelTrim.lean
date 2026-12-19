import RethTrieSparse.Spec.DelPrune

/-! # Retiring a unary branch

The remaining child has already been promoted in place. Redirect the incoming edge (or
the root) to it and free the obsolete branch and optional extension. Only nodes that
have become unreachable are freed. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

def dropView (F : Nat → Option Node) (i j : Idx) : Nat → Option Node :=
  Function.update (Function.update F i.val none) j.val none

theorem dropView_eq {F : Nat → Option Node} {i j : Idx} {w : Nat} (hi : w ≠ i.val) (hj : w ≠ j.val) :
    dropView F i j w = F w := by
  rw [dropView, Function.update_of_ne hj, Function.update_of_ne hi]

theorem dropView_ne {F : Nat → Option Node} {i j : Idx} {w : Nat} {n : Node}
    (h : dropView F i j w = some n) : w ≠ i.val ∧ w ≠ j.val ∧ F w = some n := by
  have hj : w ≠ j.val := by intro he; rw [he, dropView, Function.update_self] at h; cases h
  have hi : w ≠ i.val := by
    intro he; rw [dropView, Function.update_of_ne hj, he, Function.update_self] at h; cases h
  exact ⟨hi, hj, by rwa [dropView_eq hi hj] at h⟩

theorem separate_parent {a : Arena} {i j c : Idx} {n : Node} {B : BranchData}
    (h : BranchAt a i j n B) (hone : childrenOf B = [c]) (hci : c.val ≠ i.val) {p : Nat}
    (hp : ChildOf a p i.val) : p ≠ i.val ∧ p ≠ j.val := by
  have hpj : p ≠ j.val := by
    rintro rfl
    rcases hp with ⟨k, y, s, hn, -⟩ | ⟨C, y, hB, hm, _, he⟩
    · rw [h.branch] at hn; cases hn
    · rw [h.branch] at hB; cases hB
      rw [hone, List.mem_singleton] at hm; subst y; exact hci he
  refine ⟨?_, hpj⟩
  intro he; subst p
  rcases h.cases' with ⟨-, he⟩ | ⟨k, s, he, hne⟩
  · exact hpj (congrArg UScalar.val he)
  · have hn := h.node; rw [he] at hn
    rcases hp with ⟨_, _, _, ht, hv⟩ | ⟨_, _, ht, -⟩
    · rw [hn] at ht; cases ht; exact hne hv.symm
    · rw [hn] at ht; cases ht

/-- The two frees commute with the change to the incoming edge. -/
theorem Repoint.drop {a d q b : Arena} {root root' i j c : Idx} {n : Node} {B : BranchData}
    (h : Repoint a (nodesView d) q root root' i c)
    (hd : BranchAt d i j n B) (hone : childrenOf B = [c]) (hci : c.val ≠ i.val)
    (hv : nodesView b = dropView (nodesView q) i j) :
    Repoint a (dropView (nodesView d) i j) b root root' i c := by
  rcases h with ⟨he, hr, hq⟩ | ⟨hr, p, C, r, sv, hCa, hC, hc, ht, ht', hsv, hq⟩
  · exact .inl ⟨he, hr, by rw [hv, hq]⟩
  · have hp : ChildOf d p i.val := .inr ⟨C, i, hC, List.mem_of_getElem? hc, ht, rfl⟩
    obtain ⟨hpi, hpj⟩ := separate_parent hd hone hci hp
    refine .inr ⟨hr, p, C, r, sv, hCa, by rw [dropView_eq hpi hpj, hC], hc, ht, ht', hsv, ?_⟩
    rw [hv, hq, dropView, dropView, Function.update_comm hpi, Function.update_comm hpj]

theorem Repoint.localize {a d b : Arena} {root root' i j c : Idx}
    (h : Repoint a (dropView (nodesView d) i j) b root root' i c) :
    Repoint d (dropView (nodesView d) i j) b root root' i c := by
  rcases h with h | ⟨hr, p, C, r, sv, -, hC, hc, ht, ht', hsv, hv⟩
  · exact .inl h
  · exact .inr ⟨hr, p, C, r, sv, (dropView_ne hC).2.2, hC, hc, ht, ht', hsv, hv⟩

theorem idx_set_absent {l : List Idx} (hu : IdxNodup l) {d : Nat} {old new : Idx}
    (hc : l[d]? = some old) (ht : old.val < TAG) (hne : new.val ≠ old.val) : old ∉ l.set d new := by
  intro hm
  obtain ⟨k, hk⟩ := List.mem_iff_getElem?.mp hm
  by_cases he : d = k
  · subst k
    rw [List.getElem?_set_self (List.getElem?_eq_some_iff.mp hc).1] at hk
    cases hk; exact hne rfl
  · rw [List.getElem?_set_ne he] at hk; exact he (hu _ _ _ hc hk ht)

/-- Data needed to remove the unary branch and its optional extension. -/
structure Trim (a b : Arena) (root root' i j c : Idx) : Prop where
  forest : Forest a root
  wf : Wf b
  edge : i.val = j.val ∨ ChildOf a i.val j.val
  last : ChildOf a j.val c.val
  off : c.val ≠ i.val
  offBranch : c.val ≠ j.val
  rep : Repoint a (dropView (nodesView a) i j) b root root' i c

namespace Trim

variable {a b : Arena} {root root' i j c : Idx} (h : Trim a b root root' i j c)
include h

theorem classify {w : Nat} {m : Node} (hw : nodesView b w = some m) :
    w ≠ i.val ∧ w ≠ j.val ∧
    ((nodesView a w = some m ∧ ¬ ChildOf a w i.val) ∨
      ∃ (C : BranchData) (r : Nat) (sv : ChildVec), nodesView a w = some (.Branch C) ∧
        (childrenOf C)[r]? = some i ∧ i.val < TAG ∧ c.val < TAG ∧
        sv.items.val = (childrenOf C).set r c ∧ m = .Branch { C with children := sv }) := by
  rcases h.rep with ⟨he, -, hv⟩ | ⟨-, p, C, r, sv, hC, hCp, hc, ht, ht', hsv, hv⟩
  · rw [hv] at hw
    obtain ⟨h1, h2, h3⟩ := dropView_ne hw
    exact ⟨h1, h2, .inl ⟨h3, he ▸ h.forest.free w⟩⟩
  · rw [hv] at hw
    by_cases hp : w = p
    · subst w
      rw [Function.update_self] at hw; cases hw
      exact ⟨(dropView_ne hCp).1, (dropView_ne hCp).2.1, .inr ⟨_, _, _, hC, hc, ht, ht', hsv, rfl⟩⟩
    · rw [Function.update_of_ne hp] at hw
      obtain ⟨h1, h2, h3⟩ := dropView_ne hw
      have hpi : ChildOf a p i.val := .inr ⟨_, _, hC, List.mem_of_getElem? hc, ht, rfl⟩
      exact ⟨h1, h2, .inl ⟨h3, fun he => hp (h.forest.uniq _ _ _ he hpi)⟩⟩

theorem survive {w : Nat} {m : Node} (hw : nodesView a w = some m) (hi : w ≠ i.val) (hj : w ≠ j.val) :
    ∃ m', nodesView b w = some m' ∧ (∀ B, m = .Branch B → ∃ B', m' = .Branch B') := by
  rcases h.rep with ⟨-, -, hv⟩ | ⟨-, p, C, _, sv, -, -, -, -, -, -, hv⟩
  · exact ⟨m, by rw [hv, dropView_eq hi hj, hw], fun B he => ⟨_, he⟩⟩
  · rw [hv]
    by_cases hp : w = p
    · subst w; rw [Function.update_self]; exact ⟨_, rfl, fun _ _ => ⟨_, rfl⟩⟩
    · rw [Function.update_of_ne hp, dropView_eq hi hj, hw]
      exact ⟨m, rfl, fun _ he => ⟨_, he⟩⟩

theorem route {w y : Nat} (he : ChildOf b w y) :
    w ≠ j.val ∧ y ≠ i.val ∧ y ≠ j.val ∧
      ((y = c.val ∧ ChildOf a w i.val) ∨ (y ≠ c.val ∧ ChildOf a w y)) := by
  have aux : w ≠ i.val ∧ w ≠ j.val ∧ y ≠ i.val ∧
      ((y = c.val ∧ ChildOf a w i.val) ∨ ChildOf a w y) := by
    rcases he with ⟨k, idx, s, hn, rfl⟩ | ⟨B, idx, hn, hm, ht, rfl⟩
    · obtain ⟨h1, h2, h0⟩ := h.classify hn
      rcases h0 with ⟨hold, hne⟩ | ⟨_, _, _, _, _, _, _, _, hbad⟩
      · have edge : ChildOf a w idx.val := .inl ⟨_, _, _, hold, rfl⟩
        exact ⟨h1, h2, fun he => hne (he ▸ edge), .inr edge⟩
      · cases hbad
    · obtain ⟨h1, h2, h0⟩ := h.classify hn
      rcases h0 with ⟨hold, hne⟩ | ⟨C, r, sv, hC, hch, hT, -, hsv, he⟩
      · have edge : ChildOf a w idx.val := .inr ⟨_, _, hold, hm, ht, rfl⟩
        exact ⟨h1, h2, fun he => hne (he ▸ edge), .inr edge⟩
      · cases he
        change idx ∈ sv.items.val at hm; rw [hsv] at hm
        refine ⟨h1, h2, fun he => ?_, ?_⟩
        · have := UScalar.eq_of_val_eq he; subst idx
          exact idx_set_absent (h.forest.nodup _ _ hC) hch hT h.off hm
        · rcases List.mem_or_eq_of_mem_set hm with hm | rfl
          · exact .inr (.inr ⟨_, _, hC, hm, ht, rfl⟩)
          · exact .inl ⟨rfl, .inr ⟨_, _, hC, List.mem_of_getElem? hch, hT, rfl⟩⟩
  obtain ⟨hwi, hwj, hyi, hy⟩ := aux
  rcases hy with ⟨rfl, hch⟩ | hch
  · exact ⟨hwj, hyi, h.offBranch, .inl ⟨rfl, hch⟩⟩
  · refine ⟨hwj, hyi, fun h' => ?_, .inr ⟨fun h' => hwj (h.forest.uniq _ _ _ (h' ▸ hch) h.last), hch⟩⟩
    rcases h.edge with he | he
    · exact hyi (h'.trans he.symm)
    · exact hwi (h.forest.uniq _ _ _ (h' ▸ hch) he)

theorem child_occ' {w y : Nat} (he : ChildOf b w y) : ∃ m, nodesView b y = some m := by
  obtain ⟨-, hi, hj, hreach⟩ := h.route he
  have hold : nodesView a y ≠ none := by
    rcases hreach with ⟨rfl, -⟩ | ⟨-, hy⟩
    · exact child_occ h.forest.seek h.last
    · exact child_occ h.forest.seek hy
  obtain ⟨_, hm⟩ := Option.ne_none_iff_exists'.mp hold
  obtain ⟨_, hm', -⟩ := h.survive hm hi hj
  exact ⟨_, hm'⟩

theorem preserve : Forest b root' := by
  refine ⟨h.wf, ?_, ?_, ?_, ?_, ?_⟩
  · intro w n hn
    obtain ⟨-, -, hw⟩ := h.classify hn
    rcases hw with ⟨hold, -⟩ | ⟨C, r, sv, hC, -, -, -, hsv, rfl⟩
    · refine seekOKAt_mono (h.forest.seek _ _ hold) ?_ ?_
      · intro k y s B he hB; subst n
        have hedge : ChildOf b w y.val := .inl ⟨_, _, _, hn, rfl⟩
        obtain ⟨-, hi, hj, -⟩ := h.route hedge
        obtain ⟨m, hm, hbr⟩ := h.survive hB hi hj
        obtain ⟨B', rfl⟩ := hbr B rfl; exact ⟨_, hm⟩
      · intro B y he hy ht _ _; subst n
        exact h.child_occ' (.inr ⟨_, _, hn, hy, ht, rfl⟩)
    · refine ⟨by simp, by simp, by simp, ?_⟩
      rintro B he; cases he
      have hl := ((h.forest.seek _ _ hC).2.2.2 C rfl).1
      refine ⟨?_, fun y hy ht => h.child_occ' (.inr ⟨_, _, hn, hy, ht, rfl⟩)⟩
      show sv.items.val.length = popcount16 (maskOf C)
      rw [hsv, List.length_set, hl]
  · intro p q y hp hq
    rcases (h.route hp).2.2.2 with ⟨hy, hp'⟩ | ⟨hy, hp'⟩ <;>
      rcases (h.route hq).2.2.2 with ⟨hy', hq'⟩ | ⟨hy', hq'⟩
    · exact h.forest.uniq _ _ _ hp' hq'
    · exact absurd hy hy'
    · exact absurd hy' hy
    · exact h.forest.uniq _ _ _ hp' hq'
  · intro w B hB
    obtain ⟨-, hwj, hold⟩ := h.classify hB
    rcases hold with ⟨h0, -⟩ | ⟨C, r, sv, hC, -, -, hT, hsv, he⟩
    · exact h.forest.nodup _ _ h0
    · cases he
      have hne : c ∉ childrenOf C :=
        fun hm => hwj (h.forest.uniq _ _ _ (.inr ⟨_, _, hC, hm, hT, rfl⟩) h.last)
      show IdxNodup sv.items.val
      rw [hsv]; exact idxNodup_set (h.forest.nodup _ _ hC) hne _
  · intro p hp
    rcases (h.route hp).2.2.2 with ⟨hy, hp'⟩ | ⟨hy, hp'⟩
    · rcases h.rep with ⟨he, -⟩ | ⟨hr, -⟩
      · exact h.forest.free _ (he ▸ hp')
      · rw [hr] at hy
        exact h.forest.free _ (hy.symm ▸ h.last)
    · rcases h.rep with ⟨-, he, -⟩ | ⟨hr, -⟩
      · exact hy (congrArg UScalar.val he)
      · exact h.forest.free _ (hr ▸ hp')
  · intro w s hw
    rcases (h.classify hw).2.2 with ⟨hold, -⟩ | ⟨_, _, _, _, _, _, _, _, he⟩
    · exact h.forest.noE _ _ hold
    · cases he

theorem root_occ (hr : nodesView a root.val ≠ none) : nodesView b root'.val ≠ none := by
  suffices ∃ n, nodesView b root'.val = some n from Option.ne_none_iff_exists'.mpr this
  rcases h.rep with ⟨-, he, -⟩ | ⟨he, p, C, r, sv, hC, -, hc, ht, -⟩
  · rw [he]
    obtain ⟨_, hn⟩ := Option.ne_none_iff_exists'.mp (child_occ h.forest.seek h.last)
    obtain ⟨_, hn', -⟩ := h.survive hn h.off h.offBranch
    exact ⟨_, hn'⟩
  · rw [he]
    have hi : root.val ≠ i.val :=
      fun hi => h.forest.free p (.inr ⟨_, _, hC, List.mem_of_getElem? hc, ht, hi.symm⟩)
    have hj : root.val ≠ j.val := by
      rcases h.edge with h' | h'
      · exact fun heq => hi (heq.trans h'.symm)
      · exact fun heq => h.forest.free _ (heq.symm ▸ h')
    obtain ⟨_, hn⟩ := Option.ne_none_iff_exists'.mp hr
    obtain ⟨_, hn', -⟩ := h.survive hn hi hj
    exact ⟨_, hn'⟩

end Trim

/-- A restriction cannot affect a surviving root when every surviving edge is still live. -/
theorem agree_restrict {a b : Arena} (hok : SeekOK b) {i j : Idx} (hv : nodesView b = dropView (nodesView a) i j)
    {w : Nat} (hw : nodesView b w ≠ none) : AgreeFrom a b w := by
  intro y hy
  have hsurv : ∀ z, nodesView b z ≠ none → nodesView b z = nodesView a z := by
    intro z hz
    obtain ⟨n, h⟩ := Option.ne_none_iff_exists'.mp hz
    rw [h]; rw [hv] at h
    exact (dropView_ne h).2.2.symm
  induction hy with
  | refl => exact hsurv _ hw
  | tail _ hc ih => exact hsurv _ (child_occ hok ((childOf_eq ih).mpr hc))

theorem SChain.agree {a b : Arena} {P : List (Fin 16)} :
    ∀ {r : Entry} {l : List Entry}, SChain a P (r :: l) → AgreeFrom a b r.index.val →
      SChain b P (r :: l) ∧ ∀ y ∈ r :: l, nodesView b y.index.val = nodesView a y.index.val
  | r, [], _, ha => ⟨trivial, by intro y hy; simp at hy; subst y; exact ha _ .refl⟩
  | r, y :: l, hc, ha => by
    obtain ⟨ht, hv⟩ := SChain.agree hc.2 (ha.reach hc.1.reach)
    have hk : ShapeKept a b r := by
      intro n j B hn hj hB
      have hr := (BranchAt.reach ⟨hn, hj, hB⟩)
      exact ⟨_, _, (ha _ .refl).trans hn, rfl, (ha _ hr).trans hB, rfl, rfl⟩
    refine ⟨⟨hc.1.kept hk, ht⟩, ?_⟩
    intro z hz
    rcases List.mem_cons.mp hz with rfl | hz
    · exact ha _ .refl
    · exact hv z hz

theorem SInv.agree {a b : Arena} {root base P st} (h : SInv a root base P st) (ha : AgreeFrom a b root.val) :
    SInv b root base P st := by
  obtain ⟨r, l, rfl, rfl, hb⟩ := h.bottom
  obtain ⟨hc, hv⟩ := h.chain.agree ha
  exact ⟨hc, ⟨_, _, rfl, rfl, hb⟩, h.base_le, fun y hy => by rw [hv _ hy]; exact h.occ y hy⟩

end reth_trie_sparse.spec
