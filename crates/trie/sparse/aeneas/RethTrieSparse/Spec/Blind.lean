import RethTrieSparse.Spec.WalkMain

/-! # What a sparse view commits to

A stored reference may hide a nonempty subtree whose actual node reference it is.
The witness is local to each hidden edge; no assumption compares the two root hashes.
This works with both embedded short RLPs and hashed nodes, without a collision assumption. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- The left node is obtained by hiding zero or more nonempty children of the right one. -/
inductive Hides : ATrie → ATrie → Prop where
  | refl (t) : Hides t t
  | stub {r t} (nonempty : t ≠ .empty) (ref : t.ref = .ok r) : Hides (.blinded r) t
  | ext {k c d} (child : Hides c d) : Hides (.ext k c) (.ext k d)
  | branch {cs ds : List ATrie} (len : cs.length = ds.length)
      (slot : ∀ (i : Nat) (c d : ATrie), cs[i]? = some c → ds[i]? = some d → Hides c d) :
      Hides (.branch cs) (.branch ds)

theorem refsOf_congr : ∀ {cs ds : List ATrie}, cs.length = ds.length →
    (∀ (i : Nat) (c d : ATrie), cs[i]? = some c → ds[i]? = some d → c.ref = d.ref) →
    abstract.refsOf cs = abstract.refsOf ds
  | [], [], _, _ => rfl
  | [], _ :: _, hl, _ | _ :: _, [], hl, _ => by simp at hl
  | c :: cs, d :: ds, hl, h => by
    rw [abstract.refsOf, abstract.refsOf, h 0 c d rfl rfl,
      refsOf_congr (cs := cs) (ds := ds) (by simpa using hl)
        (fun i _ _ h1 h2 => h (i + 1) _ _ h1 h2)]

theorem Hides.ref_eq {t u : ATrie} (h : Hides t u) : t.ref = u.ref := by
  induction h with
  | refl => rfl
  | stub _ hr => exact hr.symm
  | ext _ ih => rw [ATrie.ref, ATrie.ref, ih]
  | branch hl _ ih => rw [ATrie.ref, ATrie.ref, refsOf_congr hl ih]

theorem Hides.empty_iff {t u : ATrie} (h : Hides t u) : t = .empty ↔ u = .empty := by
  cases h with
  | refl => rfl
  | stub hn _ => simp [hn]
  | _ => simp

theorem cachedRef_congr {t u : ATrie} (he : t = .empty ↔ u = .empty) (hr : t.ref = u.ref) :
    cachedRef t = cachedRef u := by
  by_cases h : t = .empty
  · rw [he.mp h, h]
  have h' := mt he.mpr h
  have eq : ∀ v : ATrie, v ≠ .empty → cachedRef v =
      (match v.ref with | .ok r => some (model.ofBytes r) | .error _ => none) := by
    intro v hv
    cases v <;> first | rfl | contradiction
  rw [eq t h, eq u h', hr]

theorem Hides.cachedRef_eq {t u : ATrie} (h : Hides t u) : cachedRef t = cachedRef u :=
  cachedRef_congr h.empty_iff h.ref_eq

theorem Hides.height_le {t u : ATrie} (h : Hides t u) : height t ≤ height u := by
  induction h with
  | refl => exact le_rfl
  | stub => exact Nat.zero_le _
  | ext _ ih => simp only [height]; omega
  | @branch cs ds hl _ ih =>
    rw [height, height]
    apply Nat.add_le_add_left
    suffices ∀ xs ys : List ATrie, xs.length = ys.length →
        (∀ (i : Nat) (c d : ATrie), xs[i]? = some c → ys[i]? = some d → height c ≤ height d) →
        heightList xs ≤ heightList ys from this cs ds hl ih
    intro xs
    induction xs with
    | nil => intro ys _ _; simp [heightList]
    | cons x xs ind =>
      rintro (_ | ⟨y, ys⟩) hlen hlt
      · simp at hlen
      · rw [heightList, heightList]
        exact max_le_max (hlt 0 x y rfl rfl)
          (ind ys (by simpa using hlen) (fun i _ _ h1 h2 => hlt (i + 1) _ _ h1 h2))

theorem Hides.trans {t u v : ATrie} (h1 : Hides t u) (h2 : Hides u v) : Hides t v := by
  induction h1 generalizing v with
  | refl => exact h2
  | stub hn hr => exact .stub (mt h2.empty_iff.mpr hn) (h2.ref_eq.symm.trans hr)
  | ext hc ih =>
    cases h2 with
    | refl => exact .ext hc
    | ext hd => exact .ext (ih hd)
  | @branch cs ds hl hs ih =>
    cases h2 with
    | refl => exact .branch hl hs
    | branch hl' hs' =>
      refine .branch (hl.trans hl') ?_
      intro i c d hc hd
      have hi : i < ds.length := by rw [← hl]; exact (List.getElem?_eq_some_iff.mp hc).1
      have hh := List.getElem?_eq_getElem hi
      exact ih i _ _ hc hh (hs' i _ _ hh hd)

end reth_trie_sparse.spec
