import RethTrieSparse.Spec.DelLeaf

/-! # Batches of leaf updates: the loop and the final drain -/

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

/-- One key of update_leaves: apply_leaf_update keeps LInv and applies the update to the trie,
including deletion, compression and misses. -/
theorem apply_leaf_update_spec (S : arena.ArenaSparseSubtrie) {base L : Nat} {P0 : List (Fin 16)} {t : ATrie}
    (hI : LInv S.arena S.root base L P0 S.buffers.cursor t) (idx : Usize)
    (key : alloy_primitives.bits.fixed.FixedBytes 32#usize) (fp : nybbles.nibbles.Nibbles)
    (hfp0 : fp.nibbles.take base = P0) (hL : fp.nibbles.length = L) (hbL : base ≤ L)
    (upd : traits.LeafUpdate) (hupd : UpdateMode S upd)
    (hcap : S.arena.nodes.val.length + 3 ≤ TAG) :
    arena.ArenaSparseSubtrie.apply_leaf_update S idx key fp upd ⦃ S' =>
      S'.path = S.path ∧ S'.required_proofs = S.required_proofs ∧
      S'.buffers.updates = S.buffers.updates ∧
      (CacheInv S.arena S.buffers.cursor.stack.val → ValueFits upd → CacheInv S'.arena S'.buffers.cursor.stack.val) ∧
      S'.arena.nodes.val.length ≤ S.arena.nodes.val.length + 3 ∧
      ∃ t', LInv S'.arena S'.root base L P0 S'.buffers.cursor t' ∧ UpdOf upd (fp.nibbles.drop base) t t' ⦄ := by
  unfold arena.ArenaSparseSubtrie.apply_leaf_update
  apply spec_bind (seek_linv hI fp hfp0 (by omega))
  rintro ⟨res, ac, na⟩ ⟨hI1, hpath, hlen, hseek, e, hl, hout⟩
  simp only at hI1 hpath hlen hl hout ⊢
  have hres := hI1.result (by rw [hpath]; exact hL) hl (by rw [hpath]; exact hout)
  have hcap' : na.nodes.val.length + 3 ≤ TAG := by omega
  simp only [uncurry_apply_pair]
  cases res with
  | Blinded => exact absurd rfl hres.1
  | RevealedSubtrie => exact absurd rfl hres.2.1
  | _ =>
    simp only [bind_ok, Bool.false_eq_true, ↓reduceIte]
    rw [split_needs_proof_false na ac _ upd e hl hres.2.2, bind_ok]
    simp only [Bool.false_eq_true, ↓reduceIte]
    cases upd with
    | Touched =>
      rw [spec_ok]
      refine ⟨rfl, rfl, rfl, fun h _ => hseek h, ?_, t, hI1, rfl⟩
      show na.nodes.val.length ≤ S.arena.nodes.val.length + 3
      omega
    | Changed v =>
      by_cases hv : v.val = []
      · have hbuf := hupd v rfl hv
        have hremove := remove_leaf_spec hI1 (by rw [hpath]; exact hL) hl
          (by rw [hpath]; exact hout : SeekOut na ac.path.nibbles _ e) key (by omega)
        rw [hpath] at hremove
        simp only [alloc.vec.Vec.is_empty, alloc.vec.Vec.length, hv, List.length_nil, decide_true,
          bind_ok, ite_true, hbuf]
        apply spec_bind hremove
        rintro ⟨⟨result, deltas⟩, b, ac', root', u⟩ ⟨hresult, hu, hdel⟩
        simp only at hresult hu hdel
        subst u
        obtain ⟨hlen', hcache, t', hi, hd⟩ := hdel
        rw [hpath] at hd
        rcases hresult with rfl | rfl <;>
          simp only [uncurry_apply_pair, lift, bind_ok, spec_ok, UpdOf, hv, ite_true] <;>
          exact ⟨rfl, rfl, rfl, fun h _ => hcache (hseek h),
            by show b.nodes.val.length ≤ S.arena.nodes.val.length + 3; omega, t', hi, hd⟩
      have hd : (alloc.vec.Vec.deref v).val = v.val := by simp [alloc.vec.Vec.deref, alloc.vec.Vec.val]
      have hv0 : ¬ (v.val.length = 0) := fun h => hv (List.length_eq_zero_iff.mp h)
      simp only [alloc.vec.Vec.is_empty, alloc.vec.Vec.length, hv0, decide_false, bind_ok, Bool.false_eq_true,
        ↓reduceIte]
      apply spec_bind (upsert_linv hI1 fp hpath hL _ e hl hout hcap' (alloc.vec.Vec.deref v) (hd ▸ hv))
      rintro ⟨⟨r0, deltas⟩, na1, ac1, i⟩ ⟨hcache, t', hI', hu, hlen'⟩
      simp only at hI' hlen'
      rw [hd] at hu
      simp only [uncurry_apply_pair, lift, bind_ok, spec_ok]
      refine ⟨rfl, rfl, rfl, fun h hvf => hcache (hseek h) (by rw [hd]; exact hvf v rfl), ?_, t', hI', by simpa [UpdOf, hv] using hu⟩
      show na1.nodes.val.length ≤ S.arena.nodes.val.length + 3
      omega

/-! ## The loop over the sorted updates -/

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

theorem update_leaves_loop_spec (S : arena.ArenaSparseSubtrie) (us : Slice UEntry) (i0 : Usize) {base L : Nat}
    {P0 : List (Fin 16)} {t0 ti : ATrie} (hbL : base ≤ L) (hok : ∀ x ∈ us.val, UpdOK base L P0 x)
    (hmode : ∀ x ∈ us.val, UpdateMode S x.2.2) (hi0 : i0.val ≤ us.val.length)
    (hI : LInv S.arena S.root base L P0 S.buffers.cursor ti) (hU : UpdsOf base (us.val.take i0.val) t0 ti)
    (hcap : S.arena.nodes.val.length + 3 * (us.val.length - i0.val) ≤ TAG) :
    arena.ArenaSparseSubtrie.update_leaves_loop S us i0 ⦃ S' =>
      S'.path = S.path ∧ S'.required_proofs = S.required_proofs ∧
      S'.buffers.updates = S.buffers.updates ∧
      (CacheInv S.arena S.buffers.cursor.stack.val → (∀ x ∈ us.val, ValueFits x.2.2) →
        CacheInv S'.arena S'.buffers.cursor.stack.val) ∧
      S'.arena.nodes.val.length ≤ S.arena.nodes.val.length + 3 * (us.val.length - i0.val) ∧
      ∃ t', LInv S'.arena S'.root base L P0 S'.buffers.cursor t' ∧ UpdsOf base us.val t0 t' ⦄ := by
  unfold arena.ArenaSparseSubtrie.update_leaves_loop
  apply loop.spec_decr_nat (fun x => us.val.length - x.2.val)
    (fun x => i0.val ≤ x.2.val ∧ x.2.val ≤ us.val.length ∧ x.1.path = S.path ∧
      x.1.required_proofs = S.required_proofs ∧ x.1.buffers.updates = S.buffers.updates ∧
      (CacheInv S.arena S.buffers.cursor.stack.val → (∀ y ∈ us.val, ValueFits y.2.2) →
        CacheInv x.1.arena x.1.buffers.cursor.stack.val) ∧
      x.1.arena.nodes.val.length + 3 * (us.val.length - x.2.val) ≤ S.arena.nodes.val.length + 3 * (us.val.length - i0.val) ∧
      ∃ t, LInv x.1.arena x.1.root base L P0 x.1.buffers.cursor t ∧ UpdsOf base (us.val.take x.2.val) t0 t)
  · rintro ⟨T, i⟩ ⟨hle, hi, hp, hr, hbuf, hcache, hlen, t, hT, hUt⟩
    simp only at hle hi hp hr hbuf hcache hlen hT hUt
    unfold arena.ArenaSparseSubtrie.update_leaves_loop.body
    dsimp only
    by_cases hlt : i.val < us.val.length
    · rw [ite_eq_left (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt)]
      rw [slice_index_ok us i hlt, bind_ok]
      have hmem := List.getElem_mem hlt
      generalize hx : us.val[i.val] = x at hmem
      obtain ⟨key, fp, upd⟩ := x
      obtain ⟨h0, hL⟩ := hok _ hmem
      have hv : UpdateMode T upd := fun v he hv => hbuf.trans (hmode _ hmem v he hv)
      apply spec_bind (apply_leaf_update_spec T hT i key fp h0 hL hbL upd hv (by omega))
      rintro T' ⟨hp', hr', hbuf', hcache', hlen', t', hT', hU'⟩
      obtain ⟨y, hy, hyv⟩ := usize_add_one i (by have := us.property; have := usize_max_lt_size; omega)
      rw [hy, bind_ok, spec_ok]
      dsimp only
      rw [hyv]
      refine ⟨⟨by omega, by omega, hp'.trans hp, hr'.trans hr, hbuf'.trans hbuf,
        fun h hvs => hcache' (hcache h hvs) (hvs _ hmem), by omega, t', hT', ?_⟩, by omega⟩
      rw [List.take_add_one, List.getElem?_eq_getElem hlt, hx]
      exact UpdsOf.snoc hUt hU'
    · rw [ite_eq_right (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), spec_ok]
      have he : i.val = us.val.length := by omega
      rw [he, List.take_length] at hUt
      exact ⟨hp, hr, hbuf, hcache, by omega, t, hT, hUt⟩
  · exact ⟨le_refl _, hi0, rfl, rfl, rfl, fun h _ => h, le_refl _, ti, hI, hU⟩

/-! ## Draining the cursor -/

theorem drain_loop_spec (a : Arena) (hwf : Wf a) (hok : SeekOK a) (root : arena.node_arena.Index) (base : Nat)
    (c : Cursor) (hinv : SInv a root base c.path.nibbles c.stack.val) (hnp : c.needs_pop = false) :
    arena.cursor.ArenaCursor.drain_loop c a ⦃ r =>
      SInv r.2.2.2 root base c.path.nibbles r.1.val ∧ r.2.1 = c.path ∧ Wf r.2.2.2 ∧ SeekOK r.2.2.2 ∧
        SameShape a r.2.2.2 ∧ r.1.val.length = 1 ∧ StackMoves a c.stack.val r.2.2.2 r.1.val ⦄ := by
  unfold arena.cursor.ArenaCursor.drain_loop
  apply loop.spec_decr_nat (fun x => x.1.stack.val.length)
    (fun x => SInv x.2 root base c.path.nibbles x.1.stack.val ∧ x.1.path = c.path ∧ x.1.needs_pop = false ∧
      Wf x.2 ∧ SeekOK x.2 ∧ SameShape a x.2 ∧ StackMoves a c.stack.val x.2 x.1.stack.val)
  · rintro ⟨c', a'⟩ ⟨hi, hp, hn0, hw, hk, hs, moves⟩
    simp only at hi hp hn0 hw hk hs moves
    unfold arena.cursor.ArenaCursor.drain_loop.body
    dsimp only
    obtain ⟨e, hl⟩ := hi.last
    obtain ⟨es, hes⟩ : ∃ es, c'.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
    by_cases hlen : 1 < c'.stack.val.length
    · rw [ite_eq_left (by rw [GT.gt, UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using hlen)]
      have hne : es ≠ [] := by intro h; rw [hes, h] at hlen; simp at hlen
      obtain ⟨n, hn⟩ := hi.occ e (List.mem_of_getLast? hl)
      obtain ⟨-, hns, -, -⟩ := hk _ _ hn
      have hpar : ∀ p, es.getLast? = some p → ∃ pn j B, nodesView a' p.index.val = some pn ∧
          branchIdxOf pn p.index = some j ∧ nodesView a' j.val = some (.Branch B) := by
        intro p hp'
        have hc : SChain a' c.path.nibbles (es ++ [e]) := hes ▸ hi.chain
        obtain ⟨nod, j, B, x, hnod, hj, hB, -⟩ := hc.last_link hp'
        exact ⟨nod, j, B, hnod, hj, hB⟩
      obtain ⟨c'', a'', hpop, hst, hpath, hnp', hw', hs', clean, mark⟩ := cursor_pop_spec c' a' hw es e n hes hn hns hpar
      simp only [hpop, bind_ok]
      show spec (ok (ControlFlow.cont (c'', a''))) _
      rw [spec_ok]
      refine ⟨⟨?_, by rw [hpath, hp], hnp', hw', hk.sameShape hs', hs.trans hs', ?_⟩, ?_⟩
      · rw [hst]; exact ((hes ▸ hi : SInv a' root base c.path.nibbles (es ++ [e])).pop hne).sameShape hs'
      · rw [hst]
        exact StackMoves.of_pop (hes ▸ moves) hn (hes ▸ hi.chain : SChain a' c.path.nibbles (es ++ [e])) hne hs' clean mark
      · rw [hst, hes]; simp
    · rw [ite_eq_right (by rw [GT.gt, UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using hlen), spec_ok]
      refine ⟨hi, hp, hw, hk, hs, ?_, moves⟩
      obtain ⟨e0, rest, h0, -, -⟩ := hi.bottom
      rw [h0] at hlen ⊢; simp only [List.length_cons] at hlen ⊢; omega
  · exact ⟨hinv, rfl, hnp, hwf, hok, SameShape.refl a, .start⟩

theorem drain_spec (a : Arena) (hwf : Wf a) (hok : SeekOK a) (root : arena.node_arena.Index) (base : Nat)
    (c : Cursor) (hinv : SInv a root base c.path.nibbles c.stack.val) :
    arena.cursor.ArenaCursor.drain c a ⦃ r =>
      SInv r.2 root base c.path.nibbles r.1.stack.val ∧ r.1.path = c.path ∧ Wf r.2 ∧ SeekOK r.2 ∧
        SameShape a r.2 ∧ r.1.stack.val.length = 1 ∧ StackMoves a c.stack.val r.2 r.1.stack.val ⦄ := by
  unfold arena.cursor.ArenaCursor.drain
  apply spec_bind (drain_loop_spec a hwf hok root base { c with needs_pop := false } hinv rfl)
  rintro ⟨v, n, b, a1⟩ ⟨hi, hp, hw, hk, hs, h1, moves⟩
  simp only [uncurry_apply_pair, spec_ok]
  exact ⟨hi, hp, hw, hk, hs, h1, moves⟩

/-! ## update_leaves -/

/-- The arena part of LInv, which holds before and after update_leaves. -/
structure AInv (a : Arena) (root : arena.node_arena.Index) (base L : Nat) (t : ATrie) : Prop where
  wf : Wf a
  seekok : SeekOK a
  uniq : UniqParent a
  nodup : ChildNodup a
  free : ∀ p, ¬ ChildOf a p root.val
  emp : ∀ w s, nodesView a w = some (.EmptyRoot s) → w = root.val
  den : ∃ f, subtreeAt f a root = some t
  canon : t = .empty ∨ Canonical t
  keys : KeysLen t (L - base)

theorem LInv.ainv {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} (h : LInv a root base L P0 c t) : AInv a root base L t :=
  ⟨h.wf, h.seekok, h.uniq, h.nodup, h.free, h.emp, h.den, h.canon, h.keys⟩

theorem AInv.sameShape {a a' : Arena} {root : arena.node_arena.Index} {base L : Nat} {t : ATrie}
    (h : AInv a root base L t) (hs : SameShape a a') (hw : Wf a') : AInv a' root base L t := by
  obtain ⟨f, ht⟩ := h.den
  refine ⟨hw, h.seekok.sameShape hs, hs.uniqParent h.uniq, hs.childNodup h.nodup, fun p hp => h.free p (hs.childOf hp),
    fun w s hw' => ?_, ⟨f, by rw [hs.subtreeAt_eq]; exact ht⟩, h.canon, h.keys⟩
  obtain ⟨s', h'⟩ := hs.empty hw'
  exact h.emp w s' h'

theorem AInv.root_occ {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {t : ATrie}
    (h : AInv a root base L t) : ∃ n, nodesView a root.val = some n := by
  obtain ⟨f, ht⟩ := h.den
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  cases hn : nodesView a root.val with
  | none => unfold subtreeAt at ht; rw [hn] at ht; simp at ht
  | some n => exact ⟨n, rfl⟩

/-- update_leaves on a subtrie at path P0 whose root denotes t (empty or canonical, keys of
L - |P0| nibbles): for updates with L-nibble paths below P0, including deletions with collection
disabled, it keeps the arena invariant, leaves the path and the proof requests alone, grows the
arena by at most 3 nodes per update and the root then denotes the trie with every update applied
in order. -/
theorem update_leaves_spec (S : arena.ArenaSparseSubtrie) {L : Nat} {t : ATrie}
    (hA : AInv S.arena S.root S.path.nibbles.length L t) (hbL : S.path.nibbles.length ≤ L) (us : Slice UEntry)
    (hok : ∀ x ∈ us.val, UpdOK S.path.nibbles.length L S.path.nibbles x)
    (hmode : ∀ x ∈ us.val, UpdateMode S x.2.2)
    (hcap : S.arena.nodes.val.length + 3 * us.val.length ≤ TAG) :
    arena.ArenaSparseSubtrie.update_leaves S us ⦃ S' =>
      S'.path = S.path ∧ S'.required_proofs = S.required_proofs ∧
      S'.buffers.updates = S.buffers.updates ∧
      (SmallLeaves S.arena → CacheOK S.arena → (∀ x ∈ us.val, ValueFits x.2.2) →
        SmallLeaves S'.arena ∧ CacheOK S'.arena) ∧
      S'.arena.nodes.val.length ≤ S.arena.nodes.val.length + 3 * us.val.length ∧
      ∃ t', AInv S'.arena S'.root S.path.nibbles.length L t' ∧ UpdsOf S.path.nibbles.length us.val t t' ⦄ := by
  unfold arena.ArenaSparseSubtrie.update_leaves
  simp only [core.slice.Slice.is_empty, bind_ok]
  split
  · rename_i hemp
    have hnil : us.val = [] := by simpa [Slice.length] using hemp
    rw [spec_ok]
    exact ⟨rfl, rfl, rfl, fun hs hc _ => ⟨hs, hc⟩, by omega, t, hA, by rw [hnil]; rfl⟩
  · obtain ⟨c', e, hrs, hst, hei, hplen, -, hcp, -⟩ := cursor_reset_spec S.buffers.cursor S.arena S.root S.path
    rw [hrs, bind_ok]
    have hsinv : SInv S.arena S.root S.path.nibbles.length c'.path.nibbles c'.stack.val := by
      refine ⟨by rw [hst]; trivial, ⟨e, [], hst, hei, hplen⟩, by rw [hcp], fun x hx => ?_⟩
      rw [hst] at hx; simp only [List.mem_singleton] at hx; subst hx; rw [hei]; exact hA.root_occ
    have hI : LInv S.arena S.root S.path.nibbles.length L S.path.nibbles c' t :=
      ⟨hA.wf, hA.seekok, hA.uniq, hA.nodup, hA.free, hA.emp, hsinv, by rw [hcp]; simp, hA.den, hA.canon, hA.keys⟩
    apply spec_bind (update_leaves_loop_spec (arena.ArenaSparseSubtrie.mk S.arena S.root S.path
      { S.buffers with cursor := c' } S.required_proofs S.num_leaves S.num_dirty_leaves) us 0#usize (t0 := t) hbL hok
      hmode (by simp) hI (by simp [UpdsOf]) (by simpa using hcap))
    rintro S2 ⟨hp, hr, hbuf, hcache, hlen, t', hI', hU⟩
    apply spec_bind (drain_spec S2.arena hI'.wf hI'.seekok S2.root _ S2.buffers.cursor hI'.sinv)
    rintro ⟨ac1, na⟩ ⟨hstack, -, hw, -, hs, hl, moves⟩
    simp only [uncurry_apply_pair, spec_ok]
    simp only at hp hr hbuf hcache hlen hw hs hstack hl moves
    refine ⟨hp, hr, hbuf, ?_, by show na.nodes.val.length ≤ _; rw [hs.length]; simpa using hlen, t', hI'.ainv.sameShape hs hw, hU⟩
    intro hsmall hvalid hfit
    have hci := (moves.cache hI'.uniq (hcache ⟨hsmall, hvalid.pending _⟩ hfit)).2
    exact ⟨hci.1, hci.2.finish hstack hl (hI'.ainv.sameShape hs hw).free⟩

end reth_trie_sparse.spec
