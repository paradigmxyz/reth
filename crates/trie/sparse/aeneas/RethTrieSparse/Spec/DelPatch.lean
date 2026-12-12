import RethTrieSparse.Spec.DelSlots

/-! # Transport a deletion through the transient unary branch -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

open reth_trie_sparse.abstract (Del)

/-- Between detaching the leaf and possibly compressing its parent the completed
branch need not be canonical. Each nonempty child still is. -/
structure Reduced (u : ATrie) (K : List (Fin 16)) (ts : List ATrie) (path : List (Fin 16)) : Prop where
  nonempty : u ≠ .empty
  keep : NoNew u (abstract.wrap K (.branch ts))
  view : Del u (abstract.wrap K (.branch ts)) path
  complete : ∀ T, Hides u T → Canonical T →
    ∃ ds, Hides (.branch ts) (.branch ds) ∧ (u = T → ts = ds) ∧ CanonicalSlots ds ∧
      Del T (abstract.wrap K (.branch ds)) path

theorem reduce_leaf {ts : List ATrie} {x : Fin 16} {k v}
    (hl : ts.length = 16) (hs : ts[x.val]? = some (.leaf k v)) (K : List (Fin 16)) :
    Reduced (abstract.wrap K (.branch ts)) K (ts.set x.val .empty) (K ++ x :: k) := by
  refine ⟨by unfold abstract.wrap; split <;> simp, ((NoNew.empty _).set hs).wrap _,
    Del.wrap (abstract.upd_branch hl hs (del_leaf _ _)) _, ?_⟩
  intro T ht hc
  obtain ⟨ds, rfl, hd, hcd⟩ := ht.unwrap hc
  cases hcd with
  | branch h16 _ hall =>
    obtain ⟨d, hx, hv⟩ := (ViewRel.slot (sparse := true) ⟨hd, by simp⟩ hs)
    have hh := hv.hides
    cases hh
    refine ⟨_, hd.set _ (.refl .empty), ?_, ?_, Del.wrap (abstract.upd_branch h16 hx (del_leaf _ _)) _⟩
    · intro he
      unfold abstract.wrap at he
      split at he <;> simp only [ATrie.ext.injEq, ATrie.branch.injEq, true_and] at he <;> rw [he]
    · intro d hm hn
      rcases List.mem_or_eq_of_mem_set hm with hm | he
      · exact hall _ hm hn
      · exact absurd he hn

theorem Reduced.multi {a B f u K ts path} (h : Reduced u K ts path) (hs : LiveSlots a B f ts)
    (h2 : 2 ≤ popcount16 (maskOf B)) :
    Patch u (abstract.wrap K (.branch ts)) path (fun _ => False) := by
  intro T ht hc
  obtain ⟨ds, hd, he, hall, hdel⟩ := h.complete _ ht (hc.resolve_left (mt ht.empty_iff.mpr h.nonempty))
  refine ⟨_, hd.wrap _, ?_, abstract.canonical_wrap (hs.canonical h2 hd hall) rfl, hdel, h.keep⟩
  intro h0; rw [he h0]

theorem Sole.completed_mem {a B f ts x c t} (h : Sole a B f ts x c t)
    {ds d} (hd : Hides (.branch ts) (.branch ds)) (hx : ds[x.val]? = some d)
    (K p : List (Fin 16)) (w : ByteArray) :
    (p, w) ∈ (prependKey (K ++ [x]) d).entries ↔
      (p, w) ∈ (abstract.wrap K (.branch ds)).entries := by
  obtain ⟨_, he, hl, hrel⟩ := Hides.branch_iff.mp hd; cases he
  have h16 := hl.symm.trans (slotsTree_get h.slots).1
  rw [prepend_mem, abstract.mem_wrap_iff]
  simp only [abstract.mem_branch_iff h16]
  constructor
  · rintro ⟨r, rfl, hr⟩
    exact ⟨x :: r, List.append_assoc .., x, d, r, hx, rfl, hr⟩
  · rintro ⟨_, rfl, y, t', r, hy, rfl, hr⟩
    have hyx : y = x := by
      by_contra hne
      have hf : (maskOf B).testBit y.val = false := by
        by_contra! hb
        have hm := mem_setBits.mpr ⟨y.isLt, Bool.eq_true_of_not_eq_false hb⟩
        rw [h.bits, List.mem_singleton] at hm; exact hne (Fin.ext hm)
      have hem := (hrel _ _ _ (slot_absent h.slots y.isLt hf) hy).empty_iff.mp rfl
      rw [hem] at hr; simp [ATrie.entries] at hr
    subst y; rw [hx] at hy; cases hy
    exact ⟨r, (List.append_assoc K [x] r).symm, hr⟩

theorem subtreeAt_not_stub {a : Arena} (hok : SeekOK a) {f i u} (hu : subtreeAt f a i = some u) :
    ∀ r, u ≠ .blinded r := by
  rintro r rfl
  obtain ⟨n, hn⟩ := subtreeAt_occ hu
  obtain ⟨g, rfl⟩ := subtreeAt_pos hu
  unfold subtreeAt at hu; rw [hn] at hu
  cases n with
  | Subtrie s => exact (hok _ _ hn).2.1 s rfl
  | Extension k ch s =>
    cases ch <;> simp only at hu
    · split at hu <;> simp at hu
    · cases hu
  | Branch => simp [branchTree] at hu
  | _ => cases hu

theorem route_prepend {t T K p r} (hv : Hides t T) (hc : Canonical T)
    (hn : ∀ b, t ≠ .blinded b) (hr : Route (prependKey K t) p (.blinded r)) :
    ∃ q, p = K ++ q ∧ Route t q (.blinded r) := by
  cases t with
  | empty => rw [hv.empty_iff.mp rfl] at hc; cases hc
  | blinded => exact absurd rfl (hn _)
  | leaf => simp only [prependKey] at hr; cases hr
  | branch =>
    simp only [prependKey] at hr
    cases hr with | ext _ h => exact ⟨_, rfl, h⟩
  | ext k c =>
    simp only [prependKey] at hr
    obtain ⟨_, rfl, -⟩ := Hides.ext_iff.mp hv
    cases hc with
    | ext hkey _ _ =>
      cases hr with
      | ext _ h => exact ⟨_, List.append_assoc .., .ext hkey h⟩

theorem Reduced.unary {a B f u K ts path x c t} (h : Reduced u K ts path) (hok : SeekOK a)
    (hs : Sole a B f ts x c t) : Patch u (prependKey (K ++ [x]) t) path (fun _ => False) := by
  intro T ht hc
  obtain ⟨ds, hd, he, hall, hdel⟩ := h.complete _ ht (hc.resolve_left (mt ht.empty_iff.mpr h.nonempty))
  obtain ⟨d, hx, hv⟩ := ViewRel.slot (sparse := true) ⟨hd, by simp⟩ hs.slot
  have hcd := hall d (List.mem_of_getElem? hx) (mt hv.hides.empty_iff.mpr hs.live)
  refine ⟨_, ?_, ?_, prepend_canon (k := K ++ [x]) (by simp) hcd, Del.congr hdel (hs.completed_mem hd hx _), ?_⟩
  · have hh := hv.hides
    cases hh with
    | refl => exact .refl _
    | ext h' => exact .ext h'
    | branch hl hrel => exact .ext (.branch hl hrel)
    | stub => exact absurd rfl (subtreeAt_not_stub hok hs.sub _)
  · intro h0
    have hh := hs.slot
    rw [he h0, hx] at hh
    rw [Option.some.inj hh]
  · refine h.keep.trans ?_
    intro p r hr
    obtain ⟨q, rfl, hq⟩ := route_prepend hv.hides hcd (subtreeAt_not_stub hok hs.sub) hr
    rw [List.append_assoc]
    exact route_wrap (.slot hs.slot hs.live hq)

end reth_trie_sparse.spec
