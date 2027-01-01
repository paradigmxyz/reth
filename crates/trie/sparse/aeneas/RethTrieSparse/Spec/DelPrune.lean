import RethTrieSparse.Spec.DelPatch

/-! # Detaching a leaf

After the cursor pops the leaf, remove its arena slot and its parent's dense child, marking
both the parent and its physical branch dirty. This preserves the shape invariants before
any compression; only the canonical degree bound may temporarily fail. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

/-- The nonempty arena invariants, independent of the cursor and canonical degree bound. -/
structure Forest (a : Arena) (root : Idx) : Prop where
  wf : Wf a
  seek : SeekOK a
  uniq : UniqParent a
  nodup : ChildNodup a
  free : ∀ p, ¬ ChildOf a p root.val
  noE : ∀ w s, nodesView a w ≠ some (.EmptyRoot s)

theorem LInv.forest {a : Arena} {root base L P0 c t sparse} (h : LInv a root base L P0 c t sparse)
    (hc : Canonical t) : Forest a root :=
  ⟨h.wf, h.seekok, h.uniq, h.nodup, h.free, h.noE hc⟩

/-- All local writes either lie in the head's subtree or use unoccupied slots. -/
def Below (a b : Arena) (i : Idx) : Prop :=
  ∀ w, nodesView b w ≠ nodesView a w → Reach a i.val w ∨ nodesView a w = none

/-- Local effect of removing a dense child. The resulting branch may be unary. -/
structure Pruned (a b : Arena) (i j leaf : Idx) (n : Node) (B B' : BranchData) (x : Fin 16) : Prop where
  atNode : BranchAt a i j n B
  bit : (maskOf B).testBit x.val = true
  child : (childrenOf B)[rank (maskOf B) x.val]? = some leaf
  tag : leaf.val < TAG
  off : leaf.val ≠ i.val
  offBranch : leaf.val ≠ j.val
  erased : Erased B B' x
  wf : Wf b
  view : nodesView b = Function.update (Function.update (Function.update (nodesView a) leaf.val none)
    i.val (some (withState n .Dirty))) j.val (some (.Branch B'))
  blind : blindedView b = blindedView a
  len : b.nodes.val.length = a.nodes.val.length

theorem prune_spec {a : Arena} (hw : Wf a) (hok : SeekOK a) {i j leaf : Idx} {n : Node}
    {B : BranchData} {x : Fin 16} (h : BranchAt a i j n B) (hx : (maskOf B).testBit x.val = true)
    (hc : (childrenOf B)[rank (maskOf B) x.val]? = some leaf) (ht : leaf.val < TAG) {s v k}
    (hn : nodesView a leaf.val = some (.Leaf s v k)) :
    ∃ a1 st back B2 write B',
      arena.node_arena.NodeArena.remove a leaf = ok (some (.Leaf s v k), a1) ∧
      arena.node_state_mut a1 i = ok (st, back) ∧
      arena.branch_data_mut (back .Dirty) i = ok (B2, write) ∧
      arena.nodes.ArenaSparseNodeBranch.remove_child B2 (model.nibbleU8 x) = ok B' ∧
      Pruned a (write B') i j leaf n B B' x := by
  have hoi : leaf.val ≠ i.val := by
    intro he; rw [he, h.node] at hn
    have hj := h.idx
    rw [Option.some.inj hn] at hj; cases hj
  have hoj : leaf.val ≠ j.val := by intro he; rw [he, h.branch] at hn; cases hn
  obtain ⟨a1, hr, hw1, hv1, hb1, -, hl1⟩ := remove_spec_len a leaf hw
  rw [hn] at hr
  have hn1 : nodesView a1 i.val = some n := by rw [hv1, Function.update_of_ne hoi.symm, h.node]
  obtain ⟨st, back, hst, hback⟩ := node_state_mut_spec _ _ _ hn1 (branchIdxOf_kind h.idx)
  obtain ⟨hw2, hv2, shape⟩ := hback .Dirty hw1
  have hj2 : branchIdxOf (withState n .Dirty) i = some j := by
    have he : erase (withState n .Dirty) = erase n := by
      rcases h.cases' with ⟨rfl, -⟩ | ⟨_, _, rfl, -⟩ <;> rfl
    rw [erase_branchIdxOf he, h.idx]
  have hn2 : nodesView (back .Dirty) i.val = some (withState n .Dirty) := by rw [hv2, Function.update_self]
  obtain ⟨B2, hB2, hm2, hc2⟩ : ∃ B2, nodesView (back .Dirty) j.val = some (.Branch B2) ∧
      maskOf B2 = maskOf B ∧ childrenOf B2 = childrenOf B := by
    rw [hv2]
    rcases h.cases' with ⟨rfl, rfl⟩ | ⟨k0, s0, rfl, hij⟩
    · rw [Function.update_self]; exact ⟨_, rfl, rfl, rfl⟩
    · rw [Function.update_of_ne hij.symm, hv1, Function.update_of_ne hoj.symm, h.branch]
      exact ⟨B, rfl, rfl, rfl⟩
  obtain ⟨write, hwrite, hww⟩ := branch_data_mut_spec2 _ _ _ _ _ hn2 hj2 hB2
  obtain ⟨B', hrc, hclr, hm, hchildren, hd⟩ := remove_child_spec B2 x (by rw [hm2]; exact hx)
    (by rw [hm2, hc2]; exact ((hok _ _ h.branch).2.2.2 _ rfl).1)
  rw [hm2] at hm; rw [hc2, hm2] at hchildren
  obtain ⟨hw3, hv3, hb3⟩ := hww B' hw2
  refine ⟨_, _, _, _, _, _, hr, hst, hwrite, hrc, h, hx, hc, ht, hoi, hoj,
    ⟨hclr, hm, hchildren, hd⟩, hw3, by rw [hv3, hv2, hv1], by rw [hb3, shape.blindedView_eq, hb1], ?_⟩
  rw [branch_data_mut_len _ _ _ _ _ hn2 hj2 hB2 write hwrite, shape.length, hl1]

namespace Pruned

variable {a b : Arena} {i j leaf : Idx} {n : Node} {B B' : BranchData} {x : Fin 16}
  (h : Pruned a b i j leaf n B B' x)
include h

theorem edge : ChildOf a j.val leaf.val :=
  h.atNode.child (List.mem_of_getElem? h.child) h.tag

theorem other (w : Nat) (hi : w ≠ i.val) (hj : w ≠ j.val) (hl : w ≠ leaf.val) :
    nodesView b w = nodesView a w := by
  rw [h.view, Function.update_of_ne hj, Function.update_of_ne hi, Function.update_of_ne hl]

theorem below : Below a b i := by
  intro w hw
  by_cases hi : w = i.val
  · subst w; exact .inl .refl
  by_cases hj : w = j.val
  · subst w; exact .inl h.atNode.reach
  by_cases hl : w = leaf.val
  · subst w; exact .inl (h.atNode.reach.tail h.edge)
  exact absurd (h.other _ hi hj hl) hw

theorem updated : ∃ n', BranchAt b i j n' B' ∧ shortKeyOf n' = shortKeyOf n := by
  have hb : nodesView b j.val = some (.Branch B') := by rw [h.view, Function.update_self]
  rcases h.atNode.cases' with ⟨rfl, rfl⟩ | ⟨k, s, rfl, hne⟩
  · exact ⟨_, ⟨hb, rfl, hb⟩, rfl⟩
  · exact ⟨.Extension k (.Revealed j) .Dirty, ⟨by
      rw [h.view, Function.update_of_ne hne, Function.update_self]; rfl, rfl, hb⟩, rfl⟩

theorem edit (hu : UniqParent a) :
    Edit a i.val (nodesView b) (fun w => w = leaf.val ∨ w = j.val ∨ w = i.val) := by
  rw [h.view, Function.update_comm h.off, Function.update_comm h.offBranch]
  refine (((Edit.start (.mark h.atNode.idx)).write ?_ (.branch h.erased.dirty)).child hu (.inl rfl) h.edge .free)
  intro p hp
  rcases branchIdx_step h.atNode.node h.atNode.idx with he | hch
  · exact .inl he.symm
  · exact .inr (hu _ _ _ hp hch)

theorem cache {P : List (Fin 16)} {e : Entry} {st : List Entry} (hi : e.index = i)
    (hu : UniqParent a) (hc : SChain a P st) (hl : st.getLast? = some e) (hI : CacheInv a st) :
    CacheInv b st := by
  subst i
  have hEdit := h.edit hu
  obtain ⟨_, hnew, -⟩ := h.updated
  exact hEdit.in_place hI hc hl (by rw [hnew.node]; simp) h.blind

theorem agree (hok : SeekOK a) (hu : UniqParent a) (hdup : ChildNodup a)
    {f : Nat} {t : ATrie} (ht : subtreeAt f a i = some t) :
    ∀ c ∈ childrenOf B', c.val < TAG → AgreeFrom a b c.val := by
  intro c hc ht' w hw
  have hm := h.erased.mem hc
  have hcc := h.atNode.child hm ht'
  have hne : c.val ≠ leaf.val := by
    intro he; have := UScalar.eq_of_val_eq he; subst c
    exact h.erased.absent (hdup _ _ h.atNode.branch) h.child h.tag hc
  obtain ⟨g, tj, htj⟩ := branchIdx_denotes ht h.atNode.node h.atNode.idx h.atNode.branch
  have haj := no_cycle hok _ htj
  refine h.other w ?_ ?_ ?_
  · rintro rfl
    exact haj (.head' hcc (hw.trans h.atNode.reach))
  · rintro rfl
    exact haj (.head' hcc hw)
  · rintro rfl
    exact disjoint_siblings hu hcc h.edge hne haj _ .refl hw

theorem classify {w : Nat} {m : Node} (hw : nodesView b w = some m) :
    (w = j.val ∧ m = .Branch B') ∨
    (∃ k s, nodesView a w = some (.Extension k (.Revealed j) s) ∧ m = .Extension k (.Revealed j) .Dirty) ∨
    (w ≠ j.val ∧ nodesView a w = some m) := by
  by_cases hj : w = j.val
  · subst w; rw [h.view, Function.update_self] at hw; cases hw; exact .inl ⟨rfl, rfl⟩
  by_cases hi : w = i.val
  · subst w; rw [h.view, Function.update_of_ne hj, Function.update_self] at hw; cases hw
    rcases h.atNode.cases' with ⟨-, he⟩ | ⟨k, s, rfl, -⟩
    · exact absurd (congrArg UScalar.val he) hj
    · exact .inr (.inl ⟨k, s, h.atNode.node, rfl⟩)
  by_cases hl : w = leaf.val
  · subst w; rw [h.view, Function.update_of_ne hj, Function.update_of_ne hi, Function.update_self] at hw
    cases hw
  · exact .inr (.inr ⟨hj, (h.other _ hi hj hl).symm.trans hw⟩)

theorem edge_old {p w : Nat} (hp : ChildOf b p w) : ChildOf a p w := by
  rcases hp with ⟨k, c, s, hn, rfl⟩ | ⟨C, c, hn, hm, ht, rfl⟩
  · rcases h.classify hn with ⟨-, he⟩ | ⟨k0, s0, h0, he⟩ | ⟨-, h0⟩
    · cases he
    · cases he; exact .inl ⟨_, _, _, h0, rfl⟩
    · exact .inl ⟨_, _, _, h0, rfl⟩
  · rcases h.classify hn with ⟨rfl, he⟩ | ⟨_, _, -, he⟩ | ⟨-, h0⟩
    · cases he; exact h.atNode.child (h.erased.mem hm) ht
    · cases he
    · exact .inr ⟨_, _, h0, hm, ht, rfl⟩

theorem forest {root : Idx} (ha : Forest a root) {s v k} (hl : nodesView a leaf.val = some (.Leaf s v k)) :
    Forest b root := by
  obtain ⟨n', hn', -⟩ := h.updated
  have occ : ∀ w m, nodesView a w = some m → w ≠ leaf.val → ∃ m', nodesView b w = some m' := by
    intro w m hw hne
    by_cases hi : w = i.val
    · subst w; exact ⟨_, hn'.node⟩
    by_cases hj : w = j.val
    · subst w; exact ⟨_, hn'.branch⟩
    exact ⟨_, (h.other _ hi hj hne).trans hw⟩
  have br : ∀ w C, nodesView a w = some (.Branch C) → ∃ C', nodesView b w = some (.Branch C') := by
    intro w C hw
    by_cases hj : w = j.val
    · subst w; exact ⟨_, hn'.branch⟩
    have hi : w ≠ i.val := by
      intro he; subst w; rw [h.atNode.node] at hw
      rcases h.atNode.cases' with ⟨-, he⟩ | ⟨_, _, he, -⟩
      · exact hj (congrArg UScalar.val he)
      · rw [he] at hw; cases hw
    have hne : w ≠ leaf.val := by rintro rfl; rw [hl] at hw; cases hw
    exact ⟨_, (h.other _ hi hj hne).trans hw⟩
  refine ⟨h.wf, ?_, fun p q w hp hq => ha.uniq _ _ _ (h.edge_old hp) (h.edge_old hq), ?_,
    fun p hp => ha.free p (h.edge_old hp), ?_⟩
  · intro w m hw
    rcases h.classify hw with ⟨rfl, rfl⟩ | ⟨l, st, hold, rfl⟩ | ⟨hwj, hold⟩
    · refine ⟨by simp, by simp, by simp, ?_⟩
      rintro C he; cases he
      obtain ⟨hlen, children⟩ := (ha.seek _ _ h.atNode.branch).2.2.2 B rfl
      refine ⟨h.erased.length hlen, ?_⟩
      intro c hc ht
      obtain ⟨n0, h0⟩ := children c (h.erased.mem hc) ht
      refine occ _ _ h0 (fun he => ?_)
      have := UScalar.eq_of_val_eq he; subst c
      exact h.erased.absent (ha.nodup _ _ h.atNode.branch) h.child h.tag hc
    · refine ⟨by simp, by simp, ?_, by simp⟩
      intro l' c s' he; cases he
      refine ⟨((ha.seek _ _ hold).2.2.1 _ _ _ rfl).1, ?_⟩
      intro y hy; cases hy; exact ⟨_, hn'.branch⟩
    · refine seekOKAt_mono (ha.seek _ _ hold) (fun _ _ _ _ _ h0 => br _ _ h0) ?_
      intro C c he hc ht m0 h0; subst m
      refine occ _ _ h0 (fun he => hwj (ha.uniq _ _ _
        (.inr ⟨C, c, hold, hc, ht, he⟩) h.edge))
  · intro w C hw
    rcases h.classify hw with ⟨-, he⟩ | ⟨_, _, -, he⟩ | ⟨-, hold⟩
    · cases he; exact h.erased.nodup (ha.nodup _ _ h.atNode.branch)
    · cases he
    · exact ha.nodup _ _ hold
  · intro w s0 hw
    rcases h.classify hw with ⟨-, he⟩ | ⟨_, _, -, he⟩ | ⟨-, hold⟩
    · cases he
    · cases he
    · exact ha.noE _ _ hold

/-- At the logical parent, clearing the slot really deletes that key. The siblings, the
extension prefix (if any) and the remaining key lengths are unchanged. -/
theorem denote {root : Idx} (ha : Forest a root) (hb : Forest b root)
    {s v k} (hl : nodesView a leaf.val = some (.Leaf s v k))
    {f : Nat} {u t : ATrie} (ht : subtreeAt (f + 1) a i = some u) (hv : Hides u t) (hc : Canonical t) :
    ∃ ts, LiveSlots b B' f ts ∧
      subtreeAt (f + 1) b i = some (abstract.wrap (shortKeyOf n) (.branch ts)) ∧
      Reduced u (shortKeyOf n) ts (shortKeyOf n ++ x :: k.nibbles) ∧
      1 ≤ popcount16 (maskOf B') := by
  obtain ⟨ts, hf, he, h2⟩ := h.atNode.full ha.seek ha.noE ht hv hc
  obtain ⟨c, tc, hch, hslot, -, hsub, -⟩ := hf.at_bit h.bit
  rw [h.child] at hch; cases hch
  have heq := subtreeAt_leaf hl (hsub h.tag)
  subst tc
  have hf' := hf.erase h.erased (b := b) (fun _ _ h0 => by rw [h.blind]; exact h0)
    (h.agree ha.seek ha.uniq ha.nodup ht)
  obtain ⟨n', hn', hsk⟩ := h.updated
  refine ⟨_, hf', by rw [← hsk]; exact hn'.denote hb.seek hf'.slots, ?_, by have := h.erased.count; omega⟩
  rw [he]; exact reduce_leaf (slotsTree_get hf.slots).1 hslot _

theorem survivor (hdup : ChildNodup a) (hp : ∀ c ∈ childrenOf B, c ≠ leaf → CanPromote a c) :
    ∀ c ∈ childrenOf B', CanPromote b c := by
  intro c hc
  have hne : c ≠ leaf := by
    rintro rfl; exact h.erased.absent (hdup _ _ h.atNode.branch) h.child h.tag hc
  obtain ⟨ht, he⟩ := hp c (h.erased.mem hc) hne
  refine ⟨ht, ?_⟩
  intro k r s hn
  rcases h.classify hn with ⟨-, h0⟩ | ⟨_, _, -, h0⟩ | ⟨-, h0⟩
  · cases h0
  · cases h0
  · exact he _ _ _ h0

end Pruned

end reth_trie_sparse.spec
