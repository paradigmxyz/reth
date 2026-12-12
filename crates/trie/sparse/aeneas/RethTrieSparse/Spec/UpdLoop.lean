import RethTrieSparse.Spec.UpdTickets

/-! # Batches of leaf updates: the loop and the final drain -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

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
  apply spec_mono (apply_leaf_update_view S hI idx key fp hfp0 hL hbL upd hupd hcap (by simp))
  rintro T ⟨hp, hb, hc, hl, -, (⟨hr, hs⟩ | ⟨-, _, hw, -⟩)⟩
  · exact ⟨hp, hr, hb, hc, hl, hs⟩
  · exact absurd hw hI.not_waiting

theorem update_leaves_loop_view (S : arena.ArenaSparseSubtrie) (us : Slice UEntry) (i0 : Usize) {base L : Nat}
    {P0 : List (Fin 16)} {t0 ti : ATrie} {sparse : Bool} (hbL : base ≤ L) (hok : ∀ x ∈ us.val, UpdOK base L P0 x)
    (hmode : ∀ x ∈ us.val, UpdateMode S x.2.2) (hi0 : i0.val ≤ us.val.length)
    (hI : LInv S.arena S.root base L P0 S.buffers.cursor ti sparse) (hU : UpdsOf base (us.val.take i0.val) t0 ti)
    (hcap : S.arena.nodes.val.length + 3 * (us.val.length - i0.val) ≤ TAG)
    (hroom : sparse = true → S.required_proofs.val.length + (us.val.length - i0.val) ≤ U32.max) :
    arena.ArenaSparseSubtrie.update_leaves_loop S us i0 ⦃ S' =>
      S'.path = S.path ∧
      S'.buffers.updates = S.buffers.updates ∧
      (CacheInv S.arena S.buffers.cursor.stack.val → (∀ x ∈ us.val, ValueFits x.2.2) →
        CacheInv S'.arena S'.buffers.cursor.stack.val) ∧
      S'.arena.nodes.val.length ≤ S.arena.nodes.val.length + 3 * (us.val.length - i0.val) ∧
      Protects S.arena S.root S'.arena S'.root ∧
      ∃ rs t', S'.required_proofs.val = S.required_proofs.val ++ rs ∧ Requests S.arena S.root P0 us.val rs ∧
        LInv S'.arena S'.root base L P0 S'.buffers.cursor t' sparse ∧ UpdsOf base (accepted us.val rs) t0 t' ⦄ := by
  unfold arena.ArenaSparseSubtrie.update_leaves_loop
  apply loop.spec_decr_nat (fun x => us.val.length - x.2.val)
    (fun x => i0.val ≤ x.2.val ∧ x.2.val ≤ us.val.length ∧ x.1.path = S.path ∧
      x.1.buffers.updates = S.buffers.updates ∧
      (CacheInv S.arena S.buffers.cursor.stack.val → (∀ y ∈ us.val, ValueFits y.2.2) →
        CacheInv x.1.arena x.1.buffers.cursor.stack.val) ∧
      x.1.arena.nodes.val.length + 3 * (us.val.length - x.2.val) ≤ S.arena.nodes.val.length + 3 * (us.val.length - i0.val) ∧
      Protects S.arena S.root x.1.arena x.1.root ∧
      ∃ rs t, x.1.required_proofs.val = S.required_proofs.val ++ rs ∧ rs.length ≤ x.2.val - i0.val ∧
        Requests S.arena S.root P0 (us.val.take x.2.val) rs ∧
        LInv x.1.arena x.1.root base L P0 x.1.buffers.cursor t sparse ∧
        UpdsOf base (accepted (us.val.take x.2.val) rs) t0 t)
  · rintro ⟨T, i⟩ ⟨hle, hi, hp, hbuf, hcache, hlen, hkeep, rs, t, hr, hbound, hreq, hT, hUt⟩
    simp only at hle hi hp hr hbuf hcache hlen hkeep hbound hreq hT hUt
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
      have room : sparse = true → T.required_proofs.val.length < U32.max := by
        intro hsp; have := hroom hsp; rw [hr, List.length_append]; omega
      apply spec_bind (apply_leaf_update_view T hT i key fp h0 hL hbL upd hv (by omega) room)
      rintro T' ⟨hp', hbuf', hcache', hlen', hkeep', hresult⟩
      obtain ⟨y, hy, hyv⟩ := usize_add_one i (by have := us.property; have := usize_max_lt_size; omega)
      rw [hy, bind_ok, spec_ok]
      dsimp only
      rw [hyv]
      refine ⟨⟨by omega, by omega, hp'.trans hp, hbuf'.trans hbuf,
        fun h hvs => hcache' (hcache h hvs) (hvs _ hmem), by omega, hkeep.trans hkeep', ?_⟩, by omega⟩
      rw [List.take_add_one, List.getElem?_eq_getElem hlt, hx, Option.toList_some]
      rcases hresult with ⟨hr', t', hi', hu'⟩ | ⟨hi', req, hw, hr'⟩
      · obtain ⟨hreq', he⟩ := hreq.commit (key, fp, upd)
        exact ⟨rs, t', by rw [hr', hr], by omega, hreq', hi', by rw [he]; exact UpdsOf.snoc hUt hu'⟩
      · obtain ⟨hreq', he⟩ := hreq.defer (x := (key, fp, upd)) (j := i)
          (by rw [List.length_take]; omega) (hw.before hkeep)
        refine ⟨rs ++ [(i, req)], t, by rw [hr', hr, List.append_assoc], ?_, hreq', hi', by rw [he]; exact hUt⟩
        simp only [List.length_append, List.length_singleton]; omega
    · rw [ite_eq_right (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), spec_ok]
      have he : i.val = us.val.length := by omega
      rw [he, List.take_length] at hUt hreq
      exact ⟨hp, hbuf, hcache, by omega, hkeep, rs, t, hr, hreq, hT, hUt⟩
  · exact ⟨le_refl _, hi0, rfl, rfl, fun h _ => h, le_refl _, .refl _ _, [], ti, by simp,
      Nat.zero_le _, .nil .., hI, by rwa [accepted_all]⟩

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
  apply spec_mono (update_leaves_loop_view S us i0 hbL hok hmode hi0 hI hU hcap (by simp))
  rintro T ⟨hp, hb, hc, hl, -, rs, t, hr, hreq, hi, hu⟩
  have hn := hreq.none (fun _ _ _ => hI.not_waiting)
  subst rs
  rw [accepted_all] at hu
  exact ⟨hp, alloc.vec.Vec.ext _ _ (by simpa using hr), hb, hc, hl, t, hi, hu⟩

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
structure AInv (a : Arena) (root : arena.node_arena.Index) (base L : Nat) (t : ATrie) (sparse : Bool := false) : Prop where
  wf : Wf a
  seekok : SeekOK a
  uniq : UniqParent a
  nodup : ChildNodup a
  free : ∀ p, ¬ ChildOf a p root.val
  emp : ∀ w s, nodesView a w = some (.EmptyRoot s) → w = root.val
  den : Presented sparse a root t
  canon : t = .empty ∨ Canonical t
  keys : KeysLen t (L - base)

theorem LInv.ainv {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} {sparse : Bool} (h : LInv a root base L P0 c t sparse) : AInv a root base L t sparse :=
  ⟨h.wf, h.seekok, h.uniq, h.nodup, h.free, h.emp, h.den, h.canon, h.keys⟩

theorem AInv.sameShape {a a' : Arena} {root : arena.node_arena.Index} {base L : Nat} {t : ATrie} {sparse : Bool}
    (h : AInv a root base L t sparse) (hs : SameShape a a') (hw : Wf a') : AInv a' root base L t sparse := by
  refine ⟨hw, h.seekok.sameShape hs, hs.uniqParent h.uniq, hs.childNodup h.nodup, fun p hp => h.free p (hs.childOf hp),
    fun w s hw' => ?_, h.den.sameShape hs, h.canon, h.keys⟩
  obtain ⟨s', h'⟩ := hs.empty hw'
  exact h.emp w s' h'

theorem AInv.root_occ {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {t : ATrie} {sparse : Bool}
    (h : AInv a root base L t sparse) : ∃ n, nodesView a root.val = some n := by
  obtain ⟨_, _, ht, -⟩ := h.den.unpack
  exact subtreeAt_occ ht

/-- A batch on a sparse view. Read the deferred indices from the actual suffix
of the request queue. The new bindings are exactly those of the accepted
subsequence; no new hidden edges appeared and the drain restored the cache. -/
theorem update_leaves_view (S : arena.ArenaSparseSubtrie) {L : Nat} {t : ATrie} {sparse : Bool}
    (hA : AInv S.arena S.root S.path.nibbles.length L t sparse) (hbL : S.path.nibbles.length ≤ L) (us : Slice UEntry)
    (hok : ∀ x ∈ us.val, UpdOK S.path.nibbles.length L S.path.nibbles x)
    (hmode : ∀ x ∈ us.val, UpdateMode S x.2.2)
    (hcap : S.arena.nodes.val.length + 3 * us.val.length ≤ TAG)
    (hroom : sparse = true → S.required_proofs.val.length + us.val.length ≤ U32.max) :
    arena.ArenaSparseSubtrie.update_leaves S us ⦃ S' =>
      S'.path = S.path ∧
      S'.buffers.updates = S.buffers.updates ∧
      (SmallLeaves S.arena → CacheOK S.arena → (∀ x ∈ us.val, ValueFits x.2.2) →
        SmallLeaves S'.arena ∧ CacheOK S'.arena) ∧
      S'.arena.nodes.val.length ≤ S.arena.nodes.val.length + 3 * us.val.length ∧
      Protects S.arena S.root S'.arena S'.root ∧
      ∃ rs t', S'.required_proofs.val = S.required_proofs.val ++ rs ∧
        Requests S.arena S.root S.path.nibbles us.val rs ∧ AInv S'.arena S'.root S.path.nibbles.length L t' sparse ∧
        UpdsOf S.path.nibbles.length (accepted us.val rs) t t' ⦄ := by
  unfold arena.ArenaSparseSubtrie.update_leaves
  simp only [core.slice.Slice.is_empty, bind_ok]
  split
  · rename_i hemp
    have hnil : us.val = [] := by simpa [Slice.length] using hemp
    rw [spec_ok]
    exact ⟨rfl, rfl, fun hs hc _ => ⟨hs, hc⟩, by omega, .refl _ _, [], t, by simp,
      .nil .., hA, by rw [accepted_all, hnil]; rfl⟩
  · obtain ⟨c', e, hrs, hst, hei, hplen, -, hcp, -⟩ := cursor_reset_spec S.buffers.cursor S.arena S.root S.path
    rw [hrs, bind_ok]
    have hsinv : SInv S.arena S.root S.path.nibbles.length c'.path.nibbles c'.stack.val := by
      refine ⟨by rw [hst]; trivial, ⟨e, [], hst, hei, hplen⟩, by rw [hcp], fun x hx => ?_⟩
      rw [hst] at hx; simp only [List.mem_singleton] at hx; subst hx; rw [hei]; exact hA.root_occ
    have hI : LInv S.arena S.root S.path.nibbles.length L S.path.nibbles c' t sparse :=
      ⟨hA.wf, hA.seekok, hA.uniq, hA.nodup, hA.free, hA.emp, hsinv, by rw [hcp]; simp, hA.den, hA.canon, hA.keys⟩
    apply spec_bind (update_leaves_loop_view (arena.ArenaSparseSubtrie.mk S.arena S.root S.path
      { S.buffers with cursor := c' } S.required_proofs S.num_leaves S.num_dirty_leaves) us 0#usize (t0 := t) hbL hok
      hmode (by simp) hI (by simp [UpdsOf]) (by simpa using hcap) (by simpa using hroom))
    rintro S2 ⟨hp, hbuf, hcache, hlen, hkeep, rs, t', hr, hreq, hI', hU⟩
    apply spec_bind (drain_spec S2.arena hI'.wf hI'.seekok S2.root _ S2.buffers.cursor hI'.sinv)
    rintro ⟨ac1, na⟩ ⟨hstack, -, hw, -, hs, hl, moves⟩
    simp only [uncurry_apply_pair, spec_ok]
    simp only at hp hr hbuf hcache hlen hkeep hreq hw hs hstack hl moves
    refine ⟨hp, hbuf, ?_, by show na.nodes.val.length ≤ _; rw [hs.length]; simpa using hlen,
      hkeep.trans (hs.protects _), rs, t', hr, hreq, hI'.ainv.sameShape hs hw, hU⟩
    intro hsmall hvalid hfit
    have hci := (moves.cache hI'.uniq (hcache ⟨hsmall, hvalid.pending _⟩ hfit)).2
    exact ⟨hci.1, hci.2.finish hstack hl (hI'.ainv.sameShape hs hw).free⟩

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
  apply spec_mono (update_leaves_view S hA hbL us hok hmode hcap (by simp))
  rintro T ⟨hp, hb, hc, hl, -, rs, t', hr, hreq, hi, hu⟩
  have hn : rs = [] := by
    apply hreq.none
    rintro P key req ⟨v, ⟨_, hv⟩, hw⟩
    obtain ⟨_, ht⟩ := hA.den
    rw [subtreeAt_det hv ht] at hw
    exact hw.not_full hA.canon
  subst rs
  rw [accepted_all] at hu
  exact ⟨hp, alloc.vec.Vec.ext _ _ (by simpa using hr), hb, hc, hl, t', hi, hu⟩

end reth_trie_sparse.spec
