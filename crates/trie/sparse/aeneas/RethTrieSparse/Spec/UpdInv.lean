import RethTrieSparse.Spec.UpdLeaf

/-! # Leaf updates keep the arena invariants

The shape invariants the update proofs assume (`SeekOK`, `UniqParent`, `ChildNodup`) hold again
after rewriting a leaf, filling an empty root, or adding a leaf in an empty branch slot. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

theorem childOf_update_leaf {a a' : Arena} {i : Nat} {n : Node} {s : State} {v : alloc.vec.Vec U8}
    {k : nybbles.nibbles.Nibbles}
    (hv : nodesView a' = Function.update (nodesView a) i (some (.Leaf s v k)))
    (hn : nodesView a i = some n) (hne : ∀ k c s, n ≠ .Extension k c s) (hnb : ∀ B, n ≠ .Branch B) :
    ∀ p q, ChildOf a' p q ↔ ChildOf a p q := by
  intro p q
  unfold ChildOf
  by_cases hp : p = i
  · subst hp
    rw [hv, Function.update_self, hn]
    constructor
    · rintro (⟨k0, j, s0, h, -⟩ | ⟨b, j, h, -⟩) <;> cases h
    · rintro (⟨k0, j, s0, h, -⟩ | ⟨b, j, h, -⟩)
      · cases h; exact absurd rfl (hne _ _ _)
      · cases h; exact absurd rfl (hnb _)
  · rw [hv, Function.update_of_ne hp]

theorem subtreeAt_ne_none {f : Nat} {a : Arena} {i : arena.node_arena.Index} {t : ATrie}
    (h : subtreeAt f a i = some t) : nodesView a i.val ≠ none := by
  intro hn
  cases f with
  | zero => simp [subtreeAt] at h
  | succ f => simp [subtreeAt, hn] at h

theorem inv_update_leaf {a a' : Arena} {i : Nat} {n : Node} {s : State} {v : alloc.vec.Vec U8}
    {k : nybbles.nibbles.Nibbles}
    (hv : nodesView a' = Function.update (nodesView a) i (some (.Leaf s v k)))
    (hn : nodesView a i = some n) (hne : ∀ k c s, n ≠ .Extension k c s) (hnb : ∀ B, n ≠ .Branch B)
    (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a) :
    SeekOK a' ∧ UniqParent a' ∧ ChildNodup a' := by
  have hc := childOf_update_leaf hv hn hne hnb
  have hocc : ∀ w m, nodesView a w = some m → ∃ m', nodesView a' w = some m' := by
    intro w m hw
    by_cases h : w = i
    · subst h; rw [hv, Function.update_self]; exact ⟨_, rfl⟩
    · rw [hv, Function.update_of_ne h]; exact ⟨m, hw⟩
  have hbr : ∀ w B, nodesView a' w = some (.Branch B) → nodesView a w = some (.Branch B) := by
    intro w B hw
    by_cases h : w = i
    · subst h; rw [hv, Function.update_self] at hw; cases hw
    · rw [hv, Function.update_of_ne h] at hw; exact hw
  have hext : ∀ w k c s, nodesView a' w = some (.Extension k c s) → nodesView a w = some (.Extension k c s) := by
    intro w k c s hw
    by_cases h : w = i
    · subst h; rw [hv, Function.update_self] at hw; cases hw
    · rw [hv, Function.update_of_ne h] at hw; exact hw
  refine ⟨?_, fun p q y h1 h2 => hU p q y ((hc p y).mp h1) ((hc q y).mp h2),
    fun w B hB => hnd w B (hbr w B hB)⟩
  intro w m hw
  by_cases h : w = i
  · subst h; rw [hv, Function.update_self] at hw; cases hw
    exact ⟨by simp, by simp, by simp, by simp⟩
  · have hw0 : nodesView a w = some m := by rw [hv, Function.update_of_ne h] at hw; exact hw
    obtain ⟨g1, g2, g3, g4⟩ := hok w m hw0
    refine ⟨g1, g2, fun k c s he => ⟨(g3 k c s he).1, fun j hj => ?_⟩,
      fun B hB => ⟨(g4 B hB).1, fun c hc hcT => ?_⟩⟩
    · obtain ⟨B0, hB0⟩ := (g3 k c s he).2 j hj
      by_cases hji : j.val = i
      · rw [hji, hn] at hB0; cases hB0; exact absurd rfl (hnb _)
      · exact ⟨B0, by rw [hv, Function.update_of_ne hji]; exact hB0⟩
    · obtain ⟨m0, hm⟩ := (g4 B hB).2 c hc hcT
      exact hocc _ _ hm


theorem erase_branch_inv {n : Node} {B' : BranchData} (he : erase (.Branch B') = erase n) :
    ∃ B, n = .Branch B ∧ childrenOf B' = childrenOf B ∧ maskOf B' = maskOf B := by
  cases n <;> simp [erase] at he
  rename_i B
  refine ⟨B, rfl, ?_, ?_⟩
  · simp [childrenOf, he.1]
  · simp [maskOf, he.2]

theorem erase_ext_inv {n : Node} {k c s} (he : erase (.Extension k c s) = erase n) :
    ∃ s', n = .Extension k c s' := by
  cases n <;> simp [erase] at he
  obtain ⟨rfl, rfl⟩ := he; exact ⟨_, rfl⟩

theorem SameShape.childOf {a a' : Arena} (h : SameShape a a') {p q : Nat} (hc : ChildOf a' p q) :
    ChildOf a p q := by
  rcases hc with ⟨k, j, s, hp, hj⟩ | ⟨b, j, hp, hm, hT, hj⟩
  · obtain ⟨n, hn, he⟩ := h.nodesView_some hp
    obtain ⟨s', rfl⟩ := erase_ext_inv he
    exact Or.inl ⟨k, j, s', hn, hj⟩
  · obtain ⟨n, hn, he⟩ := h.nodesView_some hp
    obtain ⟨B, rfl, hcB, -⟩ := erase_branch_inv he
    exact Or.inr ⟨B, j, hn, hcB ▸ hm, hT, hj⟩

theorem SameShape.uniqParent {a a' : Arena} (h : SameShape a a') (hU : UniqParent a) : UniqParent a' :=
  fun p q y h1 h2 => hU p q y (h.childOf h1) (h.childOf h2)

theorem SameShape.childNodup {a a' : Arena} (h : SameShape a a') (hnd : ChildNodup a) : ChildNodup a' := by
  intro i B' hB' d1 d2 c h1 h2 hT
  obtain ⟨n, hn, he⟩ := h.nodesView_some hB'
  obtain ⟨B, rfl, hcB, -⟩ := erase_branch_inv he
  rw [hcB] at h1 h2
  exact hnd i B hn d1 d2 c h1 h2 hT

def IdxNodup (l : List arena.node_arena.BranchChild) : Prop :=
  ∀ (d1 d2 : Nat) (c : arena.node_arena.BranchChild), l[d1]? = some c → l[d2]? = some c → c.val < TAG → d1 = d2

theorem idxNodup_cons {x : arena.node_arena.BranchChild} {l : List arena.node_arena.BranchChild} :
    IdxNodup (x :: l) ↔ (x.val < TAG → x ∉ l) ∧ IdxNodup l := by
  constructor
  · intro h
    refine ⟨fun hT hm => ?_, fun d1 d2 c h1 h2 hT => ?_⟩
    · obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
      have := h 0 (d + 1) x rfl (by simpa using hd) hT
      omega
    · have := h (d1 + 1) (d2 + 1) c (by simpa using h1) (by simpa using h2) hT
      omega
  · rintro ⟨hx, hl⟩ d1 d2 c h1 h2 hT
    cases d1 with
    | zero =>
      cases d2 with
      | zero => rfl
      | succ d2 =>
        simp at h1 h2; subst h1
        exact absurd (List.mem_of_getElem? h2) (hx hT)
    | succ d1 =>
      cases d2 with
      | zero =>
        simp at h1 h2; subst h2
        exact absurd (List.mem_of_getElem? h1) (hx hT)
      | succ d2 =>
        simp at h1 h2
        have := hl d1 d2 c h1 h2 hT
        omega

theorem idxNodup_iff : ∀ l : List arena.node_arena.BranchChild,
    IdxNodup l ↔ (l.filter (fun c => decide (c.val < TAG))).Nodup
  | [] => by simp [IdxNodup]
  | x :: l => by
    rw [idxNodup_cons, idxNodup_iff l, List.filter_cons]
    by_cases hT : x.val < TAG
    · simp [hT, List.nodup_cons, List.mem_filter]
    · simp [hT]

theorem idxNodup_insertIdx {l : List arena.node_arena.BranchChild} (h : IdxNodup l)
    {z : arena.node_arena.BranchChild} (hz : z ∉ l) {r : Nat} (hr : r ≤ l.length) :
    IdxNodup (l.insertIdx r z) := by
  rw [idxNodup_iff] at h ⊢
  have hp : (l.insertIdx r z).Perm (z :: l) := List.perm_insertIdx z l hr
  refine (hp.filter _).nodup_iff.mpr ?_
  rw [List.filter_cons]
  split
  · exact List.nodup_cons.mpr ⟨fun hm => hz (List.mem_filter.mp hm).1, h⟩
  · exact h


theorem child_occ {a : Arena} (hok : SeekOK a) {p y : Nat} (h : ChildOf a p y) : nodesView a y ≠ none := by
  rcases h with ⟨k, j, s, hp, rfl⟩ | ⟨b, j, hp, hm, hT, rfl⟩
  · obtain ⟨B, hB⟩ := ((hok _ _ hp).2.2.1 k _ s rfl).2 j rfl
    rw [hB]; simp
  · obtain ⟨m, hm'⟩ := ((hok _ _ hp).2.2.2 b rfl).2 j hm hT
    rw [hm']; simp

theorem inv_nochild {a a3 : Arena} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    {ei j z : arena.node_arena.Index} {nod : Node}
    {B B3 : BranchData} {ls : State} {lv : alloc.vec.Vec U8} {lk : nybbles.nibbles.Nibbles}
    (hview : nodesView a3 = Function.update (Function.update (Function.update (nodesView a) z.val
      (some (.Leaf ls lv lk))) ei.val (some (withState nod .Dirty))) j.val (some (.Branch B3)))
    (hzn : nodesView a z.val = none) (hzT : z.val < TAG) (hn : nodesView a ei.val = some nod)
    (hj : branchIdxOf nod ei = some j) (hB : nodesView a j.val = some (.Branch B))
    {r : Nat} (hr : r ≤ (childrenOf B).length) (hc3 : childrenOf B3 = (childrenOf B).insertIdx r z) :
    UniqParent a3 ∧ ChildNodup a3 ∧ ∀ p y, ChildOf a3 p y → ChildOf a p y ∨ y = z.val := by
  have hze : z.val ≠ ei.val := by intro h; rw [h, hn] at hzn; cases hzn
  have hzj : z.val ≠ j.val := by intro h; rw [h, hB] at hzn; cases hzn
  have hext : ei.val ≠ j.val → ∃ k c s, nod = .Extension k c s := by
    intro hne
    rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩
    · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj; exact absurd rfl hne
    · exact ⟨k, c, s, rfl⟩
  have hzB : z ∉ childrenOf B := by
    intro hm
    exact child_occ hok (Or.inr ⟨B, z, hB, hm, hzT, rfl⟩) hzn
  have hcase : ∀ p y, ChildOf a3 p y → ChildOf a p y ∨ (p = j.val ∧ y = z.val) := by
    intro p y hc
    by_cases hpj : p = j.val
    · subst hpj
      rcases hc with ⟨k, c, s, hp, -⟩ | ⟨b, c, hp, hm, hT, rfl⟩
      · rw [hview, Function.update_self] at hp; cases hp
      · rw [hview, Function.update_self] at hp; cases hp
        change c ∈ childrenOf B3 at hm
        rw [hc3, List.mem_insertIdx hr] at hm
        rcases hm with rfl | hm
        · exact Or.inr ⟨rfl, rfl⟩
        · exact Or.inl (Or.inr ⟨B, c, hB, hm, hT, rfl⟩)
    by_cases hpEi : p = ei.val
    · subst hpEi
      obtain ⟨k, c, s, rfl⟩ := hext hpj
      rcases hc with ⟨k', c', s', hp, rfl⟩ | ⟨b, c', hp, -⟩
      · rw [hview, Function.update_of_ne hpj, Function.update_self] at hp
        simp only [withState, Option.some.injEq, arena.nodes.ArenaSparseNode.Extension.injEq] at hp
        obtain ⟨rfl, rfl, -⟩ := hp
        exact Or.inl (Or.inl ⟨k, c', s, hn, rfl⟩)
      · rw [hview, Function.update_of_ne hpj, Function.update_self] at hp
        simp [withState] at hp
    by_cases hpz : p = z.val
    · subst hpz
      rcases hc with ⟨k', c', s', hp, -⟩ | ⟨b, c', hp, -⟩ <;>
        rw [hview, Function.update_of_ne hpj, Function.update_of_ne hpEi, Function.update_self] at hp <;> cases hp
    · left
      have hv : nodesView a3 p = nodesView a p := by
        rw [hview, Function.update_of_ne hpj, Function.update_of_ne hpEi, Function.update_of_ne hpz]
      rcases hc with ⟨k', c', s', hp, h⟩ | ⟨b, c', hp, h⟩
      · rw [hv] at hp; exact Or.inl ⟨k', c', s', hp, h⟩
      · rw [hv] at hp; exact Or.inr ⟨b, c', hp, h⟩
  refine ⟨fun p q y h1 h2 => ?_, fun w B' hB' d1 d2 c h1 h2 hT => ?_,
    fun p y h => (hcase p y h).imp id And.right⟩
  · rcases hcase p y h1 with h1' | ⟨hp, hy⟩ <;> rcases hcase q y h2 with h2' | ⟨hq, hy'⟩
    · exact hU p q y h1' h2'
    · subst hy'; exact absurd hzn (child_occ hok h1')
    · subst hy; exact absurd hzn (child_occ hok h2')
    · rw [hp, hq]
  · by_cases hwj : w = j.val
    · subst hwj
      rw [hview, Function.update_self] at hB'; cases hB'
      have hI : IdxNodup (childrenOf B3) := by
        rw [hc3]; exact idxNodup_insertIdx (fun d1 d2 c h1 h2 hT => hnd _ _ hB d1 d2 c h1 h2 hT) hzB hr
      exact hI d1 d2 c h1 h2 hT
    by_cases hwe : w = ei.val
    · subst hwe
      obtain ⟨k, c0, s, rfl⟩ := hext hwj
      rw [hview, Function.update_of_ne hwj, Function.update_self] at hB'
      simp [withState] at hB'
    by_cases hwz : w = z.val
    · subst hwz
      rw [hview, Function.update_of_ne hwj, Function.update_of_ne hwe, Function.update_self] at hB'; cases hB'
    · rw [hview, Function.update_of_ne hwj, Function.update_of_ne hwe, Function.update_of_ne hwz] at hB'
      exact hnd w B' hB' d1 d2 c h1 h2 hT


theorem upsert_revealed_inv (a : Arena) (hwf : Wf a) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (c : Cursor) (fp : nybbles.nibbles.Nibbles) (e : Entry)
    (hl : c.stack.val.getLast? = some e) (hout : SeekOut a fp.nibbles .RevealedLeaf e)
    (hroot : ∀ p, ¬ ChildOf a p root.val) (value : Slice U8) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .RevealedLeaf ⦃ r =>
      SeekOK r.2.1 ∧ UniqParent r.2.1 ∧ ChildNodup r.2.1 ∧ ∀ p, ¬ ChildOf r.2.1 p r.2.2.2.val ⦄ := by
  obtain ⟨s, v, k, hn, -⟩ := hout
  apply spec_mono (upsert_leaf_revealed_spec a hwf c e hl hn root fp value)
  rintro ⟨res, a', c', root'⟩ ⟨-, hr', -, -, -, v2, -, hview⟩
  subst hr'
  have hc := childOf_update_leaf hview hn (by intros; simp) (by intros; simp)
  obtain ⟨g1, g2, g3⟩ := inv_update_leaf hview hn (by intros; simp) (by intros; simp) hok hU hnd
  exact ⟨g1, g2, g3, fun p h => hroot p ((hc p _).mp h)⟩

theorem upsert_empty_inv (a : Arena) (hwf : Wf a) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor)
    (fp : nybbles.nibbles.Nibbles) (hinv : SInv a root base fp.nibbles c.stack.val) (e : Entry)
    (hl : c.stack.val.getLast? = some e) (hout : SeekOut a fp.nibbles .EmptyRoot e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    (hroot' : ∀ p, ¬ ChildOf a p root.val)
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .EmptyRoot ⦃ r =>
      SeekOK r.2.1 ∧ UniqParent r.2.1 ∧ ChildNodup r.2.1 ∧ ∀ p, ¬ ChildOf r.2.1 p r.2.2.2.val ⦄ := by
  have hroot : ∃ s, nodesView a root.val = some (.EmptyRoot s) := by
    obtain ⟨s, hn⟩ := hout
    obtain ⟨e0, rest, h0, h0i, -⟩ := hinv.bottom
    obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
    cases es with
    | nil =>
      simp only [List.nil_append] at hes
      rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
      exact ⟨s, h0i ▸ hn⟩
    | cons r l => exact absurd hn (hnoE e (by rw [hes]; simp) s)
  obtain ⟨s, hn⟩ := hroot
  apply spec_mono (upsert_empty_root a hwf root base c fp hinv e hl hout hnoE ht value hv)
  rintro ⟨res, a', c', root'⟩ ⟨-, hr', -, -, -, ⟨v2, k, -, -, hview⟩, -⟩
  subst hr'
  have hc := childOf_update_leaf hview hn (by intros; simp) (by intros; simp)
  obtain ⟨g1, g2, g3⟩ := inv_update_leaf hview hn (by intros; simp) (by intros; simp) hok hU hnd
  exact ⟨g1, g2, g3, fun p h => hroot' p ((hc p _).mp h)⟩

/-! ## Where EmptyRoot nodes can be -/

theorem noE_update {F : Nat → Option Node} {j : Nat} {n : Node} (hn : ∀ s, n ≠ .EmptyRoot s)
    (h : ∀ w s, F w ≠ some (.EmptyRoot s)) : ∀ w s, Function.update F j (some n) w ≠ some (.EmptyRoot s) := by
  intro w s hw
  by_cases hj : w = j
  · subst hj; rw [Function.update_self] at hw; exact hn s (Option.some.inj hw)
  · rw [Function.update_of_ne hj] at hw; exact h w s hw

theorem noE_update_none {F : Nat → Option Node} {j : Nat}
    (h : ∀ w s, F w ≠ some (.EmptyRoot s)) : ∀ w s, Function.update F j none w ≠ some (.EmptyRoot s) := by
  intro w s hw
  by_cases hj : w = j
  · subst hj; rw [Function.update_self] at hw; cases hw
  · rw [Function.update_of_ne hj] at hw; exact h w s hw

theorem empty_of_update {F : Nat → Option Node} {j : Nat} {n : Node} (hn : ∀ s, n ≠ .EmptyRoot s) {w : Nat}
    {s : State} (hw : Function.update F j (some n) w = some (.EmptyRoot s)) : F w = some (.EmptyRoot s) := by
  by_cases hj : w = j
  · subst hj; rw [Function.update_self] at hw; exact absurd (Option.some.inj hw) (hn s)
  · rwa [Function.update_of_ne hj] at hw

theorem SameShape.empty {a a' : Arena} (h : SameShape a a') {w : Nat} {s : State}
    (hw : nodesView a' w = some (.EmptyRoot s)) : ∃ s', nodesView a w = some (.EmptyRoot s') := by
  obtain ⟨n, hn, he⟩ := h.nodesView_some hw
  cases n with
  | EmptyRoot s' => exact ⟨s', hn⟩
  | _ => simp [erase] at he

end reth_trie_sparse.spec
