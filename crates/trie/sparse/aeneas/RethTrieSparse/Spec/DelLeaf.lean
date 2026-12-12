import RethTrieSparse.Spec.DelLast

/-! # The extracted remove_leaf

At a revealed leaf, delete the root itself or remove the selected child. A unary parent
collapses. A miss returns NotFound, leaves the trie alone and also satisfies Del. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

abbrev LeafKey := alloy_primitives.bits.fixed.FixedBytes 32#usize

theorem count_bits_spec (B : BranchData) :
    ∃ r, alloy_trie.mask.TrieMask.count_bits B.state_mask = ok r ∧
      (r = 1#u8 ↔ popcount16 (maskOf B) = 1) ∧ (r = 2#u8 ↔ popcount16 (maskOf B) = 2) :=
  ⟨_, rfl, count_eq B 1 (by decide), count_eq B 2 (by decide)⟩

theorem remove_single_spec {a : Arena} {ac : Cursor} {root base L P0 t} (h : LInv a root base L P0 ac t)
    (hc : Canonical t) {e : Entry} (hst : ac.stack.val = [e])
    (hout : SeekOut a ac.path.nibbles .RevealedLeaf e) (key : LeafKey)
    (hcap : a.nodes.val.length + 1 ≤ TAG) :
    arena.ArenaParallelSparseTrie.remove_leaf a ac root key ac.path .RevealedLeaf none ⦃ r =>
      r.1.1 = .Removed ∧ r.2.2.2.2 = none ∧ Deleted a ac base L P0 t r.2.1 r.2.2.1 r.2.2.2.1 ⦄ := by
  have hl : ac.stack.val.getLast? = some e := by simp [hst]
  obtain ⟨path, hpath, hp⟩ := cursor_head_path_eq ac e hl (h.sinv.head_le hl)
  obtain ⟨a1, r, a2, ac', hr, hins, hrs, hd⟩ := delete_last h hc hst hout hp hcap
  obtain ⟨s, v, k, hn, -⟩ := hout
  have hpar : arena.cursor.ArenaCursor.parent ac = ok none := by simp [parent_spec, hst]
  have hdirty := is_dirty_spec _ (h.seekok _ _ hn).2.1
  unfold arena.ArenaParallelSparseTrie.remove_leaf
  simp only [cursor_head_spec ac e hl, core.option.Option.expect, Result.ofOption, bind_ok, hpath, hpar,
    index_spec _ _ _ hn, hdirty, depth_single ac hst, ite_true, hr, hins, hrs, uncurry_apply_pair]
  split <;> rw [spec_ok] <;> exact ⟨rfl, rfl, hd⟩

/-- Classify the parent before the pop. The lookup for the other child in a binary branch
is in bounds and the child does not require a proof. -/
theorem remove_parent_ready {a : Arena} {ac : Cursor} {root base L P0 t} (h : LInv a root base L P0 ac t)
    (hc : Canonical t) (hL : ac.path.nibbles.length = L) {es : List Entry} {p e : Entry}
    (hst : ac.stack.val = es ++ [p, e]) {path : nybbles.nibbles.Nibbles}
    (hp : path.nibbles = ac.path.nibbles.take e.path_len.val) :
    ∃ nib B r, nybbles.nibbles.Nibbles.last path = ok (some nib) ∧ arena.branch_data a p.index = ok B ∧
      alloy_trie.mask.TrieMask.count_bits B.state_mask = ok r ∧
      (r = 2#u8 → ∃ y, arena.nodes.ArenaSparseNodeBranch.sibling_child B nib = ok y ∧
        arena.child_needs_collapse_proof a y = ok false) := by
  have hst' : ac.stack.val = (es ++ [p]) ++ [e] := by simp [hst]
  have hi : SInv a root base ac.path.nibbles (es ++ [p]) :=
    (hst' ▸ h.sinv : SInv a root base ac.path.nibbles ((es ++ [p]) ++ [e])).pop (by simp)
  obtain ⟨f, ht⟩ := h.den
  obtain ⟨g, tp, htp, hcan, -⟩ := head_depth h.seekok hi (e := p) (by simp) (fun _ _ => h.noE hc _) ht hc
    (hL ▸ h.keys)
  obtain ⟨F, rfl⟩ := subtreeAt_pos htp
  obtain ⟨hlink, -⟩ := SChain.split2 es (hst ▸ h.sinv.chain : SChain a ac.path.nibbles (es ++ [p, e]))
  obtain ⟨n, j, B, x, hn, hj, hB, -, hx, hbit, -, -, hpl⟩ := hlink
  have hb : BranchAt a p.index j n B := ⟨hn, hj, hB⟩
  obtain ⟨ts, hfull, -⟩ := hb.full h.seekok (h.noE hc) htp hcan
  obtain ⟨r, hr, -, h2⟩ := count_bits_spec B
  exact ⟨_, _, _, path_last hx hpl hp, branch_data_spec _ _ _ _ _ hn hj hB, hr,
    fun he => sibling_child_spec hfull h.seekok hbit (h2.mp he)⟩

/-- Execute the work below the pop, including the conditional collapse. -/
theorem detach_leaf {a : Arena} {ac : Cursor} {root base L P0 t} (h : LInv a root base L P0 ac t)
    (hc : Canonical t) (hL : ac.path.nibbles.length = L) {p e : Entry} (hl : ac.stack.val.getLast? = some p)
    (hlink : SLink a ac.path.nibbles p e) (hout : SeekOut a ac.path.nibbles .RevealedLeaf e)
    {path : nybbles.nibbles.Nibbles} (hp : path.nibbles = ac.path.nibbles.take e.path_len.val)
    {nib : U8} (hnib : nybbles.nibbles.Nibbles.last path = ok (some nib))
    (hcap : a.nodes.val.length + 1 ≤ TAG) :
    ∃ a1 st back B2 write B' r, arena.node_arena.NodeArena.remove a e.index = ok (nodesView a e.index.val, a1) ∧
      arena.node_state_mut a1 p.index = ok (st, back) ∧
      arena.branch_data_mut (back .Dirty) p.index = ok (B2, write) ∧
      arena.nodes.ArenaSparseNodeBranch.remove_child B2 nib = ok B' ∧
      alloy_trie.mask.TrieMask.count_bits B'.state_mask = ok r ∧
      (r ≠ 1#u8 → Deleted a ac base L P0 t (write B') ac root) ∧
      (r = 1#u8 → ∃ flag b ac' root',
        arena.ArenaParallelSparseTrie.collapse_branch (write B') ac root none = ok (flag, b, ac', root', none) ∧
        Deleted a ac base L P0 t b ac' root') := by
  have hle := hlink.pl_le
  obtain ⟨s, v, k, hleaf, hk⟩ := hout
  obtain ⟨n, j, B, x, hn, hj, hB, hpre, hx, hbit, hch, hT, hpl⟩ := hlink
  rw [path_last hx hpl hp] at hnib
  simp only [ok.injEq, Option.some.injEq] at hnib; subst nib
  have hat : BranchAt a p.index j n B := ⟨hn, hj, hB⟩
  obtain ⟨a1, st, back, B2, write, B', hr, hst, hbm, hrc, hpr⟩ :=
    prune_spec h.wf h.seekok hat hbit hch hT hleaf
  obtain ⟨f, ht⟩ := h.den
  obtain ⟨g, tp, htp, hcan, hkeys⟩ := head_depth h.seekok h.sinv hl (fun _ _ => h.noE hc _) ht hc
    (hL ▸ h.keys)
  obtain ⟨F, rfl⟩ := subtreeAt_pos htp
  have hf := hpr.forest (h.forest hc) hleaf
  obtain ⟨ts, hfull, htp', hd, h1⟩ := hpr.denote (h.forest hc) hf hleaf htp hcan
  rw [hk, hpl, ← drop_split hpre hx] at hd
  obtain ⟨r, hr', hone, -⟩ := count_bits_spec B'
  rw [hleaf]
  refine ⟨_, _, _, _, _, _, _, hr, hst, hbm, hrc, hr', ?_, ?_⟩
  · intro hne
    have hne' := mt hone.mpr hne
    exact pruned_multi h hc hl hpr hf htp hfull htp' hd (by omega)
  · intro he
    obtain ⟨z, y, ty, hs⟩ := hfull.one (hone.mp he)
    have hsk : (shortKeyOf n).length < 64 := by have := ac.path.length_le; omega
    obtain ⟨⟨flag, b, ac', root', u⟩, heq, hu, hdel⟩ := spec_to_ok
      (pruned_unary h hc hl hpr hf htp (hL ▸ hkeys) hL (h.sinv.head_le hl) hsk hs htp' hd hcap)
    simp only at hu hdel
    subst u; exact ⟨_, _, _, _, heq, hdel⟩

theorem remove_parent_spec {a : Arena} {ac : Cursor} {root base L P0 t} (h : LInv a root base L P0 ac t)
    (hc : Canonical t) (hL : ac.path.nibbles.length = L) {es : List Entry} {p e : Entry}
    (hst : ac.stack.val = es ++ [p, e]) (hout : SeekOut a ac.path.nibbles .RevealedLeaf e)
    (key : LeafKey) (hcap : a.nodes.val.length + 1 ≤ TAG) :
    arena.ArenaParallelSparseTrie.remove_leaf a ac root key ac.path .RevealedLeaf none ⦃ r =>
      r.1.1 = .Removed ∧ r.2.2.2.2 = none ∧ Deleted a ac base L P0 t r.2.1 r.2.2.1 r.2.2.2.1 ⦄ := by
  have hl : ac.stack.val.getLast? = some e := by simp [hst]
  obtain ⟨path, hpath, hp⟩ := cursor_head_path_eq ac e hl (h.sinv.head_le hl)
  have hpar : arena.cursor.ArenaCursor.parent ac = ok (some p) := by simp [parent_spec, hst]
  obtain ⟨nib, B, cnt, hnib, hbd, hcnt, hsafe⟩ := remove_parent_ready h hc hL hst hp
  obtain ⟨depth, hdepth, hd0⟩ := depth_nonzero ac (by simp [hst])
  obtain ⟨ac1, a1, hpop, hs, hpath1, hlen, hI, hlink, hout1, hcache⟩ := pop_leaf h hst hout
  obtain ⟨s, v, k, hn, -⟩ := hout
  have hdirty := is_dirty_spec _ (h.seekok _ _ hn).2.1
  have hl1 : ac1.stack.val.getLast? = some p := by simp [hs]
  obtain ⟨a2, st, back, B2, write, B', r, hr, hsm, hbm, hrc, hr', hmulti, hone⟩ :=
    detach_leaf hI hc (hpath1 ▸ hL) hl1 hlink hout1 (by rw [hpath1]; exact hp) hnib (by omega)
  unfold arena.ArenaParallelSparseTrie.remove_leaf
  simp only [cursor_head_spec ac e hl, core.option.Option.expect, Result.ofOption, bind_ok, hpath, hpar,
    hnib, hbd, hcnt, index_spec _ _ _ hn, hdirty, hdepth, hd0, ite_false, hpop, uncurry_apply_pair,
    cursor_head_spec ac1 p hl1, hr, hsm, hbm, hrc, hr']
  by_cases h2 : cnt = 2#u8
  case' pos =>
    obtain ⟨y, hsib, hy⟩ := hsafe h2
    simp only [h2, ite_true, hsib, bind_ok, hy, Bool.false_eq_true, ite_false]
  case' neg => simp only [h2, ite_false]
  all_goals
    by_cases h1 : r = 1#u8
    · obtain ⟨flag, b, ac', root', hcol, hdel⟩ := hone h1
      simp only [h1, ite_true, hcol, bind_ok, uncurry_apply_pair, lift, spec_ok]
      exact ⟨trivial, trivial, hdel.after_pop hpath1 hlen hcache⟩
    · simp only [h1, ite_false, bind_ok, uncurry_apply_pair, lift, spec_ok]
      exact ⟨trivial, trivial, (hmulti h1).after_pop hpath1 hlen hcache⟩

/-- A delete removes exactly the sought binding or is a no-op on a miss. In both cases no
proof is requested. All shape, cursor and key invariants are restored, and any stale cache
still has a dirty descendant waiting on the cursor stack. -/
theorem remove_leaf_spec {a : Arena} {ac : Cursor} {root base L P0 t}
    (h : LInv a root base L P0 ac t) (hL : ac.path.nibbles.length = L)
    {e : Entry} (hl : ac.stack.val.getLast? = some e) {res : arena.cursor.SeekResult}
    (hout : SeekOut a ac.path.nibbles res e) (key : LeafKey)
    (hcap : a.nodes.val.length + 1 ≤ TAG) :
    arena.ArenaParallelSparseTrie.remove_leaf a ac root key ac.path res none ⦃ r =>
      (r.1.1 = .Removed ∨ r.1.1 = .NotFound) ∧ r.2.2.2.2 = none ∧
      Deleted a ac base L P0 t r.2.1 r.2.2.1 r.2.2.2.1 ⦄ := by
  have hres := h.result hL hl hout
  cases res with
  | Blinded => exact absurd rfl hres.1
  | RevealedSubtrie => exact absurd rfl hres.2.1
  | RevealedLeaf =>
    have hc : Canonical t := by
      rcases h.canon with rfl | hc
      · obtain ⟨s, hs⟩ := h.head_empty hl
        obtain ⟨_, _, _, hn, -⟩ := hout; rw [hs] at hn; cases hn
      · exact hc
    obtain ⟨es, hes⟩ := List.getLast?_eq_some_iff.mp hl
    rcases List.eq_nil_or_concat' es with rfl | ⟨l, p, rfl⟩
    · apply spec_mono (remove_single_spec h hc (by simpa using hes) hout key hcap)
      exact fun _ hh => ⟨.inl hh.1, hh.2⟩
    · apply spec_mono (remove_parent_spec h hc hL (es := l) (p := p) (by simpa using hes) hout key hcap)
      exact fun _ hh => ⟨.inl hh.1, hh.2⟩
  | EmptyRoot =>
    unfold arena.ArenaParallelSparseTrie.remove_leaf
    simp only [arena.SubtrieCounterDeltas.Insts.CoreDefaultDefault.default, bind_ok, spec_ok]
    exact ⟨.inr trivial, trivial, delete_miss h hL hl hout (.inl rfl)⟩
  | Diverged =>
    unfold arena.ArenaParallelSparseTrie.remove_leaf
    simp only [arena.SubtrieCounterDeltas.Insts.CoreDefaultDefault.default, bind_ok, spec_ok]
    exact ⟨.inr trivial, trivial, delete_miss h hL hl hout (.inr (.inl rfl))⟩
  | NoChild x =>
    unfold arena.ArenaParallelSparseTrie.remove_leaf
    simp only [arena.SubtrieCounterDeltas.Insts.CoreDefaultDefault.default, bind_ok, spec_ok]
    exact ⟨.inr trivial, trivial, delete_miss h hL hl hout (.inr (.inr ⟨x, rfl⟩))⟩

end reth_trie_sparse.spec
