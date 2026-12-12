import RethTrieSparse.Spec.RevealLoop
import RethTrieSparse.Spec.UpdSparse

/-! # Which updates can still be deferred after a proof batch? -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- Interpret a path all the way to a visible slot in the sparse view itself. -/
theorem Seen.denotes {a i p j} (h : Seen a i p j) {u v} (hu : Denotes a i u) (hr : Route u p v) :
    Denotes a j v := by
  induction h generalizing u with
  | here => rw [← hr.nil]; exact hu
  | ext hn hk _ ih =>
    obtain ⟨_, ht⟩ := hu
    obtain ⟨g, B, bt, -, hB, hbt, rfl⟩ := ext_tree hn ht
    exact ih ⟨g + 1, by rw [subtreeAt, hB]; exact hbt⟩ (hr.over_ext hk)
  | @slot i x y p z he hT _ ih =>
    obtain ⟨B, hn, hb, hd⟩ := he
    obtain ⟨f, ht⟩ := hu
    obtain ⟨g, rfl⟩ := subtreeAt_pos ht
    simp only [subtreeAt, hn, branchTree] at ht
    obtain ⟨ts, hts, rfl⟩ := Option.map_eq_some_iff.mp ht
    obtain ⟨t, hx, -, hr'⟩ := hr.over_branch
    have hs := (slotsTree_get hts).2 x.val x.isLt
    simp only [Nat.zero_add, slotTree, hb, ite_true, hd, Nat.not_le_of_gt hT, ite_false, hx] at hs
    exact ih ⟨_, hs⟩ hr'

theorem Route.complete {u p v T} (h : Route u p v) (hv : Hides u T) :
    ∃ t, Route T p t ∧ Hides v t := by
  induction h generalizing T with
  | here => exact ⟨_, .here _, hv⟩
  | ext hk _ ih =>
    obtain ⟨d, rfl, hd⟩ := Hides.ext_iff.mp hv
    obtain ⟨_, hr, hh⟩ := ih hd
    exact ⟨_, .ext hk hr, hh⟩
  | slot hx hn _ ih =>
    obtain ⟨ds, rfl, -⟩ := Hides.branch_iff.mp hv
    obtain ⟨d, hd, hrel⟩ := ViewRel.slot (sparse := true) ⟨hv, by simp⟩ hx
    obtain ⟨_, hr, hh⟩ := ih hrel.hides
    exact ⟨_, .slot hd (mt hrel.hides.empty_iff.mpr hn) hr, hh⟩

/-- A hidden reference cannot occur at a visible address. Its completed node
has exactly the reference the arena stored. -/
theorem Waiting.missing {a root base P key req} (h : Waiting a root base P key req)
    {t} (hp : Presented true a root t) (hc : Canonical t) (hok : SeekOK a) :
    ∃ q v r, Route t q v ∧ v.ref = .ok r ∧ ¬ Visible a root q ∧ AimsAt P key req (base ++ q) := by
  obtain ⟨u, ⟨f, ht⟩, q, r, hr, ha⟩ := h
  obtain ⟨g, w, hw, hv⟩ := hp.unpack
  rw [subtreeAt_det hw ht] at hv
  obtain ⟨v, hq, hrel⟩ := hr.complete hv.hides
  refine ⟨q, v, r, hq, ?_, ?_, ha⟩
  · have hcv := hq.canon hc
    cases hrel with
    | refl => cases hcv
    | stub _ he => exact he
  · rintro ⟨_, hseen⟩
    obtain ⟨_, hblind⟩ := hseen.denotes ⟨f, ht⟩ hr
    exact subtreeAt_not_stub hok hblind _ rfl

/-- A stronger, caller-facing account of the new queue. No requested path
is the root or one of the paths just supplied in the proof slice. -/
structure Remaining (t : ATrie) (ps : List ProofNode) (us : List UEntry) (rs : List Ticket) : Prop where
  ordered : rs.Pairwise fun x y => x.1.val < y.1.val
  missing : ∀ r ∈ rs, ∃ x q v, us[r.1.val]? = some x ∧ Route t q v ∧ q ≠ [] ∧
    (∀ p ∈ ps, p.path.nibbles ≠ q) ∧ AimsAt x.2.1.nibbles x.1 r.2 q

theorem Revealed.remaining {a σ root ps b τ us rs} (h : Revealed a σ root [] ps b τ)
    {t} (hp : Presented true b root t) (hc : Canonical t)
    (hr : Requests b root [] us rs) : Remaining t ps.val us rs := by
  refine ⟨hr.ordered, ?_⟩
  intro r hmem
  obtain ⟨x, hx, hw⟩ := hr.addresses _ hmem
  obtain ⟨q, v, _, hq, _, hmiss, ha⟩ := hw.missing hp hc h.sound.real.seek
  refine ⟨x, q, v, hx, hq, ?_, ?_, ha⟩
  · rintro rfl; exact hmiss ⟨_, .here _⟩
  · intro p hmem he
    subst q; exact hmiss (h.seen p hmem)

theorem Remaining.none {t ps us rs} (h : Remaining t ps us rs)
    (hopen : ∀ q v, Route t q v → q ≠ [] → ∃ p ∈ ps, p.path.nibbles = q) : rs = [] := by
  by_contra hn
  obtain ⟨r, hr⟩ := List.exists_mem_of_ne_nil _ hn
  obtain ⟨x, q, v, -, hq, hne, hmiss, -⟩ := h.missing r hr
  obtain ⟨p, hm, he⟩ := hopen _ _ hq hne
  exact hmiss p hm he

theorem Realizes.small {a σ} (h : Realizes a σ) : SmallLeaves a :=
  fun i s v k hn => (h.upper i _ hn).1 s v k rfl

theorem Realizes.ainv {a σ i t} (h : Realizes a σ) (hf : Forest a i)
    (ho : ∃ n, nodesView a i.val = some n) (he : σ i.val = t) (hc : Canonical t)
    {base} (hk : KeysLen t (64 - base)) : AInv a i base 64 t true := by
  obtain ⟨n, hn⟩ := ho
  refine ⟨hf.wf, hf.seek, hf.uniq, hf.nodup, hf.free,
    fun _ _ hh => absurd hh (hf.noE _ _), ?_, .inr hc, hk⟩
  rw [← he]
  exact h.denotes (i := i) hn

end reth_trie_sparse.spec
