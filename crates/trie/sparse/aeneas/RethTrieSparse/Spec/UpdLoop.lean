import RethTrieSparse.Spec.UpdStep

/-! # Leaf updates on the arena: one key at a time

The invariant LInv the cursor and arena keep between the keys of update_leaves, and the step
for one key (apply_leaf_update). -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

/-- Every entry above the bottom of a seek chain is some node's child. -/
theorem SChain.childOf_tail {a : Arena} {P : List (Fin 16)} :
    ∀ {e : Entry} {l : List Entry}, SChain a P (e :: l) → ∀ y ∈ l, ∃ p, ChildOf a p y.index.val
  | _, [], _, y, hy => by cases hy
  | _, z :: l, h, y, hy => by
    rcases List.mem_cons.mp hy with rfl | hy
    · obtain ⟨-, j, -, -, -, -, hc, -⟩ := h.1.childOf
      exact ⟨j.val, hc⟩
    · exact SChain.childOf_tail h.2 y hy

theorem SInv.single_of_empty {a : Arena} {root : arena.node_arena.Index} {base : Nat} {P : List (Fin 16)}
    {st : List Entry} (h : SInv a root base P st) {s : State} (hr : nodesView a root.val = some (.EmptyRoot s)) :
    ∃ e0, st = [e0] ∧ e0.index = root ∧ e0.path_len.val = base := by
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := h.bottom
  cases rest with
  | nil => exact ⟨e0, h0, h0i, h0p⟩
  | cons z l =>
    have hc := h.chain; rw [h0] at hc
    obtain ⟨nod, j, B, x, hn, hj, -⟩ := hc.1
    rw [h0i, hr] at hn; cases hn; simp [branchIdxOf] at hj

theorem root_empty_of {a : Arena} (hok : SeekOK a) {f : Nat} {root : arena.node_arena.Index}
    (ht : subtreeAt f a root = some .empty) : ∃ s, nodesView a root.val = some (.EmptyRoot s) := by
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  cases hn : nodesView a root.val with
  | none => unfold subtreeAt at ht; rw [hn] at ht; simp at ht
  | some nod =>
    by_cases he : ∃ s, nod = .EmptyRoot s
    · obtain ⟨s, rfl⟩ := he; exact ⟨s, rfl⟩
    · exact absurd rfl (subtreeAt_ne_empty hn (fun st h => he ⟨st, h⟩) ((hok _ _ hn).2.1) ht)

theorem canon_not_extBlinded {a : Arena} {g : Nat} {i : arena.node_arena.Index} {te : ATrie}
    (ht : subtreeAt g a i = some te) (hc : Canonical te) :
    ∀ k r s, nodesView a i.val ≠ some (.Extension k (.Blinded r) s) := by
  intro k r s hn
  obtain ⟨G, rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht; rw [hn] at ht
  simp only [Option.some.injEq] at ht; subst ht
  cases hc with
  | ext _ hb _ => simp [blindedTree, abstract.ATrie.isBranch] at hb

theorem seekOut_blinded_canon {a : Arena} {P : List (Fin 16)} {e : Entry} (hout : SeekOut a P .Blinded e)
    {g : Nat} {te : ATrie} (ht : subtreeAt g a e.index = some te) (hc : Canonical te) : False := by
  obtain ⟨nod, hn, -, -, hk⟩ := hout
  rcases hk with ⟨k, r, s, rfl⟩ | ⟨j, B, x, c, hj, hB, hx, htb, hch, hT⟩
  · exact canon_not_extBlinded ht hc k r s hn
  · obtain ⟨F, rfl⟩ := subtreeAt_pos ht
    obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht hn hj
    rw [hB] at hB0; cases hB0
    obtain ⟨c', hc', hslot⟩ := slot_of_dense hts (rank_lt_of_testBit x.isLt htb)
    rw [hch] at hc'; cases hc'
    rw [setBits_getElem_rank x.isLt htb] at hslot
    simp only [hT, ↓reduceIte] at hslot
    obtain ⟨hl16, -⟩ := slotsTree_get hts
    have hx16 : x.val < ts.length := by have := x.isLt; omega
    rw [List.getElem?_eq_getElem hx16] at hslot
    obtain ⟨r, -, hr⟩ := Option.map_eq_some_iff.mp hslot.symm
    have hne : ts[x.val] ≠ .empty := by rw [← hr]; simp [blindedTree]
    have := canonical_slots ht hn hj hB hts hc _ (List.getElem_mem hx16) hne
    rw [← hr] at this; cases this

theorem has_blinded_false {a : Arena} {i : arena.node_arena.Index} {nod : Node} (hn : nodesView a i.val = some nod)
    (hs : ∀ s, nod ≠ .Subtrie s) (hb : ∀ k r s, nod ≠ .Extension k (.Blinded r) s) :
    arena.has_blinded_branch a i = ok false := by
  unfold arena.has_blinded_branch
  rw [index_spec a i nod hn, bind_ok]
  cases nod with
  | Subtrie s => exact absurd rfl (hs s)
  | Extension k ch s =>
    cases ch with
    | Blinded r => exact absurd rfl (hb k r s)
    | Revealed j => rfl
  | _ => rfl

theorem split_needs_proof_false (a : Arena) (c : Cursor) (res : arena.cursor.SeekResult) (upd : traits.LeafUpdate)
    (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hd : res = .Diverged → ∃ nod, nodesView a e.index.val = some nod ∧ (∀ s, nod ≠ .Subtrie s) ∧
      ∀ k r s, nod ≠ .Extension k (.Blinded r) s) :
    arena.split_needs_proof a c res upd = ok false := by
  unfold arena.split_needs_proof
  cases res with
  | Diverged =>
    obtain ⟨nod, hn, hs, hb⟩ := hd rfl
    cases upd with
    | Touched => simp
    | Changed v =>
      simp only [bind_ok, ↓reduceIte, alloc.vec.Vec.is_empty]
      split
      · simp
      · simp [cursor_head_spec c e hl, core.option.Option.expect, has_blinded_false hn hs hb]
  | _ => simp

theorem commonPrefix_ge : ∀ (l l' : List (Fin 16)) (n : Nat), n ≤ l.length → n ≤ l'.length → l.take n = l'.take n →
    n ≤ model.commonPrefix l l'
  | _, _, 0, _, _, _ => Nat.zero_le _
  | [], _, n + 1, h, _, _ => by simp at h
  | _ :: _, [], n + 1, _, h, _ => by simp at h
  | x :: xs, y :: ys, n + 1, h1, h2, h3 => by
    simp only [List.take_succ_cons, List.cons.injEq] at h3
    obtain ⟨rfl, h3⟩ := h3
    have := commonPrefix_ge xs ys n (by simp at h1; omega) (by simp at h2; omega) h3
    simp [model.commonPrefix]; omega

/-- What holds between two keys of update_leaves: the arena keeps the shapes seek and the upserts
rely on, only the root may be an EmptyRoot and no node points at the root, the cursor is a seek
chain towards its path, whose first base nibbles are P0, and the root denotes the empty trie or a
canonical one whose keys have L - base nibbles. -/
structure LInv (a : Arena) (root : arena.node_arena.Index) (base L : Nat) (P0 : List (Fin 16)) (c : Cursor)
    (t : ATrie) : Prop where
  wf : Wf a
  seekok : SeekOK a
  uniq : UniqParent a
  nodup : ChildNodup a
  free : ∀ p, ¬ ChildOf a p root.val
  emp : ∀ w s, nodesView a w = some (.EmptyRoot s) → w = root.val
  sinv : SInv a root base c.path.nibbles c.stack.val
  pre : c.path.nibbles.take base = P0
  den : ∃ f, subtreeAt f a root = some t
  canon : t = .empty ∨ Canonical t
  keys : KeysLen t (L - base)

theorem LInv.noE {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} (hI : LInv a root base L P0 c t) (hc : Canonical t) : ∀ w s, nodesView a w ≠ some (.EmptyRoot s) := by
  intro w s hw
  have := hI.emp w s hw; subst this
  obtain ⟨f, ht⟩ := hI.den
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht; rw [hw] at ht; simp only [Option.some.injEq] at ht; subst ht
  cases hc

theorem LInv.head_empty {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    (hI : LInv a root base L P0 c .empty) {e : Entry} (hl : c.stack.val.getLast? = some e) :
    ∃ s, nodesView a e.index.val = some (.EmptyRoot s) := by
  obtain ⟨f, ht⟩ := hI.den
  obtain ⟨s, hr⟩ := root_empty_of hI.seekok ht
  obtain ⟨e0, hst, h0i, -⟩ := hI.sinv.single_of_empty hr
  rw [hst] at hl; simp only [List.getLast?_singleton, Option.some.injEq] at hl; subst hl
  exact ⟨s, h0i ▸ hr⟩

theorem LInv.head_canon {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} (hI : LInv a root base L P0 c t) (hc : Canonical t) (hL : c.path.nibbles.length = L) {e : Entry}
    (hl : c.stack.val.getLast? = some e) :
    ∃ g te, subtreeAt g a e.index = some te ∧ Canonical te := by
  obtain ⟨f, ht⟩ := hI.den
  have hne := hI.noE hc
  obtain ⟨g, te, h1, h2, -⟩ := head_depth hI.seekok hI.sinv hl (fun y _ s => hne _ s) ht hc (hL ▸ hI.keys)
  exact ⟨g, te, h1, h2⟩

/-- Seek results update_leaves never sees under LInv, and the head of a Diverged result. -/
theorem LInv.result {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} (hI : LInv a root base L P0 c t) (hL : c.path.nibbles.length = L) {res : arena.cursor.SeekResult}
    {e : Entry} (hl : c.stack.val.getLast? = some e) (hout : SeekOut a c.path.nibbles res e) :
    res ≠ .Blinded ∧ res ≠ .RevealedSubtrie ∧ (res = .Diverged → ∃ nod, nodesView a e.index.val = some nod ∧
      (∀ s, nod ≠ .Subtrie s) ∧ ∀ k r s, nod ≠ .Extension k (.Blinded r) s) := by
  refine ⟨?_, ?_, ?_⟩
  · rintro rfl
    rcases hI.canon with rfl | hc
    · obtain ⟨s, hn⟩ := hI.head_empty hl
      obtain ⟨nod, hn', -, -, hk⟩ := hout
      rw [hn] at hn'; cases hn'
      rcases hk with ⟨k, r, s', h⟩ | ⟨j, B, x, c', hj, -⟩
      · cases h
      · simp [branchIdxOf] at hj
    · obtain ⟨g, te, h1, h2⟩ := hI.head_canon hc hL hl
      exact seekOut_blinded_canon hout h1 h2
  · rintro rfl
    obtain ⟨s, hn⟩ := hout
    exact (hI.seekok _ _ hn).2.1 s rfl
  · rintro rfl
    obtain ⟨nod, hn, -⟩ := hout
    refine ⟨nod, hn, (hI.seekok _ _ hn).2.1, ?_⟩
    rcases hI.canon with rfl | hc
    · obtain ⟨s, hn'⟩ := hI.head_empty hl
      rw [hn] at hn'; cases hn'
      intro k r s h; cases h
    · obtain ⟨g, te, h1, h2⟩ := hI.head_canon hc hL hl
      intro k r s h; subst h
      exact canon_not_extBlinded h1 h2 k r s hn

theorem seek_linv {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} (hI : LInv a root base L P0 c t) (fp : nybbles.nibbles.Nibbles)
    (hfp0 : fp.nibbles.take base = P0) (hbL : base ≤ fp.nibbles.length) :
    arena.cursor.ArenaCursor.seek c a fp ⦃ r => LInv r.2.2 root base L P0 r.2.1 t ∧ r.2.1.path = fp ∧
      r.2.2.nodes.val.length = a.nodes.val.length ∧
      (CacheInv a c.stack.val → CacheInv r.2.2 r.2.1.stack.val) ∧
      ∃ e, r.2.1.stack.val.getLast? = some e ∧ SeekOut r.2.2 fp.nibbles r.1 e ⦄ := by
  have hbase : base ≤ model.commonPrefix c.path.nibbles fp.nibbles :=
    commonPrefix_ge _ _ _ hI.sinv.base_le hbL (by rw [hI.pre, hfp0])
  apply spec_mono (seek_spec a hI.wf hI.seekok root base c fp hI.sinv hbase)
  rintro ⟨res, c', a'⟩ ⟨hwf, hok, hss, hsinv, hpath, moves, e, hl, hout⟩
  simp only at hwf hok hss hsinv hpath hl hout ⊢
  obtain ⟨f, ht⟩ := hI.den
  refine ⟨⟨hwf, hok, hss.uniqParent hI.uniq, hss.childNodup hI.nodup, fun p hp => hI.free p (hss.childOf hp),
    fun w s hw => ?_, by rw [hpath]; exact hsinv, by rw [hpath]; exact hfp0,
    ⟨f, by rw [hss.subtreeAt_eq]; exact ht⟩, hI.canon, hI.keys⟩, hpath, hss.length, fun h => (moves.cache hI.uniq h).2, e, hl, hout⟩
  obtain ⟨s', h⟩ := hss.empty hw
  exact hI.emp w s' h

theorem upsert_linv {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} (hI : LInv a root base L P0 c t) (fp : nybbles.nibbles.Nibbles) (hpath : c.path = fp)
    (hL : fp.nibbles.length = L) (res : arena.cursor.SeekResult) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hout : SeekOut a fp.nibbles res e) (hcap : a.nodes.val.length + 3 ≤ TAG) (value : Slice U8)
    (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value res ⦃ r =>
      (CacheInv a c.stack.val → value.val.length < 2 ^ 30 → CacheInv r.2.1 r.2.2.1.stack.val) ∧ ∃ t',
      LInv r.2.1 r.2.2.2 base L P0 r.2.2.1 t' ∧ Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧
      r.2.1.nodes.val.length ≤ a.nodes.val.length + 3 ⦄ := by
  obtain ⟨f, ht⟩ := hI.den
  have hsinv : SInv a root base fp.nibbles c.stack.val := hpath ▸ hI.sinv
  have hpre : fp.nibbles.take base = P0 := hpath ▸ hI.pre
  have hkl : KeysLen t (fp.nibbles.length - base) := hL ▸ hI.keys
  have hku : ∀ {t'}, Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) → KeysLen t' (L - base) :=
    fun hu => keysLen_upd hI.keys hu (by simp [hL])
  have hres := hI.result (hpath ▸ hL) hl (hpath ▸ hout)
  rcases hI.canon with rfl | hcan
  · obtain ⟨s, hE⟩ := hI.head_empty hl
    obtain ⟨s0, hr⟩ := root_empty_of hI.seekok ht
    obtain ⟨e0, hst, h0i, -⟩ := hsinv.single_of_empty hr
    have hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st) := by
      rw [hst]; simp
    cases res with
    | EmptyRoot =>
      refine spec_mono (spec_and (spec_and (upsert_empty_root a hI.wf root base c fp hsinv e hl hout hnoE ht value hv)
        (upsert_empty_inv a hI.wf hI.seekok hI.uniq hI.nodup root base c fp hsinv e hl hout hnoE hI.free ht value hv))
        (upsert_empty_sinv a hI.wf root base c fp hsinv hpath e hl hout hnoE ht value hv)) ?_
      rintro ⟨res', a', c', root'⟩ ⟨⟨⟨hc', hr', hwf', hbl, hlen', ⟨v2, k, hv2, -, hview⟩, g, t', h1, h2, -⟩,
        hok', hU', hnd', hfree'⟩, hsinv', hpath', -⟩
      simp only at hc' hr' hwf' hlen' hview h1 hok' hU' hnd' hfree' hsinv' hpath' ⊢
      subst hc' hr'
      have ht' : t' = .leaf k.nibbles (model.toBytes v2.val) := by
        obtain ⟨G, rfl⟩ := subtreeAt_pos h1
        unfold subtreeAt at h1; rw [hview, Function.update_self] at h1
        simp only [Option.some.injEq] at h1; exact h1.symm
      constructor
      · intro hcache hvlen
        have hlast : c'.stack.val.getLast? = some e0 := by simp [hst]
        have hEdit : Edit a e0.index.val (nodesView a') (· = e0.index.val) := by
          rw [h0i, hview]
          exact .start (.leaf (by rw [hv2]; exact hvlen) _)
        exact hEdit.in_place hcache hsinv.chain hlast (by rw [h0i, hview]; simp) hbl
      refine ⟨t', ⟨hwf', hok', hU', hnd', hfree', fun w s hw => hI.emp w s ?_, by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, ⟨g, h1⟩, Or.inr ?_, hku h2⟩, h2, by omega⟩
      · rw [hview] at hw; exact empty_of_update (fun _ h => by cases h) hw
      · rw [ht']
        exact .leaf (by rw [toBytes_size, hv2]; exact fun h => hv (List.length_eq_zero_iff.mp h))
    | RevealedLeaf =>
      exfalso; obtain ⟨s', v, k, hn, -⟩ := hout; rw [hn] at hE; cases hE
    | Diverged =>
      exfalso; obtain ⟨nod, hn, hk⟩ := hout; rw [hn] at hE; cases hE
      rcases hk with ⟨_, _, _, h, -⟩ | ⟨_, _, _, h, -⟩ | ⟨h, -⟩ <;> simp at h
    | NoChild nib =>
      exfalso; obtain ⟨nod, j, B, x, hn, hj, -⟩ := hout; rw [hn] at hE; cases hE; simp [branchIdxOf] at hj
    | Blinded => exact absurd rfl hres.1
    | RevealedSubtrie => exact absurd rfl hres.2.1
  · have hneA := hI.noE hcan
    have hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st) :=
      fun y _ st => hneA _ st
    cases res with
    | EmptyRoot => exfalso; obtain ⟨s, hn⟩ := hout; exact hneA _ s hn
    | RevealedLeaf =>
      have hout' := hout
      obtain ⟨s, v, k, hn, -⟩ := hout'
      refine spec_mono (spec_and (spec_and (spec_and (upsert_leaf_revealed_spec a hI.wf c e hl hn root fp value)
        (upsert_revealed_root a hI.wf hI.seekok hI.uniq hI.nodup root base c fp hsinv e hl hout hnoE ht value hv))
        (upsert_revealed_inv a hI.wf hI.seekok hI.uniq hI.nodup root c fp e hl hout hI.free value))
        (upsert_revealed_sinv a hI.wf root base c fp hsinv hpath e hl hout value)) ?_
      rintro ⟨res', a', c', root'⟩ ⟨⟨⟨⟨hc', hr', -, hbl, hlen', v2, hv2, hview⟩, hwf', g, t', h1, h2, h3⟩,
        hok', hU', hnd', hfree'⟩, hsinv', hpath', -⟩
      simp only at hc' hr' hlen' hview hwf' h1 hok' hU' hnd' hfree' hsinv' hpath' ⊢
      subst hc' hr'
      constructor
      · intro hcache hvlen
        have hEdit : Edit a e.index.val (nodesView a') (· = e.index.val) := by
          rw [hview]
          exact .start (.leaf (by rw [hv2]; exact hvlen) _)
        exact hEdit.in_place hcache hsinv.chain hl (by rw [hview]; simp) hbl
      refine ⟨t', ⟨hwf', hok', hU', hnd', hfree', fun w s hw => ?_, by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, ⟨g, h1⟩, Or.inr (h3 hcan), hku h2⟩, h2, by omega⟩
      rw [hview] at hw
      exact absurd hw (noE_update (fun _ h => by cases h) hneA w s)
    | Diverged =>
      have hguard : ∀ k r s, nodesView a e.index.val ≠ some (.Extension k (.Blinded r) s) := by
        obtain ⟨nod, hn, -, hb⟩ := hres.2.2 rfl
        intro k r s h; rw [hn] at h; exact hb k r s (Option.some.inj h)
      refine spec_mono (upsert_diverged_canon a hI.wf hI.seekok hI.uniq hI.nodup root base c fp hsinv hpath e hl
        hout hnoE hguard hcap hI.free hneA ht hcan hkl value hv) ?_
      rintro ⟨res', a', c', root'⟩ ⟨⟨hwf', g, t', h1, h2, h3, h4⟩, hok', hU', hnd', hfree', hsinv', hpath', hlen', hne', hcache⟩
      simp only at hwf' h1 hok' hU' hnd' hfree' hsinv' hpath' hlen' hne' ⊢
      exact ⟨hcache, t', ⟨hwf', hok', hU', hnd', hfree', fun w s hw => absurd hw (hne' w s), by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, ⟨g, h1⟩, Or.inr h3, hL ▸ h4⟩, h2, hlen'⟩
    | NoChild nib =>
      refine spec_mono (upsert_nochild_root a hI.wf hI.seekok hI.uniq hI.nodup root base c fp hsinv hpath e hl nib
        hout hnoE (Or.inr (by omega)) hI.free ht value hv) ?_
      rintro ⟨res', a', c', root'⟩ ⟨hr', hwf', hok', hU', hnd', hfree', ⟨hsinv', hpath'⟩, hlen', hemp', hcache, g, t', h1, h2, h3⟩
      simp only at hr' hwf' hok' hU' hnd' hfree' hsinv' hpath' hlen' hemp' h1 ⊢
      subst hr'
      refine ⟨hcache, t', ⟨hwf', hok', hU', hnd', hfree', fun w s hw => ?_, by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, ⟨g, h1⟩, Or.inr (h3 hcan), hku h2⟩, h2, by omega⟩
      obtain ⟨s', h⟩ := hemp' w s hw
      exact absurd h (hneA w s')
    | Blinded => exact absurd rfl hres.1
    | RevealedSubtrie => exact absurd rfl hres.2.1

/-- The trie after one update: unchanged for Touched, the key set for Changed. -/
def UpdOf : traits.LeafUpdate → List (Fin 16) → ATrie → ATrie → Prop
  | .Touched, _, t, t' => t' = t
  | .Changed v, k, t, t' => Upd t t' k (model.toBytes v.val)

/-- A Changed value fits the encoder's RLP length bound. -/
def ValueFits (upd : traits.LeafUpdate) : Prop := ∀ v, upd = .Changed v → v.val.length < 2 ^ 30

/-- One key of update_leaves: apply_leaf_update keeps LInv and applies the update to the trie,
for a Touched update or a Changed one with a nonempty value. -/
theorem apply_leaf_update_spec (S : arena.ArenaSparseSubtrie) {base L : Nat} {P0 : List (Fin 16)} {t : ATrie}
    (hI : LInv S.arena S.root base L P0 S.buffers.cursor t) (idx : Usize)
    (key : alloy_primitives.bits.fixed.FixedBytes 32#usize) (fp : nybbles.nibbles.Nibbles)
    (hfp0 : fp.nibbles.take base = P0) (hL : fp.nibbles.length = L) (hbL : base ≤ L)
    (upd : traits.LeafUpdate) (hupd : ∀ v, upd = .Changed v → v.val ≠ [])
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
      have hv := hupd v rfl
      have hd : (alloc.vec.Vec.deref v).val = v.val := by simp [alloc.vec.Vec.deref, alloc.vec.Vec.val]
      have hv0 : ¬ (v.val.length = 0) := fun h => hv (List.length_eq_zero_iff.mp h)
      simp only [alloc.vec.Vec.is_empty, alloc.vec.Vec.length, hv0, decide_false, bind_ok, Bool.false_eq_true,
        ↓reduceIte]
      apply spec_bind (upsert_linv hI1 fp hpath hL _ e hl hout hcap' (alloc.vec.Vec.deref v) (hd ▸ hv))
      rintro ⟨⟨r0, deltas⟩, na1, ac1, i⟩ ⟨hcache, t', hI', hu, hlen'⟩
      simp only at hI' hlen'
      rw [hd] at hu
      simp only [uncurry_apply_pair, lift, bind_ok, spec_ok]
      refine ⟨rfl, rfl, rfl, fun h hvf => hcache (hseek h) (by rw [hd]; exact hvf v rfl), ?_, t', hI', hu⟩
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
path P0, and a nonempty value for a Changed update. -/
def UpdOK (base L : Nat) (P0 : List (Fin 16)) (x : UEntry) : Prop :=
  x.2.1.nibbles.take base = P0 ∧ x.2.1.nibbles.length = L ∧ ∀ v, x.2.2 = .Changed v → v.val ≠ []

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
    (hi0 : i0.val ≤ us.val.length)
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
    · rw [if_pos (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt)]
      rw [slice_index_ok us i hlt, bind_ok]
      have hmem := List.getElem_mem hlt
      generalize hx : us.val[i.val] = x at hmem
      obtain ⟨key, fp, upd⟩ := x
      obtain ⟨h0, hL, hv⟩ := hok _ hmem
      apply spec_bind (apply_leaf_update_spec T hT i key fp h0 hL hbL upd hv (by omega))
      rintro T' ⟨hp', hr', hbuf', hcache', hlen', t', hT', hU'⟩
      obtain ⟨y, hy, hyv⟩ := usize_add_one i (by have := us.property; have := usize_max_lt_size; omega)
      rw [hy, bind_ok, spec_ok]
      dsimp only
      rw [hyv]
      refine ⟨⟨by omega, by omega, hp'.trans hp, hr'.trans hr, hbuf'.trans hbuf,
        fun h hvs => hcache' (hcache h hvs) (hvs _ hmem), by omega, t', hT', ?_⟩, by omega⟩
      rw [List.take_succ, List.getElem?_eq_getElem hlt, hx]
      exact UpdsOf.snoc hUt hU'
    · rw [if_neg (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), spec_ok]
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
    · rw [if_pos (by rw [GT.gt, UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using hlen)]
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
    · rw [if_neg (by rw [GT.gt, UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using hlen), spec_ok]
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
L - |P0| nibbles): for sorted updates with L-nibble paths below P0, Touched or with nonempty
values, it keeps the arena invariant, leaves the path and the proof requests alone, grows the
arena by at most 3 nodes per update and the root then denotes the trie with every update applied
in order. -/
theorem update_leaves_spec (S : arena.ArenaSparseSubtrie) {L : Nat} {t : ATrie}
    (hA : AInv S.arena S.root S.path.nibbles.length L t) (hbL : S.path.nibbles.length ≤ L) (us : Slice UEntry)
    (hok : ∀ x ∈ us.val, UpdOK S.path.nibbles.length L S.path.nibbles x)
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
      (by simp) hI (by simp [UpdsOf]) (by simpa using hcap))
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
