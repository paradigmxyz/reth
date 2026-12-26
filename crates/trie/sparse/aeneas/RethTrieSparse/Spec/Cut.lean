import RethTrieSparse.Spec.RevealLoop

/-! # Pruning one cached edge -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- Every physical edge descends strictly in the height of the completed trie.
This includes the extra branch slot underneath an extension. -/
theorem Realizes.lower {a σ p q} (h : Realizes a σ) (he : ChildOf a p q) :
    height (σ q) < height (σ p) := by
  rcases he with ⟨k, j, s, hn, rfl⟩ | ⟨B, j, hn, hm, ht, rfl⟩
  · rw [h.ext hn, height]
    have := List.length_pos_iff.mpr ((h.seek _ _ hn).2.2.1 _ _ _ rfl).1
    omega
  · obtain ⟨ts, he, hs⟩ := h.branch hn
    obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
    have hlt := (List.getElem?_eq_some_iff.mp hd).1
    rw [hs.dense] at hlt
    obtain ⟨_, t, hc, hx, htar⟩ := hs.atBit _ (setBits_get_lt hlt) (testBit_setBits_get hlt)
    rw [rank_setBits_get hlt, hd] at hc
    cases hc
    rw [Target, ite_eq_right (Nat.not_le.mpr ht)] at htar
    rw [htar.2.1, he, height]
    have := height_le_heightList (List.mem_of_getElem? hx)
    omega

theorem Realizes.below {a σ p q} (h : Realizes a σ) (he : Reach a p q) :
    height (σ q) ≤ height (σ p) := by
  induction he with
  | refl => exact le_rfl
  | tail _ hx ih => exact (h.lower hx).le.trans ih

/-- Remove a node, also freeing the backing branch if this is an extension.
Descendants of the removed branch may become unreachable; no other node is rewritten. -/
structure Freed (a b : Arena) (y : Idx) : Prop where
  wf : Wf b
  view : ∀ i, nodesView b i = nodesView a i ∨
    (nodesView b i = none ∧ (i = y.val ∨ ChildOf a y.val i))
  gone : nodesView b y.val = none
  blind : blindedView b = blindedView a
  size : b.blinded = a.blinded
  len : b.nodes.val.length = a.nodes.val.length

theorem Freed.above {a b y σ} (hf : Freed a b y) (h : Realizes a σ) {p : Nat}
    (hp : height (σ y.val) < height (σ p)) : nodesView b p = nodesView a p := by
  rcases hf.view p with he | ⟨_, he⟩
  · exact he
  · rcases he with rfl | hc
    · omega
    · have := h.lower hc; omega

def extSlot : Node → Option Idx
  | .Extension _ (.Revealed j) _ => some j
  | _ => none

theorem extension_child_spec (n : Node) :
    arena.nodes.ArenaSparseNode.extension_child n = ok (extSlot n) := by
  cases n <;> try rfl
  rename_i k ch s
  cases ch <;> rfl

theorem extSlot_some {n : Node} {j} (h : extSlot n = some j) :
    ∃ k s, n = .Extension k (.Revealed j) s := by
  cases n <;> try contradiction
  rename_i k ch s
  cases ch <;> simp [extSlot] at h
  subst_vars; exact ⟨_, _, rfl⟩

theorem free_pruned {a σ} (h : Sound a σ) (y : Idx) {n} (hn : nodesView a y.val = some n) :
    ∃ b b', arena.node_arena.NodeArena.remove a y = ok (some n, b) ∧
      (match extSlot n with
       | none => b' = b
       | some j => ∃ m, arena.node_arena.NodeArena.remove b j = ok (some m, b')) ∧ Freed a b' y := by
  obtain ⟨b, he, hw, hv, hb, _, hl, hs⟩ := remove_sizes a y h.wf
  rw [hn] at he
  cases hc : extSlot n with
  | none =>
    refine ⟨b, b, he, rfl, hw, ?_, by rw [hv, Function.update_self], hb, hs, hl⟩
    intro i
    by_cases hi : i = y.val
    · exact .inr ⟨by rw [hv, hi, Function.update_self], .inl hi⟩
    · exact .inl (by rw [hv, Function.update_of_ne hi])
  | some j =>
    obtain ⟨k, s, rfl⟩ := extSlot_some hc
    obtain ⟨B, hB⟩ := ((h.real.seek _ _ hn).2.2.1 _ _ _ rfl).2 j rfl
    have edge : ChildOf a y.val j.val := .inl ⟨_, _, _, hn, rfl⟩
    have hne : j.val ≠ y.val := by have := h.real.lower edge; exact fun he => (by rw [he] at this; omega)
    obtain ⟨b', he', hw', hv', hb', _, hl', hs'⟩ := remove_sizes b j hw
    rw [hv, Function.update_of_ne hne, hB] at he'
    refine ⟨b, b', he, ⟨_, he'⟩, hw', ?_, by rw [hv', Function.update_of_ne hne.symm, hv, Function.update_self],
      hb'.trans hb, hs'.trans hs, hl'.trans hl⟩
    intro i
    by_cases hj : i = j.val
    · subst i; exact .inr ⟨by rw [hv', Function.update_self], .inr edge⟩
    rw [hv', Function.update_of_ne hj, hv]
    by_cases hi : i = y.val
    · exact .inr ⟨by rw [hi, Function.update_self], .inl hi⟩
    · exact .inl (Function.update_of_ne hi _ _)

structure Cut (a b : Arena) (j y : Idx) (B : BranchData) (x : Fin 16)
    (c : Child) (cs : ChildVec) (r : RlpNode) : Prop where
  branch : nodesView a j.val = some (.Branch B)
  bit : (maskOf B).testBit x.val = true
  child : (childrenOf B)[rank (maskOf B) x.val]? = some y
  tag : y.val < TAG
  blind : TAG ≤ c.val
  fresh : blindedView a (c.val - TAG) = none
  table : blindedView b = Function.update (blindedView a) (c.val - TAG) (some r)
  write : cs.items.val = (childrenOf B).set (rank (maskOf B) x.val) c
  parent : nodesView b j.val = some (.Branch { B with children := cs })
  gone : nodesView b y.val = none
  rest : ∀ w, w ≠ j.val → nodesView b w = nodesView a w ∨
    (nodesView b w = none ∧ (w = y.val ∨ ChildOf a y.val w))
  wf : Wf b
  size : b.blinded.val.length ≤ a.blinded.val.length + 1

namespace Cut
variable {a b : Arena} {j y : Idx} {B : BranchData} {x : Fin 16} {c : Child} {cs : ChildVec} {r : RlpNode}
  (cut : Cut a b j y B x c cs r)

include cut

theorem edge : ChildOf a j.val y.val :=
  .inr ⟨_, _, cut.branch, List.mem_of_getElem? cut.child, cut.tag, rfl⟩

theorem other {w m} (hi : w ≠ j.val) (hn : nodesView b w = some m) : nodesView a w = some m := by
  rcases cut.rest w hi with he | ⟨he, -⟩
  · exact he.symm.trans hn
  · rw [he] at hn; contradiction

theorem stays (hu : UniqParent a) {w z m} (hw : nodesView b w = some m)
    (hedge : ChildOf a w z) (hzy : z ≠ y.val) (hz : z ≠ j.val) : nodesView b z = nodesView a z := by
  rcases cut.rest z hz with h | ⟨_, h⟩
  · exact h
  · rcases h with h | h
    · contradiction
    · rw [hu _ _ _ hedge h, cut.gone] at hw; contradiction

theorem classify {w C} (hn : nodesView b w = some (.Branch C)) (d : Nat) {z : Child}
    (hz : (childrenOf C)[d]? = some z) :
    (w = j.val ∧ d = rank (maskOf B) x.val ∧ z = c) ∨
    (∃ D, nodesView a w = some (.Branch D) ∧ (childrenOf D)[d]? = some z) := by
  by_cases hw : w = j.val
  · subst w; rw [cut.parent] at hn; cases hn
    change cs.items.val[d]? = _ at hz
    rw [cut.write] at hz
    by_cases he : rank (maskOf B) x.val = d
    · subst d; rw [List.getElem?_set_self (List.getElem?_eq_some_iff.mp cut.child).1] at hz
      exact .inl ⟨rfl, rfl, Option.some.inj hz.symm⟩
    · rw [List.getElem?_set_ne he] at hz
      exact .inr ⟨_, cut.branch, hz⟩
  · exact .inr ⟨_, cut.other hw hn, hz⟩

theorem revealed {w C} (hn : nodesView b w = some (.Branch C)) {d : Nat} {z : Child}
    (hz : (childrenOf C)[d]? = some z) (ht : z.val < TAG) :
    ∃ D, nodesView a w = some (.Branch D) ∧ (childrenOf D)[d]? = some z := by
  rcases cut.classify hn d hz with ⟨_, _, rfl⟩ | h
  · exact absurd ht (Nat.not_lt.mpr cut.blind)
  · exact h

theorem old {w z} (he : ChildOf b w z) : ChildOf a w z := by
  rcases he with ⟨_, _, _, hn, rfl⟩ | ⟨_, _, hn, hm, ht, rfl⟩
  · exact .inl ⟨_, _, _, cut.other (by rintro rfl; rw [cut.parent] at hn; cases hn) hn, rfl⟩
  · obtain ⟨_, hd⟩ := List.mem_iff_getElem?.mp hm
    obtain ⟨_, hB, hc⟩ := cut.revealed hn hd ht
    exact .inr ⟨_, _, hB, List.mem_of_getElem? hc, ht, rfl⟩


theorem keep_target (hu : UniqParent a) (hd : ChildNodup a) {σ w C t} {d : Nat} {z : Child}
    (hC : nodesView b w = some (.Branch C)) (hz : (childrenOf C)[d]? = some z)
    (h : Target a σ z t) : Target b σ z t := by
  unfold Target at *
  split_ifs at h ⊢ with ht
  · obtain ⟨_, hr, href⟩ := h
    exact ⟨_, blind_extends cut.fresh cut.table _ _ hr, href⟩
  · obtain ⟨D, hD, hget⟩ := cut.revealed hC hz (Nat.lt_of_not_le ht)
    have he : ChildOf a w z.val := .inr ⟨D, z, hD, List.mem_of_getElem? hget, Nat.lt_of_not_le ht, rfl⟩
    have hne : z.val ≠ y.val := by
      intro heq
      have he' : z = y := UScalar.eq_of_val_eq heq
      subst z
      have hw := hu _ _ _ he cut.edge
      subst w
      rw [cut.parent] at hC; cases hC
      rw [cut.branch] at hD; cases hD
      have hd' := hd _ _ cut.branch _ _ _ hget cut.child cut.tag
      change cs.items.val[d]? = _ at hz
      rw [hd', cut.write, List.getElem?_set_self (List.getElem?_eq_some_iff.mp cut.child).1] at hz
      have := cut.blind
      cases hz; contradiction
    refine ⟨?_, h.2⟩
    by_cases hj : z.val = j.val
    · exact ⟨_, by rw [hj]; exact cut.parent⟩
    · rw [cut.stays hu hC he hne hj]; exact h.1

theorem real {σ} (ha : Realizes a σ) (hu : UniqParent a) (hd : ChildNodup a)
    (hr : MatchesRef r (σ y.val)) : Realizes b σ := by
  intro w n hn
  by_cases hw : w = j.val
  · subst w
    rw [cut.parent] at hn; cases hn
    refine ⟨?_, (ha _ _ cut.branch).2⟩
    obtain ⟨ts, he, slots⟩ := ha.branch cut.branch
    rw [he]
    refine .branch (slots.map rfl ?_ ?_)
    · change cs.items.val.length = _
      rw [cut.write, List.length_set]
    intro d z t hz ht
    change ∃ z', cs.items.val[d]? = some z' ∧ Target b σ z' t
    by_cases hde : rank (maskOf B) x.val = d
    · subst d
      rw [cut.child] at hz; cases hz
      rw [Target, ite_eq_right (Nat.not_le.mpr cut.tag)] at ht
      refine ⟨c, by rw [cut.write, List.getElem?_set_self (List.getElem?_eq_some_iff.mp cut.child).1], ?_⟩
      rw [Target, ite_eq_left cut.blind, ← ht.2.1]
      exact ⟨r, by rw [cut.table, Function.update_self], hr⟩
    · have hc : cs.items.val[d]? = some z := by rw [cut.write, List.getElem?_set_ne hde, hz]
      exact ⟨z, hc, cut.keep_target hu hd cut.parent hc ht⟩
  have hn' := cut.other hw hn
  obtain ⟨hi, hf⟩ := ha _ _ hn'
  refine ⟨?_, hf⟩
  generalize σ w = t at hi ⊢
  cases hi with
  | empty => exact .empty _
  | leaf _ _ _ hsmall => exact .leaf _ _ _ hsmall
  | blinded _ _ _ hk href => exact .blinded _ _ _ hk href
  | ext _ _ k hk ho =>
    obtain ⟨D, hD⟩ := ho
    have he : ChildOf a w k.val := .inl ⟨_, k, _, hn', rfl⟩
    have hne : k.val ≠ y.val := fun heq => hw (hu _ _ _ (heq ▸ he) cut.edge)
    refine .ext _ _ _ hk ?_
    by_cases hj : k.val = j.val
    · exact ⟨_, by rw [hj]; exact cut.parent⟩
    · exact ⟨D, by rw [cut.stays hu hn he hne hj]; exact hD⟩
  | branch slots =>
    exact .branch (slots.map rfl rfl (fun _ _ _ hd' ht => ⟨_, hd', cut.keep_target hu hd hn hd' ht⟩))

theorem private_refs {σ} (h : Sound a σ) : PrivateRefs b := by
  have classify' : ∀ i d z, RefAt b i d z → (i = j.val ∧ d = rank (maskOf B) x.val ∧ z = c) ∨ RefAt a i d z := by
    rintro i d z ⟨_, hn, _, rfl, hz⟩
    rcases cut.classify hn d hz with hnew | ⟨D, hD, hd⟩
    · exact .inl hnew
    · exact .inr ⟨_, hD, D, rfl, hd⟩
  have none : ∀ i d, ¬ RefAt a i d c := by
    intro i d h0
    obtain ⟨_, hv⟩ := h.real.live h0 cut.blind
    rw [cut.fresh] at hv; contradiction
  intro i k d l z ht h1 h2
  rcases classify' _ _ _ h1 with ⟨hi, hd, hz⟩ | h1 <;> rcases classify' _ _ _ h2 with ⟨hk, hl, hz'⟩ | h2
  · exact ⟨hi.trans hk.symm, hd.trans hl.symm⟩
  · exact absurd (hz ▸ h2) (none _ _)
  · exact absurd (hz' ▸ h1) (none _ _)
  · exact h.own _ _ _ _ _ ht h1 h2

theorem nodup (hd : ChildNodup a) : ChildNodup b := by
  intro w D hw i k z hi hk ht
  obtain ⟨_, hB, hd1⟩ := cut.revealed hw hi ht
  obtain ⟨_, hC, hd2⟩ := cut.revealed hw hk ht
  rw [hB] at hC; cases hC
  exact hd _ _ hB _ _ _ hd1 hd2 ht

theorem forest {root} (ha : Forest a root) {σ} (hr : Realizes b σ) : Forest b root := by
  refine ⟨cut.wf, hr.seek, fun _ _ _ h1 h2 => ha.uniq _ _ _ (cut.old h1) (cut.old h2),
    cut.nodup ha.nodup, fun _ he => ha.free _ (cut.old he), ?_⟩
  intro w s hn
  have hw : w ≠ j.val := by rintro rfl; rw [cut.parent] at hn; cases hn
  exact ha.noE _ _ (cut.other hw hn)

theorem above {σ} (h : Realizes a σ) {w} (hw : height (σ j.val) < height (σ w)) :
    nodesView b w = nodesView a w := by
  have hne : w ≠ j.val := by rintro rfl; omega
  rcases cut.rest w hne with he | ⟨_, hcut⟩
  · exact he
  have := h.lower cut.edge
  rcases hcut with rfl | hx
  · omega
  · have := h.lower hx; omega


theorem chain {σ P} (h : Realizes a σ) :
    ∀ {st}, SChain a P st → (∀ e ∈ st, Reach a e.index.val j.val) → SChain b P st
  | [], _, _ | [_], _, _ => trivial
  | e :: f :: tail, hc, hreach => by
    obtain ⟨n, k, D, u, hn, hk, hD, hp, hx, hb, hd, ht, hpl⟩ := hc.1
    have he : BranchAt a e.index k n D := ⟨hn, hk, hD⟩
    have hlt := h.lower (he.child (List.mem_of_getElem? hd) ht)
    have hle := h.below (hreach f (by simp))
    have h1 := cut.above h (lt_of_le_of_lt hle hlt)
    have h2 := cut.above h (lt_of_le_of_lt hle (lt_of_lt_of_le hlt (h.below he.reach)))
    refine ⟨⟨n, k, D, u, h2.trans hn, hk, h1.trans hD, hp, hx, hb, hd, ht, hpl⟩, ?_⟩
    exact chain h hc.2 (fun v hv => hreach v (.tail _ hv))

theorem stack {σ root base P st p} (h : Realizes a σ) (hi : SInv a root base P st)
    (hl : st.getLast? = some p) (hp : Reach a p.index.val j.val) : SInv b root base P st := by
  have hr : ∀ e ∈ st, Reach a e.index.val j.val :=
    fun e he => (SChain.mem_reach hi.chain hl e he).trans hp
  refine ⟨cut.chain h hi.chain hr, hi.bottom, hi.base_le, ?_⟩
  intro e he
  by_cases hne : e.index.val = j.val
  · exact ⟨_, by rw [hne]; exact cut.parent⟩
  rcases cut.rest _ hne with hv | ⟨_, hgone⟩
  · rw [hv]; exact hi.occ _ he
  have hlt := h.lower cut.edge
  have hle := h.below (hr _ he)
  rcases hgone with heq | hx
  · rw [heq] at hle; omega
  · have := h.lower hx; omega

end Cut

/-- Removing the cached head of the walk hides that exact edge. The parent is
still on the cursor; other live indices retain their completed images. -/
theorem remove_pruned_node_spec (a : Arena) {σ} (h : Sound a σ) {root base} (hf : Forest a root)
    (ac : Cursor) (hi : SInv a root base ac.path.nibbles ac.stack.val)
    {es : List Entry} {p e : Entry} (hst : ac.stack.val = es ++ [p, e])
    {m r ep} (hm : nodesView a e.index.val = some m) (hc : stateOf m = some (.Cached r ep))
    (room : a.blinded.val.length < TAG) :
    arena.ArenaParallelSparseTrie.remove_pruned_node a ac ⦃ res =>
      let b := res.2.1
      let c := res.2.2
      res.1 = m ∧ c.path = ac.path ∧ c.stack.val = es ++ [p] ∧ SInv b root base c.path.nibbles c.stack.val ∧
      Sound b σ ∧ Forest b root ∧ nodesView b e.index.val = none ∧
      b.blinded.val.length ≤ a.blinded.val.length + 1 ∧
      ∃ z : Child, TAG ≤ z.val ∧ blindedView b (z.val - TAG) = some r ∧ MatchesRef r (σ e.index.val) ∧
        ∃ j x, EdgeAt b j x z ∧ EdgeAt a j x e.index ⦄ := by
  have hstack : ac.stack.val = (es ++ [p]) ++ [e] := by simp [hst]
  rw [hstack] at hi
  have hi' := hi.pop (by simp)
  obtain ⟨hlink, _⟩ := SChain.split2 (a := a) (P := ac.path.nibbles) (p := p) (e := e) es (by rw [List.append_assoc] at hi; exact hi.chain)
  obtain ⟨n, j, B, x, hn, hj, hB, _, hx, hb, hd, ht, hpl⟩ := hlink
  have hbranch : BranchAt a p.index j n B := ⟨hn, hj, hB⟩
  have hedge := hbranch.child (List.mem_of_getElem? hd) ht
  have hlt := h.real.lower hedge
  obtain ⟨ts, hts, hslots⟩ := h.real.branch hB
  obtain ⟨_, ht', htarget⟩ := hslots.get hb hd
  rw [Target, ite_eq_right (Nat.not_le.mpr ht)] at htarget
  have href : MatchesRef r (σ e.index.val) := by
    have ne := htarget.2.1.symm ▸ htarget.2.2
    exact ⟨ne, ref_of_cachedRef ne ((h.real _ _ hm).2 _ _ hc)⟩
  have hl : ac.stack.val.getLast? = some e := by simp [hst]
  obtain ⟨path, hpath, hp⟩ := cursor_head_path_eq ac _ hl (hi.head_le (e := e) (by simp))
  have hlast := path_last hx hpl hp
  have hns := (h.real.seek _ _ hm).2.1
  obtain ⟨c, a', hpop, hst', hcp, -, -, -, clean, -⟩ := cursor_pop_spec ac a h.wf _ _ m hstack hm hns
    (by intro u hu; simp at hu; subst u; exact ⟨n, j, B, hn, hj, hB⟩)
  have ha' := clean (.inl (by simp [isDirtyB, hc]))
  subst a'
  obtain ⟨b, b', hremove, hchild, hfreed⟩ := free_pruned h e.index hm
  obtain ⟨z, d, hin, hw, hz, hnone, hblind, hv, _, hbound⟩ :=
    insert_blinded_sizes b' r hfreed.wf (.inr (by rw [hfreed.size]; exact room))
  rw [hfreed.blind] at hnone hblind
  rw [hfreed.size] at hbound
  have hn' : nodesView d p.index.val = some n := by
    rw [hv, hfreed.above h.real (lt_of_lt_of_le hlt (h.real.below hbranch.reach)), hn]
  have hB' : nodesView d j.val = some (.Branch B) := by rw [hv, hfreed.above h.real hlt, hB]
  obtain ⟨back, hback, hwrite⟩ := branch_write (i := p.index) (j := j) hn' hj hB'
  obtain ⟨u, hnew, huv⟩ := dense_pos hb
  obtain ⟨put, hput, hset⟩ := dense_write B.children u e.index (by rw [huv]; exact hd)
  obtain ⟨hw', hv', hbl', _, hsize⟩ := hwrite { B with children := put z } hw
  let final := back { B with children := put z }
  have hne : e.index.val ≠ j.val := fun he => by rw [he] at hlt; omega
  have cut : Cut a final j e.index B x z (put z) r := by
    refine ⟨hB, hb, hd, ht, hz, hnone, hbl'.trans hblind, ?_, ?_, ?_, ?_, hw', ?_⟩
    · rw [hset, huv]; rfl
    · rw [hv', Function.update_self]
    · rw [hv', Function.update_of_ne hne, hv]; exact hfreed.gone
    · intro w hne'
      rw [hv', Function.update_of_ne hne', hv]; exact hfreed.view w
    · rw [hsize]; exact hbound
  have hr := cut.real h.real hf.uniq hf.nodup href
  have hfinal : Sound final σ := ⟨hw', hr, cut.private_refs h⟩
  have hstc := cut.stack h.real hi' (p := p) (by simp) hbranch.reach
  have hsel : EdgeAt final j x z := by
    refine ⟨_, cut.parent, hb, ?_⟩
    change (put z).items.val[rank (maskOf B) x.val]? = _
    rw [cut.write, List.getElem?_set_self (List.getElem?_eq_some_iff.mp hd).1]
  have hfree :
      (match extSlot m with
       | none => ok b
       | some child => do
         let (o, v) ← arena.node_arena.NodeArena.remove b child
         let _ ← core.option.Option.expect o (toStr "extension child exists")
         ok v) = ok b' := by
    cases he : extSlot m <;> rw [he] at hchild
    · exact congrArg ok hchild.symm
    · obtain ⟨_, hh⟩ := hchild; simp [hh, core.option.Option.expect, Result.ofOption]
  have hstate := node_state_ref_plain a e.index _ hm hns
  rw [hc] at hstate
  simp only [arena.ArenaParallelSparseTrie.remove_pruned_node, hpath, head_index_spec ac _ hl, hstate,
    bind_ok, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, hpop, uncurry_apply_pair,
    hremove, core.option.Option.expect, Result.ofOption, extension_child_spec]
  conv => lhs; arg 1; equals (ok b') => exact hfree
  simp only [bind_ok, cursor_head_spec c p (by simp [hst']),
    hlast, hin, uncurry_apply_pair, hback, hnew, hput, spec_ok]
  exact ⟨trivial, hcp, hst', by rw [hcp, hst']; exact hstc, hfinal, cut.forest hf hr, cut.gone, cut.size,
    z, hz, by rw [cut.table, Function.update_self], href, j, x, hsel, ⟨B, hB, hb, hd⟩⟩

/-- Reading the root immediately after hiding a cached child returns the root of
the original completed entries. Only a live non-root cursor entry can be cut. -/
theorem remove_pruned_node_root (S : Subtrie) {σ} (h : Sound S.arena σ) (hf : Forest S.arena S.root)
    (hi : SInv S.arena S.root 0 S.buffers.cursor.path.nibbles S.buffers.cursor.stack.val)
    {es : List Entry} {p e : Entry} (hst : S.buffers.cursor.stack.val = es ++ [p, e])
    {m r ep} (hm : nodesView S.arena e.index.val = some m) (hc : stateOf m = some (.Cached r ep))
    (room : S.arena.blinded.val.length < TAG) (hcan : Canonical (σ S.root.val)) (hk : KeysLen (σ S.root.val) 64)
    (hu : S.buffers.updates = none) (thresholds : arena.ArenaParallelismThresholds) (epoch : traits.TrieNodeEpoch) :
    (do
      let (_, b, ac) ← arena.ArenaParallelSparseTrie.remove_pruned_node S.arena S.buffers.cursor
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
        ⟨b, S.root, { S.buffers with cursor := ac }, thresholds⟩ epoch) ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie (σ S.root.val).entries) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  apply spec_bind (remove_pruned_node_spec S.arena h hf S.buffers.cursor hi hst hm hc room)
  rintro ⟨_, b, ac⟩ ⟨-, -, -, hI, hb, -⟩
  obtain ⟨x, rest, hbottom, hroot, -⟩ := hI.bottom
  have ho := hI.occ x (by rw [hbottom]; exact .head _)
  rw [hroot] at ho
  let T := arena.ArenaSparseSubtrie.mk b S.root S.path { S.buffers with cursor := ac } S.required_proofs
    S.num_leaves S.num_dirty_leaves
  exact root_of_image T hb.wf hb.real ho hu rfl (.inr hcan) hk thresholds epoch

end reth_trie_sparse.spec
