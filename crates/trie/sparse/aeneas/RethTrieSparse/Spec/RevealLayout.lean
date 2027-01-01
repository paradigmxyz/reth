import RethTrieSparse.Spec.SparseFrame

/-! # Revelation preserves ownership and the pruning precondition -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

/-- Pruning inspects the epochs of children in branch slots. The physical branch
under an extension is not a separate pruning decision. -/
def CachedChildren (A : Arena) : Prop :=
  ∀ i d c, RefAt A i d c → c.val < TAG →
    ∃ n r ep, nodesView A c.val = some n ∧ stateOf n = some (.Cached r ep)

end pruning

open pruning (CachedChildren)

/-- Both assumptions are optional for reading the root. Keeping them when
present allows a subsequent update or another prune with no new hypotheses. -/
structure Retains (a b : Arena) : Prop where
  live : ∀ i, nodesView a i ≠ none → nodesView b i ≠ none
  forest : ∀ root : Idx, nodesView a root.val ≠ none → Forest a root → Forest b root
  cached : CachedChildren a → CachedChildren b

theorem Retains.refl (a) : Retains a a := ⟨fun _ => id, fun _ _ => id, id⟩

theorem Retains.trans {a b c} (h : Retains a b) (h' : Retains b c) : Retains a c :=
  ⟨fun i => h'.live i ∘ h.live i, fun r ho => h'.forest r (h.live _ ho) ∘ h.forest r ho,
    h'.cached ∘ h.cached⟩

theorem Retains.table {a b : Arena} (hw : Wf b) (hk : SeekOK b)
    (hv : nodesView b = nodesView a) : Retains a b := by
  refine ⟨by rw [hv]; simp, ?_, ?_⟩
  · intro r _ h
    refine ⟨hw, hk, ?_, ?_, ?_, ?_⟩
    · unfold UniqParent ChildOf; rw [hv]; exact h.uniq
    · unfold ChildNodup; rw [hv]; exact h.nodup
    · unfold ChildOf; rw [hv]; exact h.free
    · rw [hv]; exact h.noE
  · unfold CachedChildren RefAt; rw [hv]; exact id

theorem StackMoves.retains {a b st st'} (h : StackMoves a st b st') : Retains a b := by
  induction h with
  | start => exact .refl _
  | descend _ _ ih => exact ih
  | @pop b b' es e m _ hm shape clean mark ih =>
    refine ih.trans ⟨?_, ?_, ?_⟩
    · intro i hi
      obtain ⟨n, hn⟩ := Option.ne_none_iff_exists'.mp hi
      obtain ⟨m, hm, -⟩ := shape.symm.nodesView_some hn
      rw [hm]; simp
    · intro r _ hb
      refine ⟨shape.wf hb.wf, hb.seek.sameShape shape, shape.uniqParent hb.uniq,
        shape.childNodup hb.nodup, fun p he => hb.free p (shape.childOf he), ?_⟩
      intro i s hn
      obtain ⟨s', h0⟩ := shape.empty hn
      exact hb.noE _ _ h0
    · intro hc
      cases hd : isDirtyB m with
      | false => rw [clean hd]; exact hc
      | true =>
        obtain ⟨_, _, j, B, -, -, -, hB, he, -⟩ := mark hd
        rcases he with ⟨_, _, _, he, -⟩ | ⟨C, y, hy, hmem, ht, hyi⟩
        · rw [hB] at he; cases he
        · obtain ⟨d, hg⟩ := List.mem_iff_getElem?.mp hmem
          obtain ⟨n, r, ep, hn, hs⟩ := hc _ _ _ ⟨_, hy, C, rfl, hg⟩ ht
          rw [hyi, hm] at hn; cases hn
          simp [isDirtyB, hs] at hd

/-- A new link goes only to a slot absent on entry and still without an
incoming edge. This excludes aliasing even if two subtrees have equal hashes. -/
def Unlinked (a b : Arena) (z : Nat) : Prop :=
  nodesView a z = none ∧ ∀ p, ¬ ChildOf b p z

theorem child_other {a b : Arena} {i n p z} (hv : nodesView b = Function.update (nodesView a) i (some n))
    (hp : p ≠ i) (he : ChildOf b p z) : ChildOf a p z := by
  unfold ChildOf at *
  rw [hv, Function.update_of_ne hp] at he
  exact he

theorem Retains.write {a b c σ i m} (h : Retains a b) (hc : Sound c σ)
    (hv : nodesView c = Function.update (nodesView b) i (some m))
    (hne : ∀ s, m ≠ .EmptyRoot s)
    (hst : ∀ n, nodesView b i = some n → stateOf m = stateOf n)
    (he : ∀ z, ChildOf c i z → ChildOf b i z ∨ Unlinked a b z)
    (hn : ChildNodup b → ∀ B, m = .Branch B → IdxNodup (childrenOf B))
    (hchildren : CachedChildren b → ∀ d y, Uses m d y → y.val < TAG →
      ∃ n r ep, nodesView b y.val = some n ∧ stateOf n = some (.Cached r ep)) :
    Retains a c := by
  have route : ∀ p z, ChildOf c p z → ChildOf b p z ∨ (p = i ∧ Unlinked a b z) := by
    intro p z hz
    by_cases hp : p = i
    · subst p; exact (he z hz).imp_right (fun h0 => ⟨rfl, h0⟩)
    exact .inl (child_other hv hp hz)
  refine ⟨?_, ?_, ?_⟩
  · intro j hj
    rw [hv]
    by_cases hi : j = i
    · simp [hi]
    rw [Function.update_of_ne hi]; exact h.live j hj
  · intro root ho ha
    have hb := h.forest root ho ha
    refine ⟨hc.wf, hc.real.seek, ?_, ?_, ?_, ?_⟩
    · intro p q z hp hq
      rcases route p z hp with hp' | ⟨rfl, _, hf⟩ <;> rcases route q z hq with hq' | ⟨rfl, _, hg⟩
      · exact hb.uniq _ _ _ hp' hq'
      · exact absurd hp' (hg _)
      · exact absurd hq' (hf _)
      · rfl
    · intro j B hB
      rw [hv] at hB
      by_cases hi : j = i
      · rw [hi, Function.update_self] at hB
        exact hn hb.nodup B (Option.some.inj hB)
      rw [Function.update_of_ne hi] at hB; exact hb.nodup _ _ hB
    · intro p hp
      rcases route p _ hp with ho' | ⟨_, hm, -⟩
      · exact hb.free _ ho'
      · exact ho hm
    · intro j s hs
      rw [hv] at hs
      by_cases hi : j = i
      · rw [hi, Function.update_self] at hs; exact hne _ (Option.some.inj hs)
      rw [Function.update_of_ne hi] at hs; exact hb.noE _ _ hs
  · rintro ha p d y ⟨n, hp, hd⟩ ht
    have hb := h.cached ha
    have before : ∃ n r ep, nodesView b y.val = some n ∧ stateOf n = some (.Cached r ep) := by
      rw [hv] at hp
      by_cases heq : p = i
      · rw [heq, Function.update_self] at hp; cases hp
        exact hchildren hb _ _ hd ht
      rw [Function.update_of_ne heq] at hp; exact hb _ _ _ ⟨_, hp, hd⟩ ht
    rw [hv]
    by_cases hi : y.val = i
    · rw [hi] at before ⊢
      obtain ⟨n, r, ep, ho, hs⟩ := before
      exact ⟨_, _, _, Function.update_self _ _ _, (hst n ho).trans hs⟩
    rw [Function.update_of_ne hi]; exact before

/-- Before installation a freshly decoded branch has only hidden slots. If
the node being installed is an extension with a branch partner, that partner
is a fresh occupied slot whose incoming link is still to be installed. -/
structure Loose (a b : Arena) (n : Node) : Prop where
  retains : Retains a b
  nonempty : ∀ s, n ≠ .EmptyRoot s
  hidden : ∀ d y, Uses n d y → TAG ≤ y.val
  partner : ∀ k j s, n = .Extension k (.Revealed j) s →
    Unlinked a b j.val ∧ nodesView b j.val ≠ none

theorem Loose.erase_eq {a b n m} (h : Loose a b n) (he : erase m = erase n) : Loose a b m := by
  refine ⟨h.retains, ?_, fun d y hy => h.hidden _ _ (hy.erase_eq he.symm), ?_⟩
  · rintro s rfl
    cases n <;> simp [erase] at he
    exact h.nonempty _ rfl
  · rintro k j s rfl
    obtain ⟨s', hn⟩ := erase_ext_inv he
    exact h.partner _ _ _ hn

theorem Loose.place {a b c σ n z} (h : Loose a b n) (hk : SeekOK b) (hc : Sound c σ)
    (hz : nodesView b z = none) (hv : nodesView c = Function.update (nodesView b) z (some n)) :
    Retains a c ∧ Unlinked a c z := by
  have hp : ∀ y, ChildOf c z y → Unlinked a b y ∧ nodesView b y ≠ none := by
    intro y he
    rcases he with ⟨k, j, s, he, rfl⟩ | ⟨B, j, he, hm, hl, rfl⟩
    · rw [hv, Function.update_self] at he
      exact h.partner _ _ _ (Option.some.inj he)
    · rw [hv, Function.update_self] at he
      obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
      exact absurd hl (Nat.not_lt_of_ge (h.hidden _ _ ⟨_, Option.some.inj he, hd⟩))
  refine ⟨h.retains.write hc hv h.nonempty (by simp [hz])
    (fun y he => .inr (hp _ he).1) ?_ ?_, ?_, ?_⟩
  · intro _ B he i j x hi _ hl
    exact absurd hl (Nat.not_lt_of_ge (h.hidden _ _ ⟨_, he, hi⟩))
  · intro _ d x hu hl; exact absurd hl (Nat.not_lt_of_ge (h.hidden _ _ hu))
  · by_contra he; exact h.retains.live _ he hz
  · intro p he
    by_cases hne : p = z
    · subst p; exact (hp _ he).2 hz
    exact child_occ hk (child_other hv hne he) hz

theorem Retains.branch {a b c σ i B} {z : Idx} {cs : ChildVec} {d}
    (h : Retains a b) (hc : Sound c σ) (hB : nodesView b i = some (.Branch B))
    (hv : nodesView c = Function.update (nodesView b) i (some (.Branch { B with children := cs })))
    (hset : cs.items.val = (childrenOf B).set d z)
    (hz : Unlinked a b z.val) (hlt : z.val < TAG)
    (hstate : ∃ n r ep, nodesView b z.val = some n ∧ stateOf n = some (.Cached r ep)) :
    Retains a c := by
  have hnew : z ∉ childrenOf B := fun hm => hz.2 i (.inr ⟨_, _, hB, hm, hlt, rfl⟩)
  refine h.write hc hv (by simp) (by intro n hn; rw [hB] at hn; cases hn; rfl) ?_ ?_ ?_
  · intro y he
    rcases he with ⟨_, _, _, hp, -⟩ | ⟨C, j, hp, hm, ht, rfl⟩
    · rw [hv, Function.update_self] at hp; cases hp
    rw [hv, Function.update_self] at hp; cases hp
    change j ∈ cs.items.val at hm; rw [hset] at hm
    rcases List.mem_or_eq_of_mem_set hm with hm | rfl
    · exact .inl (.inr ⟨_, _, hB, hm, ht, rfl⟩)
    · exact .inr hz
  · intro hdup C he; cases he
    change IdxNodup cs.items.val
    rw [hset]; exact idxNodup_set (hdup _ _ hB) hnew _
  · rintro hcache k y ⟨_, he, hy⟩ ht
    cases he
    change cs.items.val[k]? = some y at hy
    rw [hset] at hy
    rcases List.mem_or_eq_of_mem_set (List.mem_of_getElem? hy) with hm | rfl
    · obtain ⟨k', hk⟩ := List.mem_iff_getElem?.mp hm
      exact hcache _ _ _ ⟨_, hB, _, rfl, hk⟩ ht
    · exact hstate

theorem Retains.ext {a b c σ i k r s} {z : Idx} (h : Retains a b) (hc : Sound c σ)
    (hn : nodesView b i = some (.Extension k (.Blinded r) s))
    (hv : nodesView c = Function.update (nodesView b) i (some (.Extension k (.Revealed z) s)))
    (hz : Unlinked a b z.val) : Retains a c := by
  refine h.write hc hv (by simp) (by intro n he; rw [hn] at he; cases he; rfl) ?_
    (by simp) (by simp [Uses])
  rintro y (⟨_, _, _, hp, rfl⟩ | ⟨_, _, hp, -⟩) <;> rw [hv, Function.update_self] at hp <;> cases hp
  exact .inr hz

theorem insert_view {a n i b} (hw : Wf a) (hn : isFree n = false) (hcap : a.nodes.val.length < TAG)
    (he : arena.node_arena.NodeArena.insert a n = ok (i, b)) :
    nodesView b = Function.update (nodesView a) i.val (some n) := by
  obtain ⟨_, _, hi, -, -, -, hv, -⟩ := insert_spec a n hw hn (.inr hcap)
  rw [he] at hi; simp only [ok.injEq, Prod.mk.injEq] at hi
  obtain ⟨rfl, rfl⟩ := hi; exact hv

end reth_trie_sparse.spec
