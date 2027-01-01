import RethTrieSparse.Spec.Address
import RethTrieSparse.Spec.UpdAbstract

/-! # Leaf updates do not create or move hidden edges -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- Every still-hidden edge has the same reference at the same address as
before the edit. No assumption of hash injectivity is needed. -/
def NoNew (u v : ATrie) : Prop :=
  ∀ p r, Route v p (.blinded r) → Route u p (.blinded r)

theorem NoNew.refl (u) : NoNew u u := fun _ _ h => h

theorem NoNew.trans {u v w} (h : NoNew u v) (h' : NoNew v w) : NoNew u w :=
  fun p r => h p r ∘ h' p r

theorem NoNew.clear {u v} (hc : Canonical v) : NoNew u v := by
  intro p r hr; cases hr.canon hc

theorem NoNew.empty (u) : NoNew u .empty := by
  intro p r hr; cases hr

theorem NoNew.nonempty {u p r} (h : Route u p (.blinded r)) : u ≠ .empty := by
  rintro rfl; cases h

theorem NoNew.set {cs : List ATrie} {x : Fin 16} {c c' : ATrie} (hc : cs[x.val]? = some c)
    (h : NoNew c c') : NoNew (.branch cs) (.branch (cs.set x.val c')) := by
  intro p r hr
  cases hr with
  | @slot _ y d q _ hd hn hq =>
    by_cases he : x = y
    · subst y
      rw [List.getElem?_set_self (List.getElem?_eq_some_iff.mp hc).1] at hd
      cases hd
      have hu := h _ _ hq
      exact .slot hc (nonempty hu) hu
    · rw [List.getElem?_set_ne (fun h => he (Fin.ext h))] at hd
      exact .slot hd hn hq

theorem NoNew.ext {c d} (h : NoNew c d) (K : Path) : NoNew (.ext K c) (.ext K d) := by
  intro p r hr
  cases hr with
  | ext hk h' => exact .ext hk (h _ _ h')

theorem NoNew.wrap {c d} (h : NoNew c d) (K : Path) : NoNew (abstract.wrap K c) (abstract.wrap K d) := by
  unfold abstract.wrap; split
  · exact h
  · exact h.ext K

theorem route_wrap {K : Path} {t p u} (hr : Route t p u) : Route (abstract.wrap K t) (K ++ p) u := by
  unfold abstract.wrap; split
  · rename_i he; exact he ▸ hr
  · exact .ext (by assumption) hr

theorem route_unwrap {K p : Path} {c r} (h : Route (abstract.wrap K c) p (.blinded r)) :
    ∃ q, p = K ++ q ∧ Route c q (.blinded r) := by
  unfold abstract.wrap at h; split at h
  · rename_i he; exact ⟨_, by rw [he]; rfl, h⟩
  · cases h with | ext _ hd => exact ⟨_, rfl, hd⟩

theorem NoNew.split {K S R : Path} {a b : Fin 16} {c v} :
    NoNew (.ext (K ++ a :: S) c)
      (abstract.wrap K (abstract.twoBranch a (abstract.wrap S c) b (.leaf R v))) := by
  intro p r hr
  obtain ⟨q, rfl, hq⟩ := route_unwrap hr
  cases hq with
  | @slot _ x d q _ hd hn hq =>
    by_cases hb : b = x
    · subst x
      rw [List.getElem?_set_self (by simp)] at hd; cases hd; cases hq
    rw [List.getElem?_set_ne (fun h => hb (Fin.ext h))] at hd
    by_cases ha : a = x
    · subst x
      rw [List.getElem?_set_self (by simp)] at hd
      cases hd
      obtain ⟨l, rfl, hl⟩ := route_unwrap hq
      simpa using Route.ext (k := K ++ a :: S) (by simp) hl
    rw [List.getElem?_set_ne (fun h => ha (Fin.ext h))] at hd
    rw [List.getElem?_replicate, ite_eq_left x.isLt] at hd; cases hd; contradiction

end reth_trie_sparse.spec
