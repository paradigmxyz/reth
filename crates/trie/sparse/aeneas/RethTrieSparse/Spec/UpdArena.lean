import RethTrieSparse.Spec.UpdAbstract
import RethTrieSparse.Spec.WalkLemmas
import Mathlib.Logic.Relation

/-! # Leaf updates on the arena: reachability and framing

* ChildOf a p c: node c is a revealed child of node p (through an extension or a branch slot),
  the edges subtreeAt follows inside one arena. Reach is its reflexive-transitive closure.
* subtreeAt_frame: what a node denotes depends only on the nodes reachable from it and on the
  live blinded references. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

def ChildOf (a : Arena) (p c : Nat) : Prop :=
  (∃ k j s, nodesView a p = some (.Extension k (.Revealed j) s) ∧ j.val = c) ∨
  (∃ b j, nodesView a p = some (.Branch b) ∧ j ∈ childrenOf b ∧ j.val < TAG ∧ j.val = c)

def Reach (a : Arena) : Nat → Nat → Prop := Relation.ReflTransGen (ChildOf a)

/-- a' agrees with a on every node reachable from i. -/
def AgreeFrom (a a' : Arena) (i : Nat) : Prop := ∀ j, Reach a i j → nodesView a' j = nodesView a j

/-- Every live blinded reference of a is still there in a'. -/
def BlindedLe (a a' : Arena) : Prop := ∀ s r, blindedView a s = some r → blindedView a' s = some r

theorem AgreeFrom.reach {a a' : Arena} {i c : Nat} (h : AgreeFrom a a' i) (hr : Reach a i c) :
    AgreeFrom a a' c := fun x hx => h x (Relation.ReflTransGen.trans hr hx)

theorem AgreeFrom.child {a a' : Arena} {i c : Nat} (h : AgreeFrom a a' i) (hc : ChildOf a i c) :
    AgreeFrom a a' c := h.reach (Relation.ReflTransGen.single hc)

def FrameP (a a' : Arena) (f : Nat) : Prop :=
  ∀ (i : arena.node_arena.Index) (t : ATrie), subtreeAt f a i = some t → AgreeFrom a a' i.val →
    subtreeAt f a' i = some t

theorem slotTree_frame {a a' : Arena} {f : Nat} (hP : FrameP a a' f) (hb : BlindedLe a a') {b : BranchData}
    (hc : ∀ c ∈ childrenOf b, c.val < TAG → AgreeFrom a a' c.val) {n : Nat} {t : ATrie}
    (h : slotTree f a b n = some t) : slotTree f a' b n = some t := by
  rw [slotTree] at h ⊢
  by_cases hm : (maskOf b).testBit n = true
  · simp only [hm, ite_true] at h ⊢
    cases hcc : (childrenOf b)[rank (maskOf b) n]? with
    | none => simp [hcc] at h
    | some c =>
      simp only [hcc] at h ⊢
      by_cases ht : TAG ≤ c.val
      · simp only [ht, ite_true] at h ⊢
        cases hv : blindedView a (c.val - TAG) with
        | none => simp [hv] at h
        | some r => rw [hb _ _ hv]; simpa [hv] using h
      · simp only [ht, ite_false] at h ⊢
        exact hP _ _ h (hc c (List.mem_of_getElem? hcc) (by omega))
  · simp only [hm] at h ⊢; exact h

theorem slotsTree_frame {a a' : Arena} {f : Nat} (hP : FrameP a a' f) (hb : BlindedLe a a') {b : BranchData}
    (hc : ∀ c ∈ childrenOf b, c.val < TAG → AgreeFrom a a' c.val) :
    ∀ (k n : Nat) (ts : List ATrie), slotsTree f a b k n = some ts → slotsTree f a' b k n = some ts
  | 0, n, ts, h => by rw [slotsTree] at h ⊢; exact h
  | k + 1, n, ts, h => by
    rw [slotsTree] at h ⊢
    cases h1 : slotTree f a b n with
    | none => simp [h1] at h
    | some t =>
      cases h2 : slotsTree f a b k (n + 1) with
      | none => simp [h1, h2] at h
      | some ts' =>
        rw [slotTree_frame hP hb hc h1, slotsTree_frame hP hb hc k (n + 1) ts' h2]
        simpa [h1, h2] using h

theorem branchTree_frame {a a' : Arena} {f : Nat} (hP : FrameP a a' f) (hb : BlindedLe a a') {b : BranchData}
    (hc : ∀ c ∈ childrenOf b, c.val < TAG → AgreeFrom a a' c.val) {t : ATrie}
    (h : branchTree f a b = some t) : branchTree f a' b = some t := by
  rw [branchTree] at h ⊢
  cases hs : slotsTree f a b 16 0 with
  | none => simp [hs] at h
  | some ts => rw [slotsTree_frame hP hb hc 16 0 ts hs]; simpa [hs] using h

theorem frameP {a a' : Arena} (hb : BlindedLe a a') : ∀ f, FrameP a a' f
  | 0 => by intro i t h; simp [subtreeAt] at h
  | f + 1 => by
    have ih := frameP hb f
    intro i t h hag
    rw [subtreeAt] at h ⊢
    rw [hag i.val .refl]
    rcases hn : nodesView a i.val with _ | n
    · simp [hn] at h
    · simp only [hn] at h ⊢
      cases n with
      | EmptyRoot s => exact h
      | Leaf s v k => exact h
      | Extension k c s =>
        cases c with
        | Blinded r => exact h
        | Revealed j =>
          simp only at h ⊢
          have hchild : ChildOf a i.val j.val := Or.inl ⟨k, j, s, hn, rfl⟩
          rw [hag j.val (Relation.ReflTransGen.single hchild)]
          rcases hj : nodesView a j.val with _ | m
          · simp [hj] at h
          · simp only [hj] at h ⊢
            cases m with
            | Branch b =>
              dsimp only at h ⊢
              cases hbt : branchTree f a b with
              | none => simp [hbt] at h
              | some tb =>
                rw [branchTree_frame ih hb
                  (fun c hc hlt => (hag.child hchild).child (Or.inr ⟨b, c, hj, hc, hlt, rfl⟩)) hbt]
                simpa [hbt] using h
            | _ => simp at h
      | Branch b => exact branchTree_frame ih hb (fun c hc hlt => hag.child (Or.inr ⟨b, c, hn, hc, hlt, rfl⟩)) h
      | Subtrie s => exact h
      | TakenSubtrie => simp at h
      | Free => simp at h

/-- What a node denotes depends only on the nodes reachable from it and the live blinded
references. -/
theorem subtreeAt_frame {a a' : Arena} (hb : BlindedLe a a') {f : Nat} {i : arena.node_arena.Index} {t : ATrie}
    (h : subtreeAt f a i = some t) (hag : AgreeFrom a a' i.val) : subtreeAt f a' i = some t :=
  frameP hb f i t h hag

end reth_trie_sparse.spec
