import RethTrieSparse.Spec.Blind
import RethTrieSparse.Spec.Frontier

/-! # Transport a concrete edit through an arbitrary completion -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

open reth_trie_sparse.abstract (Change Upd)

theorem Hides.ext_iff {K c T} :
    Hides (.ext K c) T ↔ ∃ d, T = .ext K d ∧ Hides c d := by
  constructor
  · intro h
    cases h with
    | refl => exact ⟨_, rfl, .refl _⟩
    | ext h => exact ⟨_, rfl, h⟩
  · rintro ⟨_, rfl, h⟩; exact .ext h

theorem Hides.branch_iff {cs T} :
    Hides (.branch cs) T ↔ ∃ ds, T = .branch ds ∧ cs.length = ds.length ∧
      ∀ (i : Nat) c d, cs[i]? = some c → ds[i]? = some d → Hides c d := by
  constructor
  · intro h
    cases h with
    | refl =>
      refine ⟨cs, rfl, rfl, ?_⟩
      intro i c d hc hd; rw [hc] at hd; cases hd; exact .refl _
    | branch hl hs => exact ⟨_, rfl, hl, hs⟩
  · rintro ⟨_, rfl, hl, hs⟩; exact .branch hl hs

theorem Hides.set {cs ds : List ATrie} (h : Hides (.branch cs) (.branch ds)) (i : Nat)
    {x y : ATrie} (he : Hides x y) :
    Hides (.branch (cs.set i x)) (.branch (ds.set i y)) := by
  obtain ⟨_, hds, hl, hall⟩ := Hides.branch_iff.mp h
  cases hds
  refine .branch (by simp [hl]) ?_
  intro j c d hc hd
  by_cases hij : i = j
  · subst j
    have hi := (List.getElem?_eq_some_iff.mp hc).1
    rw [List.length_set] at hi
    rw [List.getElem?_set_self hi] at hc
    rw [List.getElem?_set_self (by omega)] at hd
    cases hc; cases hd; exact he
  · rw [List.getElem?_set_ne hij] at hc hd
    exact hall _ _ _ hc hd

theorem Hides.wrap {c d : ATrie} (h : Hides c d) (k : List (Fin 16)) :
    Hides (abstract.wrap k c) (abstract.wrap k d) := by
  unfold abstract.wrap; split
  · exact h
  · exact .ext h

theorem Hides.two {x y x' y'} (a b : Fin 16) (hx : Hides x x') (hy : Hides y y') :
    Hides (abstract.twoBranch a x b y) (abstract.twoBranch a x' b y') :=
  ((Hides.refl (.branch (List.replicate 16 .empty))).set a.val hx).set b.val hy

/-- Every completion of the old view admits a completion of the new one with just
the specified change. No hidden node is introduced into a fully visible input.
The edited node here is nonempty; deleting the very last leaf is handled separately. -/
def Patch (u u' : ATrie) (k : List (Fin 16)) (v : ByteArray → Prop) : Prop :=
  ∀ T, Hides u T → (T = .empty ∨ Canonical T) →
    ∃ T', Hides u' T' ∧ (u = T → u' = T') ∧ Canonical T' ∧ Change T T' k v ∧ NoNew u u'

abbrev Put (u u' : ATrie) (k : List (Fin 16)) (v : ByteArray) := Patch u u' k (· = v)

theorem Patch.canonical {u u' k v} (h : Patch u u' k v) (hc : Canonical u) : Canonical u' := by
  obtain ⟨T', -, he, hcan, -⟩ := h u (.refl _) (.inr hc)
  rwa [he rfl]

theorem Patch.on_visible {u u' k v} (id : ∀ T, Hides u T → u = T) (hc : Canonical u')
    (h : Change u u' k v) : Patch u u' k v := by
  intro T hv _
  rw [← id T hv]
  exact ⟨_, .refl _, fun _ => rfl, hc, h, .clear hc⟩

theorem Patch.set {cs : List ATrie} {x : Fin 16} {c c' k v}
    (hc : cs[x.val]? = some c) (h : Patch c c' k v) :
    Patch (.branch cs) (.branch (cs.set x.val c')) (x :: k) v := by
  intro T hT hcan
  obtain ⟨ds, rfl, hl, hs⟩ := Hides.branch_iff.mp hT
  obtain ⟨hd, hcs⟩ : ds.length = 16 ∧ ∀ d ∈ ds, d ≠ .empty → Canonical d := by
    rcases hcan with h | h
    · cases h
    · cases h with | branch hl _ ha => exact ⟨hl, ha⟩
  have hx : x.val < ds.length := by rw [hd]; exact x.isLt
  have hx' := List.getElem?_eq_getElem hx
  obtain ⟨d', hd', he, hcd, hch, hkeep⟩ := h _ (hs _ _ _ hc hx') (or_iff_not_imp_left.mpr
    (hcs _ (List.getElem_mem _)))
  refine ⟨.branch (ds.set x.val d'), hT.set _ hd', ?_,
    abstract.canonical_set (hcan.resolve_left (by simp)) _ hcd, abstract.upd_branch hd hx' hch, hkeep.set hc⟩
  intro heq; cases heq
  rw [hc] at hx'
  rw [he (Option.some.inj hx')]

theorem Patch.ext {cs ds k v} (h : Patch (.branch cs) (.branch ds) k v) (K : List (Fin 16)) :
    Patch (.ext K (.branch cs)) (.ext K (.branch ds)) (K ++ k) v := by
  intro T hT hcan
  obtain ⟨D, rfl, hD⟩ := Hides.ext_iff.mp hT
  have hc := hcan.resolve_left (by simp)
  obtain ⟨D', hd', he, hc', hch, hkeep⟩ := h _ hD (.inr (by cases hc; assumption))
  obtain ⟨ts, rfl, -⟩ := Hides.branch_iff.mp hd'
  refine ⟨_, .ext hd', ?_, abstract.canonical_ext_set hc hc' rfl, abstract.upd_ext hch _, hkeep.ext _⟩
  intro h0; cases h0; rw [he rfl]

end reth_trie_sparse.spec
