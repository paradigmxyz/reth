import RethTrieSparse.Spec.DelSibling

/-! # The extracted remove_leaf

At a revealed leaf, delete the root itself or remove the selected child. A unary parent
collapses. A miss returns NotFound, leaves the trie alone and also satisfies Del. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

theorem count_bits_spec (B : BranchData) :
    ∃ r, alloy_trie.mask.TrieMask.count_bits B.state_mask = ok r ∧
      (r = 1#u8 ↔ popcount16 (maskOf B) = 1) ∧ (r = 2#u8 ↔ popcount16 (maskOf B) = 2) :=
  ⟨_, rfl, count_eq B 1 (by decide), count_eq B 2 (by decide)⟩

theorem remove_single_spec {a : Arena} {ac : Cursor} {root base L P0 t sparse} (h : LInv a root base L P0 ac t sparse)
    (hc : Canonical t) {e : Entry} (hst : ac.stack.val = [e])
    (hout : SeekOut a ac.path.nibbles .RevealedLeaf e) (key : LeafKey)
    (hcap : a.nodes.val.length + 1 ≤ TAG) :
    arena.ArenaParallelSparseTrie.remove_leaf a ac root key ac.path .RevealedLeaf none ⦃ r =>
      r.1.1 = .Removed ∧ r.2.2.2.2 = none ∧ Deleted a root ac base L P0 t r.2.1 r.2.2.1 r.2.2.2.1 sparse ⦄ := by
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

def SiblingRequest (a : Arena) (ac : Cursor) (root : Idx) (P0 : Path) (key : LeafKey)
    (B : BranchData) (nib : U8) : Prop :=
  ∃ y z it p p1 p2 target len parent,
    arena.nodes.ArenaSparseNodeBranch.sibling_child B nib = ok y ∧
    arena.child_needs_collapse_proof a y = ok true ∧
    core.iter.traits.iterator.Iterator.find.default
      alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8
      arena.ArenaParallelSparseTrie.remove_leaf.closure.Insts.CoreOpsFunctionFnMutTupleShared6U8Bool
      ⟨B.state_mask.bits⟩ nib = ok (some z, it) ∧
    arena.cursor.ArenaCursor.parent_logical_branch_path ac a = ok p ∧
    nybbles.nibbles.Nibbles.push_unchecked p z = ok p1 ∧ arena.extend_blinded_branch_path a y p1 = ok p2 ∧
    arena.ArenaParallelSparseTrie.nibbles_to_padded_b256 p2 = ok target ∧
    nybbles.nibbles.Nibbles.len p = ok len ∧ reth_trie_common.target_v2.ProofV2TargetParent.new len = ok parent ∧
    Waiting a root P0 ac.path.nibbles key ⟨target, parent⟩

/-- Classify the parent before the pop. In a binary branch the sibling must be
promotable, or the request will address the hidden edge preventing compression. -/
theorem remove_parent_ready {a : Arena} {ac : Cursor} {root base L P0 t sparse}
    (h : LInv a root base L P0 ac t sparse) (hc : Canonical t) (hL : ac.path.nibbles.length = L)
    {es : List Entry} {p e : Entry} (hst : ac.stack.val = es ++ [p, e]) {path : nybbles.nibbles.Nibbles}
    (hp : path.nibbles = ac.path.nibbles.take e.path_len.val) (key : LeafKey) :
    ∃ nib B r, nybbles.nibbles.Nibbles.last path = ok (some nib) ∧ arena.branch_data a p.index = ok B ∧
      alloy_trie.mask.TrieMask.count_bits B.state_mask = ok r ∧
      ((OthersReady a p.index e.index ∧
        (r = 2#u8 → ∃ y, arena.nodes.ArenaSparseNodeBranch.sibling_child B nib = ok y ∧
          arena.child_needs_collapse_proof a y = ok false)) ∨
       (r = 2#u8 ∧ SiblingRequest a ac root P0 key B nib)) := by
  have hst' : ac.stack.val = (es ++ [p]) ++ [e] := by simp [hst]
  have hi : SInv a root base ac.path.nibbles (es ++ [p]) :=
    (hst' ▸ h.sinv : SInv a root base ac.path.nibbles ((es ++ [p]) ++ [e])).pop (by simp)
  obtain ⟨f, u, ht, hv⟩ := h.den.unpack
  obtain ⟨g, view, tp, htp, hrp, hcan, hkeys, -⟩ :=
    view_depth h.seekok hi (e := p) (by simp) (fun _ _ => h.noE hc _) ht hv hc (hL ▸ h.keys)
  obtain ⟨F, rfl⟩ := subtreeAt_pos htp
  obtain ⟨hlink, -⟩ := SChain.split2 es (hst ▸ h.sinv.chain : SChain a ac.path.nibbles (es ++ [p, e]))
  obtain ⟨n, j, B, x, hn, hj, hB, -, hx, hbit, hch, -, hpl⟩ := hlink
  have hat : BranchAt a p.index j n B := ⟨hn, hj, hB⟩
  obtain ⟨ts, hfull, he, -⟩ := hat.full h.seekok (h.noE hc) htp hrp.hides hcan
  obtain ⟨r, hr, -, h2⟩ := count_bits_spec B
  refine ⟨_, _, _, path_last hx hpl hp, branch_data_spec _ _ _ _ _ hn hj hB, hr, ?_⟩
  by_cases htwo : r = 2#u8
  · obtain ⟨z, c, hsib, hother⟩ := sibling_child_spec hfull.len hbit (h2.mp htwo) hch
    subst view
    have h64 := ac.path.length_le
    rcases hother.classify hfull h.seekok hrp.hides hcan hkeys h64 with ⟨hguard, hready⟩ | ⟨hguard, q, rb, hroute, hext⟩
    · exact .inl ⟨hother.ready hat hready, fun _ => ⟨_, hsib, hguard⟩⟩
    have hbound := (List.getElem?_eq_some_iff.mp hx).1
    have hpar : arena.cursor.ArenaCursor.parent ac = ok (some p) := by simp [parent_spec, hst]
    obtain ⟨it, hfind⟩ := hother.find
    obtain ⟨path0, hlog, h0⟩ := logical_entry (ac := ac) hn (by omega) (by omega) (branchIdxOf_kind hj)
    have hlen0 : path0.nibbles.length = p.path_len.val + (shortKeyOf n).length := by
      rw [h0, List.length_append, List.length_take]; omega
    obtain ⟨path1, hpush, h1⟩ := push_one path0 z (by omega)
    obtain ⟨path2, hextend, h2p⟩ := hext path1 (by rw [h1, List.length_append, hlen0]; rfl)
    obtain ⟨target, hpad, htarget⟩ := padded_spec path2
    have hlt : path0.nibbles.length < 64 := by omega
    let len : Usize := ⟨BitVec.ofNat _ path0.nibbles.length⟩
    have hlen : len.val = path0.nibbles.length := usize_ofNat_val _ (by omega)
    let parent : ParentDepth := ⟨some ⟨len.val, by omega⟩⟩
    refine .inr ⟨htwo, c, _, _, _, _, _, _, len, parent, hsib, hguard, hfind, ?_, hpush, hextend, hpad, rfl, ?_, ?_⟩
    · simp [arena.cursor.ArenaCursor.parent_logical_branch_path, hpar, core.option.Option.expect, hlog]
    · unfold reth_trie_common.target_v2.ProofV2TargetParent.new
      rw [dite_eq_left (by omega)]
    · apply h.waiting hi (e := p) (by simp) hc htp hroute
      have hpath : path2.nibbles = ac.path.nibbles.take p.path_len.val ++ (shortKeyOf n ++ z :: q) := by
        simp [h2p, h1, h0]
      rw [← hpath]
      refine ⟨.inr htarget, ?_⟩
      intro d hd; change some _ = some d at hd
      cases hd
      simp only [h2p, h1, List.length_append, List.length_cons, List.length_nil]; omega
  · refine .inl ⟨?_, fun h => absurd h htwo⟩
    intro j' n' B' hb hb2
    have he := hb.node; rw [hn] at he; cases he
    have he := hb.idx; rw [hj] at he; cases he
    have he := hb.branch; rw [hB] at he; cases he
    exact absurd (h2.mpr hb2) htwo

/-- Execute the work below the pop, including the conditional collapse. -/
theorem detach_leaf {a : Arena} {ac : Cursor} {root base L P0 t sparse} (h : LInv a root base L P0 ac t sparse)
    (hc : Canonical t) (hL : ac.path.nibbles.length = L) {p e : Entry} (hl : ac.stack.val.getLast? = some p)
    (hlink : SLink a ac.path.nibbles p e) (hout : SeekOut a ac.path.nibbles .RevealedLeaf e)
    {path : nybbles.nibbles.Nibbles} (hp : path.nibbles = ac.path.nibbles.take e.path_len.val)
    {nib : U8} (hnib : nybbles.nibbles.Nibbles.last path = ok (some nib))
    (hsafe : OthersReady a p.index e.index) (hcap : a.nodes.val.length + 1 ≤ TAG) :
    ∃ a1 st back B2 write B' r, arena.node_arena.NodeArena.remove a e.index = ok (nodesView a e.index.val, a1) ∧
      arena.node_state_mut a1 p.index = ok (st, back) ∧
      arena.branch_data_mut (back .Dirty) p.index = ok (B2, write) ∧
      arena.nodes.ArenaSparseNodeBranch.remove_child B2 nib = ok B' ∧
      alloy_trie.mask.TrieMask.count_bits B'.state_mask = ok r ∧
      (r ≠ 1#u8 → Deleted a root ac base L P0 t (write B') ac root sparse) ∧
      (r = 1#u8 → ∃ flag b ac' root',
        arena.ArenaParallelSparseTrie.collapse_branch (write B') ac root none = ok (flag, b, ac', root', none) ∧
        Deleted a root ac base L P0 t b ac' root' sparse) := by
  have hle := hlink.pl_le
  obtain ⟨s, v, k, hleaf, hk⟩ := hout
  obtain ⟨n, j, B, x, hn, hj, hB, hpre, hx, hbit, hch, hT, hpl⟩ := hlink
  rw [path_last hx hpl hp] at hnib
  simp only [ok.injEq, Option.some.injEq] at hnib; subst nib
  have hat : BranchAt a p.index j n B := ⟨hn, hj, hB⟩
  obtain ⟨a1, st, back, B2, write, B', hr, hst, hbm, hrc, hpr⟩ :=
    prune_spec h.wf h.seekok hat hbit hch hT hleaf
  obtain ⟨f, u, ht, hv⟩ := h.den.unpack
  obtain ⟨g, view, tp, htp, hrel, hcan, hkeys, -⟩ := view_depth h.seekok h.sinv hl (fun _ _ => h.noE hc _) ht hv hc
    (hL ▸ h.keys)
  obtain ⟨F, rfl⟩ := subtreeAt_pos htp
  have hf := hpr.forest (h.forest hc) hleaf
  obtain ⟨ts, hfull, htp', hd, h1⟩ := hpr.denote (h.forest hc) hf hleaf htp hrel.hides hcan
  rw [hk, hpl, ← drop_split hpre hx] at hd
  obtain ⟨r, hr', hone, -⟩ := count_bits_spec B'
  rw [hleaf]
  refine ⟨_, _, _, _, _, _, _, hr, hst, hbm, hrc, hr', ?_, ?_⟩
  · intro hne
    have hne' := mt hone.mpr hne
    exact pruned_multi h hc hl hpr hf htp hfull htp' hd (by omega)
  · intro he
    obtain ⟨z, y, ty, hs⟩ := hfull.one (hone.mp he) (hpr.survivor h.nodup
      (hsafe _ _ _ hat (by have := hpr.erased.count; have := hone.mp he; omega)))
    have hsk : (shortKeyOf n).length < 64 := by have := ac.path.length_le; omega
    obtain ⟨⟨flag, b, ac', root', u⟩, heq, hu, hdel⟩ := spec_to_ok
      (pruned_unary h hc hl hpr hf htp hrel.hides hcan (hL ▸ hkeys) hL (h.sinv.head_le hl) hsk hs htp' hd hcap)
    simp only at hu hdel
    subst u; exact ⟨_, _, _, _, heq, hdel⟩

abbrev RemoveOutput := (arena.RemoveLeafResult × arena.SubtrieCounterDeltas) ×
    Arena × Cursor × Idx × Option traits.SparseTrieUpdates

/-- In the deferred case the leaf has not yet been popped or removed. -/
def Removal (a : Arena) (ac : Cursor) (root : Idx) (base L : Nat) (P0 : Path) (t : ATrie)
    (sparse : Bool) (key : LeafKey) (r : RemoveOutput) : Prop :=
  ((r.1.1 = .Removed ∨ r.1.1 = .NotFound) ∧ r.2.2.2.2 = none ∧
    Deleted a root ac base L P0 t r.2.1 r.2.2.1 r.2.2.2.1 sparse) ∨
  (∃ target parent, r.1.1 = .NeedsProof key target parent ∧ r.2 = (a, ac, root, none) ∧
    Waiting a root P0 ac.path.nibbles key ⟨target, parent⟩)

theorem remove_parent_spec {a : Arena} {ac : Cursor} {root base L P0 t sparse} (h : LInv a root base L P0 ac t sparse)
    (hc : Canonical t) (hL : ac.path.nibbles.length = L) {es : List Entry} {p e : Entry}
    (hst : ac.stack.val = es ++ [p, e]) (hout : SeekOut a ac.path.nibbles .RevealedLeaf e)
    (key : LeafKey) (hcap : a.nodes.val.length + 1 ≤ TAG) :
    arena.ArenaParallelSparseTrie.remove_leaf a ac root key ac.path .RevealedLeaf none ⦃ r =>
      Removal a ac root base L P0 t sparse key r ⦄ := by
  have hl : ac.stack.val.getLast? = some e := by simp [hst]
  obtain ⟨path, hpath, hp⟩ := cursor_head_path_eq ac e hl (h.sinv.head_le hl)
  have hpar : arena.cursor.ArenaCursor.parent ac = ok (some p) := by simp [parent_spec, hst]
  obtain ⟨nib, B, cnt, hnib, hbd, hcnt, hresult⟩ := remove_parent_ready h hc hL hst hp key
  rcases hresult with ⟨hready, hsafe⟩ | ⟨htwo, y, z, it, p0, p1, p2, target, len, parent, hsib, hy, hfind, hparent, hpush, hext, hpad, hlen, hnew, hwait⟩
  case inr =>
    unfold arena.ArenaParallelSparseTrie.remove_leaf
    simp only [cursor_head_spec ac e hl, core.option.Option.expect, Result.ofOption, bind_ok, hpath, hpar,
      hnib, hbd, hcnt, htwo, ite_true, hsib, hy, alloy_trie.mask.TrieMask.iter, hfind, uncurry_apply_pair,
      hparent, hpush, hext, hpad, hlen, hnew, arena.SubtrieCounterDeltas.Insts.CoreDefaultDefault.default, spec_ok]
    exact .inr ⟨_, _, rfl, rfl, hwait⟩
  obtain ⟨depth, hdepth, hd0⟩ := depth_nonzero ac (by simp [hst])
  obtain ⟨ac1, a1, hpop, hs, hpath1, hlen, hshape, hI, hlink, hout1, hcache⟩ := pop_leaf h hst hout
  obtain ⟨s, v, k, hn, -⟩ := hout
  have hdirty := is_dirty_spec _ (h.seekok _ _ hn).2.1
  have hl1 : ac1.stack.val.getLast? = some p := by simp [hs]
  obtain ⟨a2, st, back, B2, write, B', r, hr, hsm, hbm, hrc, hr', hmulti, hone⟩ :=
    detach_leaf hI hc (hpath1 ▸ hL) hl1 hlink hout1 (by rw [hpath1]; exact hp) hnib (hready.sameShape hshape) (by omega)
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
      exact .inl ⟨.inl rfl, rfl, hdel.after_pop hpath1 hlen hcache hshape⟩
    · simp only [h1, ite_false, bind_ok, uncurry_apply_pair, lift, spec_ok]
      exact .inl ⟨.inl rfl, rfl, (hmulti h1).after_pop hpath1 hlen hcache hshape⟩

theorem remove_leaf_view {a : Arena} {ac : Cursor} {root base L P0 t sparse}
    (h : LInv a root base L P0 ac t sparse) (hL : ac.path.nibbles.length = L)
    {e : Entry} (hl : ac.stack.val.getLast? = some e) {res : arena.cursor.SeekResult}
    (hout : SeekOut a ac.path.nibbles res e) (hop : res ≠ .Blinded) (key : LeafKey)
    (hcap : a.nodes.val.length + 1 ≤ TAG) :
    arena.ArenaParallelSparseTrie.remove_leaf a ac root key ac.path res none ⦃ r =>
      Removal a ac root base L P0 t sparse key r ⦄ := by
  cases res with
  | Blinded => exact absurd rfl hop
  | RevealedSubtrie =>
    obtain ⟨s, hn⟩ := hout
    exact absurd rfl ((h.seekok _ _ hn).2.1 s)
  | RevealedLeaf =>
    have hc : Canonical t := by
      rcases h.canon with rfl | hc
      · obtain ⟨s, hs⟩ := h.head_empty hl
        obtain ⟨_, _, _, hn, -⟩ := hout; rw [hs] at hn; cases hn
      · exact hc
    obtain ⟨es, hes⟩ := List.getLast?_eq_some_iff.mp hl
    rcases List.eq_nil_or_concat' es with rfl | ⟨l, p, rfl⟩
    · apply spec_mono (remove_single_spec h hc (by simpa using hes) hout key hcap)
      exact fun _ hh => .inl ⟨.inl hh.1, hh.2⟩
    · exact remove_parent_spec h hc hL (es := l) (p := p) (by simpa using hes) hout key hcap
  | EmptyRoot =>
    unfold arena.ArenaParallelSparseTrie.remove_leaf
    simp only [arena.SubtrieCounterDeltas.Insts.CoreDefaultDefault.default, bind_ok, spec_ok]
    exact .inl ⟨.inr rfl, rfl, delete_miss h hL hl hout (.inl rfl)⟩
  | Diverged =>
    unfold arena.ArenaParallelSparseTrie.remove_leaf
    simp only [arena.SubtrieCounterDeltas.Insts.CoreDefaultDefault.default, bind_ok, spec_ok]
    exact .inl ⟨.inr rfl, rfl, delete_miss h hL hl hout (.inr (.inl rfl))⟩
  | NoChild x =>
    unfold arena.ArenaParallelSparseTrie.remove_leaf
    simp only [arena.SubtrieCounterDeltas.Insts.CoreDefaultDefault.default, bind_ok, spec_ok]
    exact .inl ⟨.inr rfl, rfl, delete_miss h hL hl hout (.inr (.inr ⟨x, rfl⟩))⟩

theorem LInv.not_waiting {a root base L P0 ac t} (h : LInv a root base L P0 ac t)
    {P key req} (hw : Waiting a root P0 P key req) : False := by
  obtain ⟨_, ⟨_, ht⟩, hblock⟩ := hw
  obtain ⟨_, ht'⟩ := h.den
  rw [subtreeAt_det ht ht'] at hblock
  exact hblock.not_full h.canon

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
      Deleted a root ac base L P0 t r.2.1 r.2.2.1 r.2.2.2.1 ⦄ := by
  apply spec_mono (remove_leaf_view h hL hl hout (h.result hL hl hout).1 key hcap)
  rintro r (hr | ⟨_, _, -, -, hw⟩)
  · exact hr
  · exact absurd hw h.not_waiting

end reth_trie_sparse.spec
