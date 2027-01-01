import RethTrieSparse.Spec.CopyStep

/-! # The finished copy has the same completion and prunes by epoch -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

/-- Whether a child was already hidden, was pruned now, or was retained. In the
last case its destination index names a copy of this very child. -/
inductive Decision (A : Arena) (cutoff : Epoch) (ρ : Origin) : Child → Child → Prop where
  | hidden {c z : Child} (was : TAG ≤ c.val) (now : TAG ≤ z.val) : Decision A cutoff ρ c z
  | pruned {c z : Child} {n r ep} (src : c.val < TAG) (cached : nodesView A c.val = some n)
      (state : stateOf n = some (.Cached r ep)) (old : ep < cutoff) (now : TAG ≤ z.val) : Decision A cutoff ρ c z
  | kept {c z : Child} {n r ep} (src : c.val < TAG) (cached : nodesView A c.val = some n)
      (state : stateOf n = some (.Cached r ep)) (young : ¬ ep < cutoff) (tag : z.val < TAG)
      (origin : ρ z.val = c.val) : Decision A cutoff ρ c z

theorem Decision.rewrite {A cutoff ρ c z z' f} (h : Decision A cutoff ρ c z) (he : sweep.Recode f z z') :
    Decision A cutoff ρ c z' := by
  have ge : TAG ≤ z.val → TAG ≤ z'.val := by
    intro ht; rw [sweep.Recode, ite_eq_left ht] at he; omega
  cases h with
  | hidden was now => exact .hidden was (ge now)
  | pruned lt hn hs old now => exact .pruned lt hn hs old (ge now)
  | kept lt hn hs young tag origin =>
    rw [sweep.Recode, ite_eq_right (Nat.not_le.mpr tag)] at he
    subst z'; exact .kept lt hn hs young tag origin

theorem Decision.retained {A cutoff ρ c z} (h : Decision A cutoff ρ c z) (ht : z.val < TAG) :
    c.val < TAG ∧ ρ z.val = c.val ∧ ∃ n r ep, nodesView A c.val = some n ∧
      stateOf n = some (.Cached r ep) ∧ ¬ ep < cutoff := by
  cases h with
  | hidden _ now | pruned _ _ _ _ now => exact absurd ht (Nat.not_lt.mpr now)
  | kept lt hn hs young _ ho => exact ⟨lt, ho, _, _, _, hn, hs, young⟩

structure Projection (A : Arena) (cutoff : Epoch) (b : Arena) (ρ : Origin) : Prop where
  headers : Headers A b ρ
  inj : ∀ i j, Live b i → Live b j → ρ i = ρ j → i = j
  edges : ∀ i d c, RefAt b i d c → ∃ x, RefAt A (ρ i) d x ∧ Decision A cutoff ρ x c

theorem Projection.original {A cutoff b ρ} (h : Projection A cutoff b ρ) {i j} (he : ChildOf b i j) :
    Live b i ∧ ChildOf A (ρ i) (ρ j) := by
  rcases he with ⟨k, q, s, hn, rfl⟩ | ⟨B, z, hn, hm, ht, rfl⟩
  · obtain ⟨n, hx, hh⟩ := h.headers _ _ hn
    refine ⟨⟨_, hn⟩, ?_⟩
    cases hh with
    | plain hno _ => contradiction
    | ext he _ => exact .inl ⟨_, _, _, hx, he.symm⟩
  · obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
    obtain ⟨c, hc, hdec⟩ := h.edges i d z ⟨_, hn, _, rfl, hd⟩
    obtain ⟨hlt, ho, -⟩ := hdec.retained ht
    exact ⟨⟨_, hn⟩, by rw [ho]; exact ref_child hc hlt⟩

theorem Projection.forest {A cutoff b ρ root σ} {newRoot : Idx} (h : Projection A cutoff b ρ)
    (ha : Input A σ root) (hb : Sound b (σ ∘ ρ)) (hr : ρ newRoot.val = root.val) : Forest b newRoot := by
  refine ⟨hb.wf, hb.real.seek, ?_, ?_, ?_, ?_⟩
  · intro i j z hi hj
    obtain ⟨h1, e1⟩ := h.original hi
    obtain ⟨h2, e2⟩ := h.original hj
    exact h.inj i j h1 h2 (ha.forest.uniq _ _ _ e1 e2)
  · intro i B hn d k z hd hk ht
    obtain ⟨x, hx, hdx⟩ := h.edges i d z ⟨_, hn, _, rfl, hd⟩
    obtain ⟨y, hy, hdy⟩ := h.edges i k z ⟨_, hn, _, rfl, hk⟩
    have eq : x = y := UScalar.eq_of_val_eq (((hdx.retained ht).2.1).symm.trans (hdy.retained ht).2.1)
    subst y; exact (ha.unique hx hy).2
  · intro i he
    have hx := (h.original he).2
    rw [hr] at hx; exact ha.forest.free _ hx
  · intro i s hn
    obtain ⟨_, he, hh⟩ := h.headers _ _ hn
    cases hh; exact ha.forest.noE _ _ he

theorem Projection.cached {A cutoff b ρ} (h : Projection A cutoff b ρ) (hb : SeekOK b) : CachedChildren b := by
  intro i d c hc ht
  obtain ⟨x, _, hh⟩ := h.edges i d c hc
  obtain ⟨_, ho, n, r, ep, hn, hs, -⟩ := hh.retained ht
  obtain ⟨_, hn', B, rfl, hd⟩ := hc
  obtain ⟨m, hm⟩ := ((hb _ _ hn').2.2.2 B rfl).2 _ (List.mem_of_getElem? hd) ht
  obtain ⟨_, hx, hhead⟩ := h.headers _ _ hm
  rw [ho, hn] at hx; cases hx
  exact ⟨m, r, ep, hm, hhead.stateEq.trans hs⟩

theorem Projection.sweep {A cutoff b ρ d ws f} (h : Projection A cutoff b ρ) (hs : sweep.Relocated b d ws f) :
    Projection A cutoff d ρ := by
  have old : ∀ i, Live d i → Live b i := by
    rintro i ⟨_, hi⟩
    obtain ⟨_, hx, _⟩ := hs.back hi
    exact ⟨_, hx⟩
  refine ⟨?_, fun i j hi hj => h.inj _ _ (old i hi) (old j hj), ?_⟩
  · intro i n hn
    obtain ⟨m, hm, hr⟩ := hs.back hn
    obtain ⟨v, hv, hh⟩ := h.headers _ _ hm
    refine ⟨v, hv, ?_⟩
    have ht := hh.transfer (b := b) (d := d) (η := ρ)
      (fun j B hj => ⟨(hs.supports (fun _ => .empty)).branch j B hj, rfl⟩)
    cases hr with
    | other => exact ht
    | branch hst hmask hmasks hpass =>
      cases ht with
      | plain _ hnb => exact absurd rfl (hnb _)
      | branch st mask masks len => exact .branch (hst.trans st) (hmask.trans mask) (hmasks.trans masks) (hpass.len.trans len)
  · rintro i k z ⟨_, hn, D, rfl, hz⟩
    obtain ⟨_, hm, hr⟩ := hs.back hn
    obtain ⟨B, rfl, _, hp⟩ := hr.branch_inv
    obtain ⟨c, hc, hrec⟩ := hp.back hz
    obtain ⟨_, hx, hd⟩ := h.edges i k c ⟨_, hm, B, rfl, hc⟩
    exact ⟨_, hx, hd.rewrite hrec⟩


namespace Finished
variable {A : Arena} {cutoff : Epoch} {b : Arena} {ρ : Origin} {m : Marks} {κ : Owners} {i d : Nat}
  {x z : Child} (h : Finished A cutoff b ρ m κ i d x z)
include h

theorem decision : Decision A cutoff ρ x z := by
  cases h with
  | hidden ht _ => exact .hidden ht ht
  | pruned hs hn hst he ht _ _ _ => exact .pruned hs hn hst he ht
  | copied hs hn hst he ht _ ho => exact .kept hs hn hst he ht ho

theorem owner (ht : Table A b m κ) (he : RefAt A i d x) (htag : TAG ≤ z.val) :
    κ (z.val - TAG) = (i, d) := by
  cases h with
  | hidden hx _ => exact ht.owners _ _ _ he hx
  | pruned _ _ _ _ _ _ _ ho => exact ho
  | copied _ _ _ _ hl => exact absurd hl (Nat.not_lt.mpr htag)

theorem target {σ t} (hr : Realizes A σ) (ht : Table A b m κ) (hx : Target A σ x t) :
    Target b (σ ∘ ρ) z t := by
  cases h with
  | hidden htag hmark =>
    rw [Target, ite_eq_left htag] at hx ⊢
    obtain ⟨r, he, href⟩ := hx
    exact ⟨r, ht.legacy _ _ he, href⟩
  | pruned hlt hn hs _ htag hv _ _ =>
    rw [Target, ite_eq_right (Nat.not_le.mpr hlt)] at hx
    rw [Target, ite_eq_left htag]
    obtain ⟨-, rfl, hne⟩ := hx
    exact ⟨_, hv, hne, ref_of_cachedRef hne ((hr _ _ hn).2 _ _ hs)⟩
  | copied hlt _ _ _ htag hl ho =>
    rw [Target, ite_eq_right (Nat.not_le.mpr hlt)] at hx
    rw [Target, ite_eq_right (Nat.not_le.mpr htag), Function.comp_apply, ho]
    exact ⟨hl, hx.2⟩

end Finished

namespace Copying
variable {A : Arena} {σ : Image} {root newRoot : Idx} {cutoff : Epoch} {a b : Arena} {ρ : Origin}
  {m : Marks} {κ : Owners} (h : Copying A σ root cutoff newRoot a b ρ m κ [])
include h

theorem projection : Projection A cutoff b ρ := by
  refine ⟨h.layout.headers, h.layout.origins.inj, ?_⟩
  intro i k z hz
  obtain ⟨_, hx, hd⟩ := h.rows.complete hz (by simp [Todo])
  exact ⟨_, hx, hd.decision⟩

theorem owner {i d c} (hc : RefAt b i d c) (htag : TAG ≤ c.val) : κ (c.val - TAG) = (ρ i, d) := by
  obtain ⟨_, hx, hd⟩ := h.rows.complete hc (by simp [Todo])
  exact hd.owner h.table hx htag

theorem own : PrivateRefs b := by
  intro i j d k c ht hi hj
  have he := (h.owner hi ht).symm.trans (h.owner hj ht)
  obtain ⟨hi', hd⟩ := Prod.mk.inj he
  exact ⟨h.layout.origins.inj i j (RefAt_live hi) (RefAt_live hj) hi', hd⟩

theorem real (hr : Realizes A σ) : Realizes b (σ ∘ ρ) := by
  intro i n hn
  obtain ⟨old, hA, head⟩ := h.layout.headers _ _ hn
  obtain ⟨hi, hf⟩ := hr _ _ hA
  refine ⟨?_, fun r ep hs => hf _ _ (head.stateEq ▸ hs)⟩
  change NodeImage b (σ ∘ ρ) n (σ (ρ i))
  generalize σ (ρ i) = t at hi ⊢
  cases head with
  | plain he hnb =>
    cases hi with
    | empty => exact .empty _
    | leaf _ _ _ hsmall => exact .leaf _ _ _ hsmall
    | blinded _ _ _ hk href => exact .blinded _ _ _ hk href
    | ext => contradiction
    | branch => exact absurd rfl (hnb _)
  | ext ho hb =>
    cases hi with
    | ext _ _ _ hk _ =>
      rw [← ho]
      exact .ext _ _ _ hk hb
  | @branch B D _ hmask _ hlen =>
    cases hi with
    | branch slots =>
      refine .branch (slots.map (by rw [maskOf, hmask]; rfl) hlen ?_)
      intro k c t hc htar
      have hlt := (List.getElem?_eq_some_iff.mp hc).1
      rw [← hlen] at hlt
      have hz := List.getElem?_eq_getElem hlt
      obtain ⟨x, hx, he⟩ := h.rows.complete (i := i) (k := k)
        ⟨_, hn, D, rfl, hz⟩ (by simp [Todo])
      have hcx := RefAt_unique hx (show RefAt A (ρ i) k c from ⟨_, hA, B, rfl, hc⟩)
      subst x
      exact ⟨_, hz, he.target hr h.table htar⟩

theorem input (ha : Input A σ root) : Input b (σ ∘ ρ) newRoot := by
  have hb : Sound b (σ ∘ ρ) := ⟨h.layout.wf, h.real ha.sound.real, h.own⟩
  exact ⟨hb, h.projection.forest ha hb h.rootEq, h.projection.cached hb.real.seek⟩

end Copying

/-- Result of the copy and sweep. The index map is injective on retained
nodes, and each physical child was treated according to its cached epoch. -/
structure Copied (A : Arena) (σ : Image) (root : Idx) (cutoff : Epoch)
    (d : Arena) (newRoot : Idx) (ρ : Origin) : Prop where
  input : Input d (σ ∘ ρ) newRoot
  live : Live d newRoot.val
  rootEq : ρ newRoot.val = root.val
  dense : Dense d
  projection : Projection A cutoff d ρ
  bound : d.nodes.val.length ≤ occupied A
  space : d.blinded.val.length ≤ A.blinded.val.length + occupied A

theorem finish_copy {A σ root cutoff newRoot a b ρ m κ} (ha : Input A σ root)
    (h : Copying A σ root cutoff newRoot a b ρ m κ []) :
    arena.node_arena.NodeArena.sweep_blinded b m ⦃ d => Copied A σ root cutoff d newRoot ρ ⦄ := by
  have tracked := tracked_at_end h.rows
  apply spec_mono (sweep.sweep_blinded_spec b h.layout.wf m h.table.size h.table.covers tracked)
  rintro d ⟨f, hs⟩
  have before := h.input ha
  have hd := hs.sound before.sound tracked
  have hproj := h.projection.sweep hs
  have keep : ∀ i, Live b i → Live d i := by
    rintro i ⟨_, hn⟩
    obtain ⟨_, hm, -⟩ := hs.get hn
    exact ⟨_, hm⟩
  exact ⟨⟨hd, hs.forest before.forest hd.real, hproj.cached hd.real.seek⟩,
    keep _ h.live, h.rootEq, h.layout.dense.change hs.nodes.len keep, hproj,
    by rw [hs.nodes.len]; have := h.layout.bound; omega, by have := hs.size; have := h.layout.room; omega⟩

end pruning
end reth_trie_sparse.spec
