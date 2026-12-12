import RethTrieSparse.Spec.Abstract

/-! # Node boundaries in a trie or in its sparse view -/

namespace reth_trie_sparse.spec

open reth_trie_sparse.abstract (ATrie Canonical)

abbrev Path := List (Fin 16)

/-- A node boundary in the trie, including the address of a hidden reference. An extension consumes its key as one
step; a leaf is addressed before its own suffix. -/
inductive Route : ATrie → Path → ATrie → Prop where
  | here (t) : Route t [] t
  | ext {k t p u} (key : k ≠ []) (down : Route t p u) : Route (.ext k t) (k ++ p) u
  | slot {ts : List ATrie} {x : Fin 16} {t p u} (atX : ts[x.val]? = some t)
      (nonempty : t ≠ .empty) (down : Route t p u) : Route (.branch ts) (x :: p) u

theorem Route.canon {t p u} (h : Route t p u) (hc : Canonical t) : Canonical u := by
  induction h with
  | here => exact hc
  | ext _ _ ih => cases hc; apply ih; assumption
  | slot hx hn _ ih =>
    cases hc with
    | branch _ _ kids => exact ih (kids _ (List.mem_of_getElem? hx) hn)

theorem Route.nil {t u} (h : Route t [] u) : t = u := by
  generalize he : ([] : Path) = p at h
  cases h with
  | here => rfl
  | ext hk _ => simp [hk] at he
  | slot => contradiction

theorem Route.over_ext {k c p u} (h : Route (.ext k c) (k ++ p) u) (hne : k ≠ []) : Route c p u := by
  generalize he : k ++ p = P at h
  cases h with
  | here => simp [hne] at he
  | ext _ hd => simp at he; exact he.symm ▸ hd

theorem Route.over_branch {ts x p u} (h : Route (.branch ts) (x :: p) u) :
    ∃ t, ts[x.val]? = some t ∧ t ≠ .empty ∧ Route t p u := by
  cases h with
  | slot hx hn hd => exact ⟨_, hx, hn, hd⟩

end reth_trie_sparse.spec
