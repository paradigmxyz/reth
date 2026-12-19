import RethTrieSparse.Spec.UpdInv

/-! # Delayed cache invalidation during leaf updates

The cursor can leave a stale cached reference above an edit. Such a reference must have a
dirty descendant on the stack. Popping that descendant invalidates both its logical parent
and the physical branch under it. With only the parentless root left there can be no stale
references. The argument covers the whole arena, including nodes outside the root's subtree. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- The bound needed by the RLP encoder, including for leaves not on the current path. -/
def SmallLeaves (a : Arena) : Prop :=
  ∀ i s v k, nodesView a i = some (.Leaf s v k) → v.val.length < 2 ^ 30

def DirtyAt (a : Arena) (i : Nat) : Prop :=
  ∃ n, nodesView a i = some n ∧ isDirtyB n = true

/-- A wrong cached reference has a dirty descendant still waiting to be popped. -/
def Pending (a : Arena) (st : List Entry) : Prop :=
  ∀ f i t n r ep, subtreeAt f a i = some t → nodesView a i.val = some n → stateOf n = some (.Cached r ep) →
    cachedRef t ≠ some r.bytes → ∃ e ∈ st, DirtyAt a e.index.val ∧ Reach a i.val e.index.val

def CacheInv (a : Arena) (st : List Entry) : Prop := SmallLeaves a ∧ Pending a st

theorem CacheOK.pending {a : Arena} (h : CacheOK a) (st : List Entry) : Pending a st :=
  fun f i t n r ep ht hn hs bad => absurd (h f i t n r ep ht hn hs) bad

theorem DirtyAt.not_cached {a : Arena} {i : Nat} {n : Node} {r ep} (hd : DirtyAt a i)
    (hn : nodesView a i = some n) (hs : stateOf n = some (.Cached r ep)) : False := by
  obtain ⟨m, hm, h⟩ := hd
  rw [hn] at hm; cases hm; simp [isDirtyB, hs] at h

theorem Pending.finish {a : Arena} {st : List Entry} {root : arena.node_arena.Index} {base P}
    (h : Pending a st) (hs : SInv a root base P st) (hl : st.length = 1)
    (hfree : ∀ p, ¬ ChildOf a p root.val) : CacheOK a := by
  intro f i t n r ep ht hn hc
  by_contra hbad
  obtain ⟨e, he, hd, hr⟩ := h f i t n r ep ht hn hc hbad
  obtain ⟨e0, rest, h0, hi, -⟩ := hs.bottom
  rw [h0] at hl he; simp at hl; subst rest; simp at he; subst e
  rcases Relation.ReflTransGen.cases_tail hr with h | ⟨q, -, hq⟩
  · exact hd.not_cached (h ▸ hn) hc
  · exact hfree q (hi ▸ hq)

theorem SmallLeaves.sameShape {a b : Arena} (h : SmallLeaves a) (hs : SameShape a b) : SmallLeaves b := by
  intro i s v k hn
  obtain ⟨n, hn0, he⟩ := hs.nodesView_some hn
  cases n with
  | Leaf s0 v0 k0 =>
    simp only [erase, arena.nodes.ArenaSparseNode.Leaf.injEq, true_and] at he
    obtain ⟨rfl, rfl⟩ := he
    exact h _ _ _ _ hn0
  | _ => simp [erase] at he

theorem SameShape.reach {a b : Arena} (hs : SameShape a b) {x y : Nat} (h : Reach a x y) : Reach b x y := by
  induction h with
  | refl => exact .refl
  | tail _ h ih => exact ih.tail (hs.symm.childOf h)

theorem SChain.mem_reach {a : Arena} {P : List (Fin 16)} {e : Entry} :
    ∀ {st : List Entry}, SChain a P st → st.getLast? = some e →
      ∀ y ∈ st, Reach a y.index.val e.index.val
  | [], _, _, _, hy => by cases hy
  | [x], _, hl, y, hy => by
    simp at hl hy; subst x; subst y; exact .refl
  | x :: z :: l, hc, hl, y, hy => by
    have hh : (z :: l).getLast? = some e := by simpa using hl
    rcases List.mem_cons.mp hy with rfl | hy
    · exact hc.1.reach.trans (SChain.mem_reach hc.2 hh z (by simp))
    · exact SChain.mem_reach hc.2 hh y hy

theorem Pending.at_head {a : Arena} {st : List Entry} {e : Entry} {P : List (Fin 16)}
    (h : Pending a st) (hc : SChain a P st) (hl : st.getLast? = some e)
    {f i t n r ep} (ht : subtreeAt f a i = some t) (hn : nodesView a i.val = some n)
    (hs : stateOf n = some (.Cached r ep)) (bad : cachedRef t ≠ some r.bytes) :
    Reach a i.val e.index.val := by
  obtain ⟨y, hy, -, hr⟩ := h _ _ _ _ _ _ ht hn hs bad
  exact hr.trans (hc.mem_reach hl y hy)

theorem branchIdx_step {a : Arena} {i j : arena.node_arena.Index} {nod : Node}
    (hn : nodesView a i.val = some nod) (hj : branchIdxOf nod i = some j) :
    i.val = j.val ∨ ChildOf a i.val j.val := by
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj; exact Or.inl rfl
  · cases c with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j0 =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      exact Or.inr (Or.inl ⟨k, j0, s, hn, rfl⟩)

theorem reach_parent {a : Arena} (hU : UniqParent a) {i j y : Nat} (hr : Reach a i y)
    (hne : i ≠ y) (hc : ChildOf a j y) : Reach a i j := by
  rcases Relation.ReflTransGen.cases_tail hr with he | ⟨q, hq, hqy⟩
  · exact absurd he.symm hne
  · rwa [← hU _ _ _ hqy hc]

theorem StackMoves.cache {a b : Arena} {st st' : List Entry} (h : StackMoves a st b st')
    (hU : UniqParent a) (hI : CacheInv a st) : UniqParent b ∧ CacheInv b st' := by
  induction h with
  | start => exact ⟨hU, hI⟩
  | descend _ hp ih =>
    refine ⟨ih.1, ih.2.1, ?_⟩
    intro f i t n r ep ht hn hs bad
    obtain ⟨y, hy, hd, hr⟩ := ih.2.2 _ _ _ _ _ _ ht hn hs bad
    exact ⟨y, hp.subset hy, hd, hr⟩
  | @pop b b' es e m _ hm shape clean mark ih =>
    obtain ⟨hu, hsmall, hpend⟩ := ih
    refine ⟨shape.uniqParent hu, hsmall.sameShape shape, ?_⟩
    intro f i t n r ep ht hn hs bad
    rw [shape.subtreeAt_eq] at ht
    cases hdirty : isDirtyB m with
    | false =>
      rw [clean hdirty] at hn ⊢
      obtain ⟨y, hy, hd, hr⟩ := hpend _ _ _ _ _ _ ht hn hs bad
      rcases List.mem_append.mp hy with hy | hy
      · exact ⟨y, hy, hd, hr⟩
      · simp at hy; subst y
        obtain ⟨_, h, hd⟩ := hd; rw [hm] at h; cases h; simp [hdirty] at hd
    | true =>
      obtain ⟨p, pn, j, B, hp, hpn, hj, hB, hje, hv⟩ := mark hdirty
      have hdj : DirtyAt b' j.val := ⟨_, by rw [hv, popMark, Function.update_self], rfl⟩
      have hdp : DirtyAt b' p.index.val := by
        by_cases h : p.index.val = j.val
        · rwa [h]
        · refine ⟨withState pn .Dirty, by rw [hv, popMark, Function.update_of_ne h, Function.update_self], ?_⟩
          rcases branchIdxOf_kind hj with ⟨b0, rfl⟩ | ⟨k, c, s, rfl⟩ <;> rfl
      have hij : i.val ≠ j.val := fun h => hdj.not_cached (h ▸ hn) hs
      have hip : i.val ≠ p.index.val := fun h => hdp.not_cached (h ▸ hn) hs
      rw [hv, popMark, Function.update_of_ne hij, Function.update_of_ne hip] at hn
      obtain ⟨y, hy, hd, hr⟩ := hpend _ _ _ _ _ _ ht hn hs bad
      rcases List.mem_append.mp hy with hy | hy
      · refine ⟨y, hy, ?_, shape.reach hr⟩
        by_cases hyj : y.index.val = j.val
        · rwa [hyj]
        by_cases hyp : y.index.val = p.index.val
        · rwa [hyp]
        unfold DirtyAt; rw [hv, popMark, Function.update_of_ne hyj, Function.update_of_ne hyp]
        exact hd
      · simp at hy; subst y
        have hie : i.val ≠ e.index.val := fun h => hd.not_cached (h ▸ hn) hs
        have hrj := reach_parent hu hr hie hje
        refine ⟨p, List.mem_of_getLast? hp, hdp, shape.reach ?_⟩
        rcases branchIdx_step hpn hj with h | h
        · rwa [h]
        · exact reach_parent hu hrj hij h

/-! ## Rewriting a subtree

An edit replaces a connected set of old nodes below the head, and may allocate slots.
Each written slot is either free or dirty. Repointing the parent is separate: that branch
can still be cached, but now lies above the replacement head. -/

def FreshWrite (m : Option Node) : Prop :=
  (∀ n, m = some n → isDirtyB n = true) ∧
  ∀ s v k, m = some (.Leaf s v k) → v.val.length < 2 ^ 30

theorem FreshWrite.free : FreshWrite none := by simp [FreshWrite]

theorem FreshWrite.leaf {v : alloc.vec.Vec U8} (h : v.val.length < 2 ^ 30) (k) :
    FreshWrite (some (.Leaf .Dirty v k)) := by
  refine ⟨by rintro _ ⟨⟩; rfl, ?_⟩
  rintro s v' k' h'; cases h'; exact h

theorem FreshWrite.branch {B : BranchData} (hs : B.state = .Dirty) :
    FreshWrite (some (.Branch B)) := by
  refine ⟨?_, by simp⟩
  intro n h; cases h; simp [isDirtyB, stateOf, hs]

theorem FreshWrite.ext (k ch) : FreshWrite (some (.Extension k ch .Dirty)) := by
  refine ⟨?_, by simp⟩
  intro n h; cases h; rfl

theorem FreshWrite.mark {n : Node} {i j} (hj : branchIdxOf n i = some j) :
    FreshWrite (some (withState n .Dirty)) := by
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩
  · exact .branch rfl
  · exact .ext _ _

structure Edit (a : Arena) (old : Nat) (F : Nat → Option Node) (D : Nat → Prop) : Prop where
  head : D old
  boundary : ∀ p w, D w → ChildOf a p w → w = old ∨ D p
  inside : ∀ w, D w → FreshWrite (F w)
  outside : ∀ w, ¬ D w → F w = nodesView a w

theorem Edit.start {a : Arena} {old : Nat} {m : Option Node} (h : FreshWrite m) :
    Edit a old (Function.update (nodesView a) old m) (· = old) :=
  ⟨rfl, fun _ _ hw _ => .inl hw, fun w hw => by subst w; rwa [Function.update_self],
    fun _ hw => Function.update_of_ne hw _ _⟩

theorem Edit.write {a : Arena} {old w : Nat} {F D} (h : Edit a old F D) {m : Option Node}
    (hb : ∀ p, ChildOf a p w → w = old ∨ D p) (hm : FreshWrite m) :
    Edit a old (Function.update F w m) (fun x => x = w ∨ D x) := by
  refine ⟨.inr h.head, ?_, ?_, ?_⟩
  · rintro p y (rfl | hy) hp
    · exact (hb p hp).imp id Or.inr
    · exact (h.boundary p y hy hp).imp id Or.inr
  · intro x hx
    by_cases he : x = w
    · subst x; rwa [Function.update_self]
    · rw [Function.update_of_ne he]; exact h.inside _ (hx.resolve_left he)
  · intro x hx
    rw [Function.update_of_ne (fun he => hx (.inl he)), h.outside x (fun hd => hx (.inr hd))]

theorem Edit.insert {a : Arena} {old w : Nat} {F D} (h : Edit a old F D) (hok : SeekOK a)
    (hw : F w = none) {m : Option Node} (hm : FreshWrite m) :
    Edit a old (Function.update F w m) (fun x => x = w ∨ D x) := by
  apply h.write _ hm
  intro p hp
  by_cases hd : D w
  · exact h.boundary p w hd hp
  · rw [h.outside w hd] at hw
    exact absurd hw (child_occ hok hp)

theorem Edit.child {a : Arena} {old w p : Nat} {F D} (h : Edit a old F D) (hu : UniqParent a)
    (hp : D p) (hc : ChildOf a p w) {m : Option Node} (hm : FreshWrite m) :
    Edit a old (Function.update F w m) (fun x => x = w ∨ D x) :=
  h.write (fun q hq => .inr (by rw [hu _ _ _ hq hc]; exact hp)) hm

theorem childOf_eq {a b : Arena} {x y : Nat} (he : nodesView b x = nodesView a x) :
    ChildOf b x y ↔ ChildOf a x y := by simp only [ChildOf, he]

theorem Edit.commit {a b : Arena} {e e' : Entry} {st st' : List Entry} {P : List (Fin 16)} {F D}
    (h : Edit a e.index.val F D) (hI : CacheInv a st) (hc : SChain a P st) (hl : st.getLast? = some e)
    (he' : e' ∈ st') (hd : DirtyAt b e'.index.val) (hb : blindedView b = blindedView a)
    (hroute : e.index = e'.index ∨ ∀ p, ChildOf a p e.index.val → Reach b p e'.index.val)
    (hfinal : ∀ i, nodesView b i = F i ∨
      (Reach b i e'.index.val ∧ ∃ B, nodesView b i = some (.Branch B))) : CacheInv b st' := by
  -- Outside the writes and the new head's ancestors, all children also lie outside.
  let out := fun i => ¬ D i ∧ ¬ Reach b i e'.index.val
  have same : ∀ i, out i → nodesView b i = nodesView a i := by
    intro i hi
    exact ((hfinal i).resolve_right (fun h' => hi.2 h'.1)).trans (h.outside i hi.1)
  have step : ∀ i j, out i → ChildOf a i j → out j := by
    intro i j hi hij
    have hbij := (childOf_eq (same i hi)).mpr hij
    refine ⟨fun hj => ?_, fun hr => hi.2 (.head hbij hr)⟩
    rcases h.boundary i j hj hij with rfl | hdi
    · rcases hroute with eq | hr
      · exact hi.2 (by rw [← eq]; exact .single hbij)
      · exact hi.2 (hr _ hij)
    · exact hi.1 hdi
  have old_reach : ∀ i j, out i → Reach a i j → out j := by
    intro i j hi hr
    induction hr with
    | refl => exact hi
    | tail _ ht ih => exact step _ _ ih ht
  have agree : ∀ i, out i → AgreeFrom b a i := by
    intro i hi j hj
    have ho : out j := by
      induction hj with
      | refl => exact hi
      | tail _ ht ih => exact step _ _ ih ((childOf_eq (same _ ih)).mp ht)
    exact (same _ ho).symm
  constructor
  · intro i s v k hn
    rcases hfinal i with hv | ⟨-, B, hB⟩
    · rw [hv] at hn
      by_cases hdi : D i
      · exact (h.inside i hdi).2 _ _ _ hn
      · rw [h.outside i hdi] at hn
        exact hI.1 _ _ _ _ hn
    · rw [hB] at hn; cases hn
  · intro f i t n r ep ht hn hs bad
    refine ⟨e', he', hd, ?_⟩
    by_contra hnr
    have ho : out i.val := by
      refine ⟨fun hi => ?_, hnr⟩
      have hv := (hfinal i.val).resolve_right (fun h' => hnr h'.1)
      rw [hv] at hn
      have d := (h.inside i.val hi).1 n hn
      simp [isDirtyB, hs] at d
    have htr := subtreeAt_frame (a' := a) (fun s r h => by rw [hb] at h; exact h) ht (agree i.val ho)
    rw [same _ ho] at hn
    exact (old_reach _ _ ho (hI.2.at_head hc hl htr hn hs bad)).1 h.head

theorem Edit.in_place {a b : Arena} {e : Entry} {st : List Entry} {P : List (Fin 16)} {D}
    (h : Edit a e.index.val (nodesView b) D) (hI : CacheInv a st) (hc : SChain a P st)
    (hl : st.getLast? = some e) (ho : nodesView b e.index.val ≠ none)
    (hb : blindedView b = blindedView a) : CacheInv b st := by
  obtain ⟨n, hn⟩ := Option.ne_none_iff_exists'.mp ho
  exact h.commit hI hc hl (List.mem_of_getLast? hl) ⟨n, hn, (h.inside _ h.head).1 n hn⟩ hb
    (.inl rfl) (fun _ => .inl rfl)

end reth_trie_sparse.spec
