import RethTrieSparse.Spec.UpdGuard

/-! # One sparse update: commit the change or defer the operation -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

/-- The trie after one update: Touched is a no-op. An empty Changed value deletes the key. -/
def UpdOf : traits.LeafUpdate → List (Fin 16) → ATrie → ATrie → Prop
  | .Touched, _, t, t' => t' = t
  | .Changed v, k, t, t' => if v.val = [] then abstract.Del t t' k else Upd t t' k (model.toBytes v.val)

/-- A Changed value fits the encoder's RLP length bound. -/
def ValueFits (upd : traits.LeafUpdate) : Prop := ∀ v, upd = .Changed v → v.val.length < 2 ^ 30

/-- The collapse proof does not model writes to the trie-update maps. A batch without
deletions does not need this restriction. -/
def UpdateMode (S : arena.ArenaSparseSubtrie) (upd : traits.LeafUpdate) : Prop :=
  ∀ v, upd = .Changed v → v.val = [] → S.buffers.updates = none

/-! ## Entries and their list semantics -/

/-- An update entry of update_leaves: the hashed key, its full path and the update. -/
abbrev UEntry := alloy_primitives.bits.fixed.FixedBytes 32#usize × nybbles.nibbles.Nibbles × traits.LeafUpdate

/-- The trie after applying a list of updates in order, the paths taken relative to base. -/
def UpdsOf (base : Nat) : List UEntry → ATrie → ATrie → Prop
  | [], t, t' => t' = t
  | x :: us, t, t' => ∃ tm, UpdOf x.2.2 (x.2.1.nibbles.drop base) t tm ∧ UpdsOf base us tm t'

theorem UpdsOf.snoc {base : Nat} : ∀ {l : List UEntry} {x : UEntry} {t tm t' : ATrie},
    UpdsOf base l t tm → UpdOf x.2.2 (x.2.1.nibbles.drop base) tm t' → UpdsOf base (l ++ [x]) t t'
  | [], _, _, _, t', h1, h2 => by
    simp only [UpdsOf] at h1; subst h1; exact ⟨t', h2, rfl⟩
  | _ :: _, _, _, _, _, ⟨tm', h1, h2⟩, h3 => ⟨tm', h1, UpdsOf.snoc h2 h3⟩

/-- What update_leaves needs of each update: a full path of L nibbles below the subtrie's base
path P0. -/
def UpdOK (base L : Nat) (P0 : List (Fin 16)) (x : UEntry) : Prop :=
  x.2.1.nibbles.take base = P0 ∧ x.2.1.nibbles.length = L

theorem usize_add_one (x : Usize) (h : x.val + 1 < UScalar.size .Usize) :
    ∃ y, (lift (Usize.wrapping_add x 1#usize) : Result Usize) = ok y ∧ y.val = x.val + 1 :=
  ⟨_, rfl, by
    rw [Usize.wrapping_add_val_eq]
    have h1 : (1#usize : Usize).val = 1 := by simp
    rw [h1]; exact Nat.mod_eq_of_lt h⟩

theorem slice_index_ok {T : Type} (s : Slice T) (i : Usize) (h : i.val < s.val.length) :
    Slice.index_usize s i = ok s.val[i.val] := by
  simp [Slice.index_usize, List.getElem?_eq_getElem h]

abbrev Ticket := Usize × arena.ArenaRequiredProof

/-- The cursor can move and mark parents dirty even on a deferred operation.
A deferral never changes the bindings, and appends exactly one indexed request. -/
theorem apply_leaf_update_view (S : arena.ArenaSparseSubtrie) {base L : Nat} {P0 : Path} {t sparse}
    (hI : LInv S.arena S.root base L P0 S.buffers.cursor t sparse) (idx : Usize)
    (key : LeafKey) (fp : nybbles.nibbles.Nibbles)
    (hfp0 : fp.nibbles.take base = P0) (hL : fp.nibbles.length = L) (hbL : base ≤ L)
    (upd : traits.LeafUpdate) (hupd : UpdateMode S upd)
    (hcap : S.arena.nodes.val.length + 3 ≤ TAG)
    (hroom : sparse = true → S.required_proofs.val.length < U32.max) :
    arena.ArenaSparseSubtrie.apply_leaf_update S idx key fp upd ⦃ S' =>
      S'.path = S.path ∧ S'.buffers.updates = S.buffers.updates ∧
      (CacheInv S.arena S.buffers.cursor.stack.val → ValueFits upd → CacheInv S'.arena S'.buffers.cursor.stack.val) ∧
      S'.arena.nodes.val.length ≤ S.arena.nodes.val.length + 3 ∧ Protects S.arena S.root S'.arena S'.root ∧
      ((S'.required_proofs = S.required_proofs ∧ ∃ t',
        LInv S'.arena S'.root base L P0 S'.buffers.cursor t' sparse ∧ UpdOf upd (fp.nibbles.drop base) t t') ∨
       (LInv S'.arena S'.root base L P0 S'.buffers.cursor t sparse ∧
        ∃ req, Waiting S.arena S.root P0 fp.nibbles key req ∧
          S'.required_proofs.val = S.required_proofs.val ++ [(idx, req)])) ⦄ := by
  unfold arena.ArenaSparseSubtrie.apply_leaf_update
  apply spec_bind (seek_linv hI fp hfp0 (by omega))
  rintro ⟨res, ac, na⟩ ⟨hi, hpath, hlen, hs, hseek, e, hl, hout⟩
  simp only at hi hpath hlen hs hl hout ⊢
  have hcap' : na.nodes.val.length + 3 ≤ TAG := by omega
  have hs' := hs.protects S.root
  have hout' : SeekOut na ac.path.nibbles res e := by rw [hpath]; exact hout
  have hpush : ∀ req, Waiting na S.root P0 ac.path.nibbles key req →
      ∃ v, S.required_proofs.push (idx, req) = ok v ∧
        Waiting S.arena S.root P0 fp.nibbles key req ∧ v.val = S.required_proofs.val ++ [(idx, req)] := by
    intro req hw
    rw [hpath] at hw
    have hw' := hw.before hs'
    have hsp : sparse = true := by
      cases sparse
      · exact absurd hw' hI.not_waiting
      · rfl
    obtain ⟨v, hp, hv⟩ := push_ex _ (idx, req) (hroom hsp)
    exact ⟨v, hp, hw', hv⟩
  have hsize : na.nodes.val.length ≤ S.arena.nodes.val.length + 3 := by omega
  simp only [uncurry_apply_pair]
  by_cases hblind : res = .Blinded
  · subst res
    obtain ⟨parent, hpar, hw⟩ := blinded_request hi hl hout' key
    obtain ⟨v, hp, hw', hv⟩ := hpush _ hw
    simp only [bind_ok, ite_true, Bool.false_eq_true, ite_false, hpar, hp, spec_ok]
    exact ⟨rfl, rfl, fun h _ => hseek h, hsize, hs', .inr ⟨hi, _, hw', hv⟩⟩
  rcases split_request hi (by rw [hpath]; exact hL) hl hout' key upd with
    ⟨hgate, hsplit⟩ | ⟨rfl, hgate, path, target, parent, hp, htarget, hpar, hw⟩
  case inr =>
    obtain ⟨_, hv, hw', he⟩ := hpush _ hw
    simp only [bind_ok, Bool.false_eq_true, ite_false, hgate, ite_true, hp, htarget, hpar, hv, spec_ok]
    exact ⟨rfl, rfl, fun h _ => hseek h, hsize, hs', .inr ⟨hi, _, hw', he⟩⟩
  apply spec_bind (Pₘ := fun b : Bool => b = false)
  · cases res <;> first | contradiction | exact (spec_ok _).mpr rfl
  rintro _ rfl
  simp only [Bool.false_eq_true, ite_false, hgate, bind_ok]
  cases upd with
  | Touched =>
    rw [spec_ok]
    exact ⟨rfl, rfl, fun h _ => hseek h, hsize, hs', .inl ⟨rfl, _, hi, rfl⟩⟩
  | Changed v =>
    by_cases hv : v.val = []
    · have hbuf := hupd v rfl hv
      have hremove := remove_leaf_view hi (by rw [hpath]; exact hL) hl hout' hblind key (by omega)
      rw [hpath] at hremove
      simp only [alloc.vec.Vec.is_empty, alloc.vec.Vec.length, hv, List.length_nil, decide_true,
        bind_ok, ite_true, hbuf]
      apply spec_bind hremove
      rintro ⟨⟨result, deltas⟩, b, ac', root', u⟩ (⟨hresult, hu, hdel⟩ | ⟨target, parent, hresult, hu, hw⟩)
      · simp only at hresult hu hdel
        subst u
        obtain ⟨hlen', hcache, hkeep, t', hi', hd⟩ := hdel
        rw [hpath] at hd
        have hb : b.nodes.val.length ≤ S.arena.nodes.val.length + 3 := by omega
        rcases hresult with rfl | rfl <;>
          simp only [uncurry_apply_pair, lift, bind_ok, spec_ok, UpdOf, hv, ite_true] <;>
          exact ⟨rfl, rfl, fun h _ => hcache (hseek h), hb, hs'.trans hkeep, .inl ⟨rfl, _, hi', hd⟩⟩
      · simp only [Prod.mk.injEq] at hu
        obtain ⟨rfl, rfl, rfl, rfl⟩ := hu
        simp only at hresult
        subst result
        obtain ⟨_, hp, hw', he⟩ := hpush _ hw
        simp only [uncurry_apply_pair, lift, bind_ok, hp, spec_ok]
        exact ⟨rfl, rfl, fun h _ => hseek h, hsize, hs', .inr ⟨hi, _, hw', he⟩⟩
    have hd : (alloc.vec.Vec.deref v).val = v.val := by simp [alloc.vec.Vec.deref, alloc.vec.Vec.val]
    have hv0 : ¬ (v.val.length = 0) := fun h => hv (List.length_eq_zero_iff.mp h)
    simp only [alloc.vec.Vec.is_empty, alloc.vec.Vec.length, hv0, decide_false, bind_ok, Bool.false_eq_true,
      ↓reduceIte]
    apply spec_bind (upsert_view hi fp hpath hL _ e hl hout hcap' (alloc.vec.Vec.deref v)
      (hd ▸ hv) hblind (hsplit v rfl hv))
    rintro ⟨⟨r0, deltas⟩, na1, ac1, i⟩ ⟨hcache, t', hi', hu, hlen', hkeep⟩
    simp only at hi' hlen'
    rw [hd] at hu
    simp only [uncurry_apply_pair, lift, bind_ok, spec_ok]
    refine ⟨rfl, rfl, fun h hvf => hcache (hseek h) (by rw [hd]; exact hvf v rfl), ?_, hs'.trans hkeep,
      .inl ⟨rfl, _, hi', by simpa [UpdOf, hv] using hu⟩⟩
    show na1.nodes.val.length ≤ S.arena.nodes.val.length + 3
    omega

end reth_trie_sparse.spec
