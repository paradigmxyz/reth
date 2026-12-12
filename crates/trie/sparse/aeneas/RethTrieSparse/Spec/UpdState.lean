import RethTrieSparse.Spec.UpdStep

/-! # Leaf updates on the arena: one key at a time

The invariant LInv the cursor and arena keep between the keys of update_leaves, and its
preservation by seek and upsert. -/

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
canonical one whose keys have L - base nibbles. In sparse mode this refers to the
completed trie; hidden siblings need not be opened. -/
structure LInv (a : Arena) (root : arena.node_arena.Index) (base L : Nat) (P0 : List (Fin 16)) (c : Cursor)
    (t : ATrie) (sparse : Bool := false) : Prop where
  wf : Wf a
  seekok : SeekOK a
  uniq : UniqParent a
  nodup : ChildNodup a
  free : ∀ p, ¬ ChildOf a p root.val
  emp : ∀ w s, nodesView a w = some (.EmptyRoot s) → w = root.val
  sinv : SInv a root base c.path.nibbles c.stack.val
  pre : c.path.nibbles.take base = P0
  den : Presented sparse a root t
  canon : t = .empty ∨ Canonical t
  keys : KeysLen t (L - base)

theorem LInv.noE {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor} {sparse : Bool}
    {t : ATrie} (hI : LInv a root base L P0 c t sparse) (hc : Canonical t) : ∀ w s, nodesView a w ≠ some (.EmptyRoot s) := by
  intro w s hw
  have := hI.emp w s hw; subst this
  obtain ⟨f, u, ht, hv⟩ := hI.den.unpack
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht; rw [hw] at ht; simp only [Option.some.injEq] at ht; subst ht
  rw [hv.hides.empty_iff.mp rfl] at hc; cases hc

theorem LInv.head_empty {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor} {sparse : Bool}
    (hI : LInv a root base L P0 c .empty sparse) {e : Entry} (hl : c.stack.val.getLast? = some e) :
    ∃ s, nodesView a e.index.val = some (.EmptyRoot s) := by
  obtain ⟨f, u, ht, hv⟩ := hI.den.unpack
  rw [hv.hides.empty_iff.mpr rfl] at ht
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

theorem seek_linv {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor} {sparse : Bool}
    {t : ATrie} (hI : LInv a root base L P0 c t sparse) (fp : nybbles.nibbles.Nibbles)
    (hfp0 : fp.nibbles.take base = P0) (hbL : base ≤ fp.nibbles.length) :
    arena.cursor.ArenaCursor.seek c a fp ⦃ r => LInv r.2.2 root base L P0 r.2.1 t sparse ∧ r.2.1.path = fp ∧
      r.2.2.nodes.val.length = a.nodes.val.length ∧ SameShape a r.2.2 ∧
      (CacheInv a c.stack.val → CacheInv r.2.2 r.2.1.stack.val) ∧
      ∃ e, r.2.1.stack.val.getLast? = some e ∧ SeekOut r.2.2 fp.nibbles r.1 e ⦄ := by
  have hbase : base ≤ model.commonPrefix c.path.nibbles fp.nibbles :=
    commonPrefix_ge _ _ _ hI.sinv.base_le hbL (by rw [hI.pre, hfp0])
  apply spec_mono (seek_spec a hI.wf hI.seekok root base c fp hI.sinv hbase)
  rintro ⟨res, c', a'⟩ ⟨hwf, hok, hss, hsinv, hpath, moves, e, hl, hout⟩
  simp only at hwf hok hss hsinv hpath hl hout ⊢
  refine ⟨⟨hwf, hok, hss.uniqParent hI.uniq, hss.childNodup hI.nodup, fun p hp => hI.free p (hss.childOf hp),
    fun w s hw => ?_, by rw [hpath]; exact hsinv, by rw [hpath]; exact hfp0,
    hI.den.sameShape hss, hI.canon, hI.keys⟩, hpath, hss.length, hss, fun h => (moves.cache hI.uniq h).2, e, hl, hout⟩
  obtain ⟨s', h⟩ := hss.empty hw
  exact hI.emp w s' h

theorem upsert_view {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor} {sparse : Bool}
    {t : ATrie} (hI : LInv a root base L P0 c t sparse) (fp : nybbles.nibbles.Nibbles) (hpath : c.path = fp)
    (hL : fp.nibbles.length = L) (res : arena.cursor.SeekResult) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hout : SeekOut a fp.nibbles res e) (hcap : a.nodes.val.length + 3 ≤ TAG) (value : Slice U8)
    (hv : value.val ≠ []) (hopen : res ≠ .Blinded)
    (hsplit : res = .Diverged → ∀ k r s, nodesView a e.index.val ≠ some (.Extension k (.Blinded r) s)) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value res ⦃ r =>
      (CacheInv a c.stack.val → value.val.length < 2 ^ 30 → CacheInv r.2.1 r.2.2.1.stack.val) ∧ ∃ t',
      LInv r.2.1 r.2.2.2 base L P0 r.2.2.1 t' sparse ∧ Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧
      r.2.1.nodes.val.length ≤ a.nodes.val.length + 3 ∧ Protects a root r.2.1 r.2.2.2 ⦄ := by
  obtain ⟨f, u, ht, hview0⟩ := hI.den.unpack
  have hsinv : SInv a root base fp.nibbles c.stack.val := hpath ▸ hI.sinv
  have hpre : fp.nibbles.take base = P0 := hpath ▸ hI.pre
  have hkl : KeysLen t (fp.nibbles.length - base) := hL ▸ hI.keys
  have hku : ∀ {t'}, Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) → KeysLen t' (L - base) :=
    fun hu => keysLen_upd hI.keys hu (by simp [hL])
  have hsub : res ≠ .RevealedSubtrie := by
    rintro rfl
    obtain ⟨s, hn⟩ := hout
    exact (hI.seekok _ _ hn).2.1 s rfl
  rcases hI.canon with rfl | hcan
  · rw [hview0.hides.empty_iff.mpr rfl] at ht
    obtain ⟨s, hE⟩ := hI.head_empty hl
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
      have hcan' : Canonical t' := by
        rw [ht']
        exact .leaf (by rw [toBytes_size, hv2]; exact fun h => hv (List.length_eq_zero_iff.mp h))
      refine ⟨t', ⟨hwf', hok', hU', hnd', hfree', fun w s hw => hI.emp w s ?_, by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, (ViewRel.present ⟨.refl _, fun _ => rfl⟩ h1), Or.inr hcan', hku h2⟩, h2, by omega, Protects.of_view ht h1 (.clear hcan')⟩
      · rw [hview] at hw; exact empty_of_update (fun _ h => by cases h) hw
    | RevealedLeaf =>
      exfalso; obtain ⟨s', v, k, hn, -⟩ := hout; rw [hn] at hE; cases hE
    | Diverged =>
      exfalso; obtain ⟨nod, hn, hk⟩ := hout; rw [hn] at hE; cases hE
      rcases hk with ⟨_, _, _, h, -⟩ | ⟨_, _, _, h, -⟩ | ⟨h, -⟩ <;> simp at h
    | NoChild nib =>
      exfalso; obtain ⟨nod, j, B, x, hn, hj, -⟩ := hout; rw [hn] at hE; cases hE; simp [branchIdxOf] at hj
    | Blinded => exact absurd rfl hopen
    | RevealedSubtrie => exact absurd rfl hsub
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
      obtain ⟨T, hT, hcT, hu, hkeep⟩ := hview0.apply hcan h3
      constructor
      · intro hcache hvlen
        have hEdit : Edit a e.index.val (nodesView a') (· = e.index.val) := by
          rw [hview]
          exact .start (.leaf (by rw [hv2]; exact hvlen) _)
        exact hEdit.in_place hcache hsinv.chain hl (by rw [hview]; simp) hbl
      refine ⟨T, ⟨hwf', hok', hU', hnd', hfree', fun w s hw => ?_, by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, hT.present h1, Or.inr hcT, hku hu⟩, hu, by omega, Protects.of_view ht h1 hkeep⟩
      rw [hview] at hw
      exact absurd hw (noE_update (fun _ h => by cases h) hneA w s)
    | Diverged =>
      obtain ⟨g, view, te, hdenE, hre, hce, hke, -⟩ :=
        view_depth hI.seekok hsinv hl hnoE ht hview0 hcan hkl
      obtain ⟨es, hes⟩ := List.getLast?_eq_some_iff.mp hl
      have hple : e.path_len.val ≤ fp.nibbles.length := by
        cases es with
        | nil =>
          obtain ⟨e0, rest, h0, -, he⟩ := hsinv.bottom
          simp [hes] at h0; obtain ⟨rfl, -⟩ := h0
          rw [he]; exact hsinv.base_le
        | cons r l => exact SChain.last_pl_le l r (hes ▸ hsinv.chain)
      obtain ⟨hleaf, hinner⟩ := diverged_depth hdenE hre.hides hce hke hple
      refine spec_mono (upsert_diverged_root a hI.wf hI.seekok hI.uniq hI.nodup root base c fp hsinv hpath e hl
        hout hnoE hleaf hinner (hsplit rfl) hcap hI.free hneA ht value hv) ?_
      rintro ⟨res', a', c', root'⟩ ⟨⟨hwf', g', t', h1, -, h3⟩, hok', hU', hnd', hfree', hsinv', hpath', hlen', hne', hcache⟩
      simp only at hwf' h1 hok' hU' hnd' hfree' hsinv' hpath' hlen' hne' ⊢
      obtain ⟨T, hT, hcT, hu, hkeep⟩ := hview0.apply hcan h3
      exact ⟨hcache, T, ⟨hwf', hok', hU', hnd', hfree', fun w s hw => absurd hw (hne' w s), by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, hT.present h1, Or.inr hcT, hku hu⟩, hu, hlen', Protects.of_view ht h1 hkeep⟩
    | NoChild nib =>
      refine spec_mono (upsert_nochild_root a hI.wf hI.seekok hI.uniq hI.nodup root base c fp hsinv hpath e hl nib
        hout hnoE (Or.inr (by omega)) hI.free ht value hv) ?_
      rintro ⟨res', a', c', root'⟩ ⟨hr', hwf', hok', hU', hnd', hfree', ⟨hsinv', hpath'⟩, hlen', hemp', hcache, g, t', h1, h2, h3⟩
      simp only at hr' hwf' hok' hU' hnd' hfree' hsinv' hpath' hlen' hemp' h1 ⊢
      subst hr'
      obtain ⟨T, hT, hcT, hu, hkeep⟩ := hview0.apply hcan h3
      refine ⟨hcache, T, ⟨hwf', hok', hU', hnd', hfree', fun w s hw => ?_, by rw [hpath']; exact hsinv',
        by rw [hpath']; exact hpre, hT.present h1, Or.inr hcT, hku hu⟩, hu, by omega, Protects.of_view ht h1 hkeep⟩
      obtain ⟨s', h⟩ := hemp' w s hw
      exact absurd h (hneA w s')
    | Blinded => exact absurd rfl hopen
    | RevealedSubtrie => exact absurd rfl hsub

theorem upsert_linv {a : Arena} {root : arena.node_arena.Index} {base L : Nat} {P0 : List (Fin 16)} {c : Cursor}
    {t : ATrie} (hI : LInv a root base L P0 c t) (fp : nybbles.nibbles.Nibbles) (hpath : c.path = fp)
    (hL : fp.nibbles.length = L) (res : arena.cursor.SeekResult) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hout : SeekOut a fp.nibbles res e) (hcap : a.nodes.val.length + 3 ≤ TAG) (value : Slice U8)
    (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value res ⦃ r =>
      (CacheInv a c.stack.val → value.val.length < 2 ^ 30 → CacheInv r.2.1 r.2.2.1.stack.val) ∧ ∃ t',
      LInv r.2.1 r.2.2.2 base L P0 r.2.2.1 t' ∧ Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧
      r.2.1.nodes.val.length ≤ a.nodes.val.length + 3 ∧ Protects a root r.2.1 r.2.2.2 ⦄ := by
  have hres := hI.result (hpath ▸ hL) hl (hpath ▸ hout)
  refine upsert_view hI fp hpath hL res e hl hout hcap value hv hres.1 ?_
  intro he k r s h
  obtain ⟨n, hn, -, hb⟩ := hres.2.2 he
  rw [hn] at h; exact hb k r s (Option.some.inj h)

end reth_trie_sparse.spec
