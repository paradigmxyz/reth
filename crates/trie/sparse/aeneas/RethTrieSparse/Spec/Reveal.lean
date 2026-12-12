import RethTrieSparse.Spec.Hydrate

/-! # Revealing a single child in the extracted arena -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- The direct edge at an abstract branch nibble. -/
def EdgeAt (a : Arena) (j : Idx) (x : Fin 16) (c : Child) : Prop :=
  ∃ B, nodesView a j.val = some (.Branch B) ∧ (maskOf B).testBit x.val = true ∧
    (childrenOf B)[rank (maskOf B) x.val]? = some c

structure Opened (a : Arena) (σ : Image) (b : Arena) (τ : Image) : Prop where
  sound : Sound b τ
  grows : Opens a σ b τ
  layout : Retains a b
  size : b.nodes.val.length ≤ a.nodes.val.length + 2
  bound : b.blinded.val.length ≤ a.blinded.val.length + 16

theorem Opened.refl {a σ} (h : Sound a σ) : Opened a σ a σ :=
  ⟨h, (Grows.refl _ _).opens, .refl _, by omega, by omega⟩

theorem BranchImage.get {a σ B ts} (h : BranchImage a σ B ts) {x : Fin 16} {c : Child}
    (hb : (maskOf B).testBit x.val = true) (hd : (childrenOf B)[rank (maskOf B) x.val]? = some c) :
    ∃ t, ts[x.val]? = some t ∧ Target a σ c t := by
  obtain ⟨_, t, hc, ht, hx⟩ := h.atBit _ x.isLt hb
  rw [hd] at hc; cases hc
  exact ⟨t, ht, hx⟩

theorem HasPartner.state {n q} (h : HasPartner n q) (s : State) : HasPartner (withState n s) q := by
  intro u hu
  obtain ⟨k, j, st, rfl⟩ := h _ hu
  exact ⟨_, _, s, rfl⟩

/-- Rewrite one blinded branch slot to point at a newly allocated child, then release
the old handle. This is also used when the branch lies under a compressed extension. -/
theorem redirect_release {a σ b τ} (hs : Sound b τ) (hg : Grows a σ b τ)
    {i j : Idx} {n B ts} {x : Fin 16} {c : Child} {t r}
    (hn : nodesView a i.val = some n) (hj : branchIdxOf n i = some j)
    (hB : nodesView a j.val = some (.Branch B)) (he : σ j.val = .branch ts)
    (hb : (maskOf B).testBit x.val = true) (hd : (childrenOf B)[rank (maskOf B) x.val]? = some c)
    (ht : TAG ≤ c.val) (hx : ts[x.val]? = some t)
    (hr : blindedView a (c.val - TAG) = some r) (href : MatchesRef r t)
    (z : Idx) (hz : z.val < TAG) {m} (hm : nodesView b z.val = some m) (hzt : τ z.val = t)
    (keep : Retains a b) (free : Unlinked a b z.val) (cached : ∃ ep, stateOf m = some (.Cached r ep))
    (d : arena.branch_child_idx.BranchChildIdx) (hdv : d.val = rank (maskOf B) x.val) :
    ∃ (back : BranchData → Arena) (put : Child → ChildVec) (v : Arena),
      arena.branch_data_mut b i = ok (B, back) ∧
      smallvec.SmallVec.Insts.CoreOpsIndexIndexMutBranchChildIdxClause0_Item.index_mut
        (Array.Insts.SmallvecArray arena.node_arena.BranchChild 16#usize) B.children d = ok (c, put) ∧
      arena.node_arena.NodeArena.take_blinded (back { B with children := put z }) c = ok (r, v) ∧
      Sound v τ ∧ Opens b τ v τ ∧ Retains a v ∧ EdgeAt v j x z ∧ nodesView v z.val = some m ∧
        v.nodes.val.length = b.nodes.val.length ∧ v.blinded.val.length = b.blinded.val.length := by
  obtain ⟨hB', hτ⟩ := hg.nodes _ _ hB
  obtain ⟨bk, hbk, hpost⟩ := branch_write (i := i) (j := j) (hg.nodes _ _ hn).1 hj hB'
  obtain ⟨put, hp, hset⟩ := dense_write B.children d c (by rw [hdv]; exact hd)
  have hpz : (put z).items.val = (childrenOf B).set (rank (maskOf B) x.val) z := by
    rw [hset, hdv]; rfl
  obtain ⟨hw, hv, hbl, hl, hbl'⟩ := hpost { B with children := put z } hs.wf
  have htar : Target b τ z t := by
    rw [Target, ite_eq_right (Nat.not_le.mpr hz)]
    exact ⟨⟨_, hm⟩, hzt, href.1⟩
  obtain ⟨hs', hop, hfree⟩ := hs.redirect hB' (hτ.trans he) hd ht hb hx htar hz hpz hw hv hbl
  obtain ⟨v, hv', hfinal, hvv, hsize, hbound⟩ := hs'.release ht (by rw [hbl]; exact hg.blind _ _ hr) hfree
  obtain ⟨ep, hcache⟩ := cached
  have layout := keep.branch hfinal hB' (hvv.trans hv) hpz free hz ⟨m, r, ep, hm, hcache⟩
  refine ⟨bk, put, v, hbk, hp, hv', hfinal, hop.trans (.nodes hvv _), layout, ?_, ?_,
    by rw [hsize, hl], by rw [hbound, hbl']⟩
  · refine ⟨{ B with children := put z }, by rw [hvv, hv, Function.update_self], hb, ?_⟩
    change (put z).items.val[rank (maskOf B) x.val]? = _
    rw [hpz, List.getElem?_set_self (List.getElem?_eq_some_iff.mp hd).1]
  · have hne : z.val ≠ j.val := by
      intro eq
      rw [eq, hτ, he] at hzt
      have hh := height_le_heightList (List.mem_of_getElem? hx)
      rw [← hzt, height] at hh
      omega
    rw [hvv, hv, Function.update_of_ne hne, hm]


set_option maxHeartbeats 1200000 in
/-- On a branch hit the result points to the newly revealed node. The path through
the parent, the node's cached reference and the other side-table owners all survive. -/
theorem reveal_branch (a : Arena) {σ} (h : Sound a σ) (ac : Cursor) (p : ProofNode) (q : Option ProofNode)
    {e n} {j : Idx} {B ts} {x : Fin 16} {c : Child} {t}
    (hpath : ac.path = p.path) (hl : ac.stack.val.getLast? = some e)
    (hn : nodesView a e.index.val = some n) (hj : branchIdxOf n e.index = some j)
    (hB : nodesView a j.val = some (.Branch B)) (he : σ j.val = .branch ts)
    (hpre : (p.path.nibbles.drop e.path_len.val).take (shortKeyOf n).length = shortKeyOf n)
    (hget : p.path.nibbles[e.path_len.val + (shortKeyOf n).length]? = some x)
    (hb : (maskOf B).testBit x.val = true) (hd : (childrenOf B)[rank (maskOf B) x.val]? = some c)
    (ht : TAG ≤ c.val) (hx : ts[x.val]? = some t) (hp : Paired p q t)
    (cap : a.nodes.val.length + 2 ≤ TAG) (room : a.blinded.val.length + 16 ≤ TAG) :
    arena.ArenaParallelSparseTrie.reveal_node a ac p q .Blinded ⦃ y =>
      ∃ τ z m, Opened a σ y.2.1 τ ∧ y.1 = some z ∧ EdgeAt y.2.1 j x z ∧ z.val < TAG ∧
        nodesView y.2.1 z.val = some m ∧ τ z.val = t ∧ HasPartner m q ⦄ := by
  obtain ⟨_, heq, hslots⟩ := h.real.branch hB
  rw [he] at heq; cases heq
  obtain ⟨_, ht', htar⟩ := hslots.get hb hd
  rw [hx] at ht'; cases ht'
  rw [Target, ite_eq_left ht] at htar
  obtain ⟨r, hr, href⟩ := htar
  obtain ⟨path, hlogical, hepath⟩ := logical_path a ac hl hn (by rw [hpath]; exact hpre)
    (by rw [hpath]; exact (List.getElem?_eq_some_iff.mp hget).1.le) (branchIdxOf_kind hj)
  rw [hpath] at hepath
  obtain ⟨l, hlen, hnib⟩ := path_nibble hepath hget
  obtain ⟨d, hnew, hdv⟩ := dense_pos hb
  have hidx := smallvec_index_spec B.children d c (by rw [hdv]; exact hd)
  have hread := branch_data_spec _ _ _ _ _ hn hj hB
  have hrl := impl_blinded_spec a c r ht hr
  obtain ⟨⟨m, b⟩, hdecode, partner, τ, built⟩ :=
    spec_to_ok (from_proof_node_spec a h p q hp room (by omega))
  dsimp only at partner built
  obtain ⟨z, u, putState, ρ, hins, hstate, hsound, hg, hkeep, hfree, hz, hm, hzt, hsize, hbound⟩ :=
    built.install href cap traits.TrieNodeEpoch.UNMODIFIED
  obtain ⟨bk, put, v, hbk, hput, htake, hv, ho, hret, hedge, hm', hl', hb'⟩ :=
    redirect_release hsound hg hn hj hB he hb hd ht hx hr href z hz hm hzt hkeep hfree
      ⟨_, (built.image.with_state _).2⟩ d hdv
  have hv' : Opened a σ v ρ := ⟨hv, hg.opens.trans ho, hret, hl'.le.trans hsize, hb'.le.trans hbound⟩
  rw [arena.ArenaParallelSparseTrie.reveal_node]
  simp only [cursor_head_spec ac e hl, bind_ok, core.option.Option.expect, Result.ofOption, index_spec a _ _ hn]
  have hk : (∃ B, n = .Branch B) ∨ ∃ k j s, n = .Extension k (.Revealed j) s := by
    rcases branchIdxOf_kind hj with h | ⟨k, ch, s, rfl⟩
    · exact .inl h
    · cases ch <;> first | contradiction | exact .inr ⟨_, _, _, rfl⟩
  rcases hk with ⟨_, rfl⟩ | ⟨_, _, _, rfl⟩
  all_goals
    simp only [hlogical, hlen, hnib, hread, hnew,
      hidx, is_blinded_spec, ht, decide_true, ↓reduceIte, bind_ok,
      hrl, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone,
      reth_trie_common.trie.ProofTrieNode.empty, core.mem.replace, hdecode, uncurry_apply_pair, hins, hstate,
      revealed_spec _ hz, hbk, hput, htake, spec_ok]
    exact ⟨ρ, z, _, hv', rfl, hedge, hz, hm', hzt, partner.state _⟩


/-- At the end of a blinded extension, the branch proof receives the stored
reference. The extension's own state and epoch are not changed. -/
theorem reveal_extension (a : Arena) {σ} (h : Sound a σ) (ac : Cursor) (p : ProofNode) (q : Option ProofNode)
    {e k r s B ts} (hpath : ac.path = p.path) (hl : ac.stack.val.getLast? = some e)
    (hn : nodesView a e.index.val = some (.Extension k (.Blinded r) s))
    (hpre : (p.path.nibbles.drop e.path_len.val).take k.nibbles.length = k.nibbles)
    (hdepth : p.path.nibbles.length = e.path_len.val + k.nibbles.length)
    (he : σ e.index.val = .ext k.nibbles (.branch ts))
    (hp : p.node = .Branch B) (hb : BranchProof B ts)
    (cap : a.nodes.val.length + 2 ≤ TAG) (room : a.blinded.val.length + 16 ≤ TAG) :
    arena.ArenaParallelSparseTrie.reveal_node a ac p q .Blinded ⦃ y =>
      ∃ τ j, Opened a σ y.2.1 τ ∧ y.1 = none ∧
        nodesView y.2.1 e.index.val = some (.Extension k (.Revealed j) s) ∧ τ j.val = .branch ts ⦄ := by
  obtain ⟨_, heq, href⟩ := h.real.blind hn
  rw [he] at heq; cases heq
  have hk := ((h.real.seek _ _ hn).2.2.1 _ _ _ rfl).1
  obtain ⟨path, hlogical, hepath⟩ := logical_path a ac hl hn (by rw [hpath]; exact hpre)
    (by rw [hpath, hdepth]; exact le_rfl) (.inr ⟨_, _, _, rfl⟩)
  have heqpath : path.nibbles = p.path.nibbles := by
    simp only [hpath, shortKeyOf, ← hdepth, List.take_length] at hepath
    exact hepath
  obtain ⟨⟨n, b⟩, hdecode, B', hn', built, hlen⟩ := spec_to_ok (decode_branch a h p hp hb room)
  dsimp only at hn' built hlen
  subst n
  let state : State := .Cached r traits.TrieNodeEpoch.UNMODIFIED
  obtain ⟨her, hst⟩ := built.image.with_state state
  obtain ⟨z, u, τ, hins, hu, hg, hfree, hz, ht, -, hl', hb'⟩ :=
    built.sound.allocate (built.image.erase_eq her) (built.fresh.erase_eq her)
      (fits_cached hst href) (by rw [hlen]; omega)
  have hnew := insert_view built.sound.wf (built.image.erase_eq her).occupied (by rw [hlen]; omega) hins
  obtain ⟨hkeep, hlink⟩ := (built.loose.erase_eq her).place built.sound.real.seek hu hfree hnew
  have grow := built.grows.trans hg
  obtain ⟨hn', ht'⟩ := grow.nodes _ _ hn
  obtain ⟨put, hput, hpost⟩ := index_mut_spec u e.index _ hn'
  let m : Node := .Extension k (.Revealed z) s
  obtain ⟨hw, hv, hbl⟩ := hpost m rfl hu.wf
  obtain ⟨hs, hblind⟩ := index_mut_sizes _ _ _ hn' _ _ hput m
  have him : NodeImage u τ m (τ e.index.val) := by
    rw [ht', he, ← ht]
    exact .ext _ _ _ hk ⟨_, hz⟩
  obtain ⟨hsound, ho⟩ := hu.fill hw hn' hv hbl (.ext _ _ _ _) him (hu.real _ _ hn').2
  have hres : Opened a σ (put m) τ := by
    refine ⟨hsound, grow.opens.trans ho, hkeep.ext hsound hn' hv hlink, ?_, ?_⟩
    · rw [hs]; rw [hlen] at hl'; omega
    · rw [hblind, hb']; exact built.bound
  have hdec : arena.nodes.ArenaSparseNode.from_proof_node a { p with node := .Branch B } none =
      ok (.Branch B', b) := by rw [← hp]; exact hdecode
  have hstate := state_mut_revealed built.image built.state
  have hne : core.cmp.PartialEq.ne.trait_default nybbles.nibbles.Nibbles.Insts.CoreCmpPartialEqNibbles
      p.path path = ok false := by
    simp [core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default,
      nybbles.nibbles.Nibbles.Insts.CoreCmpPartialEqNibbles.eq, heqpath]
  unfold state at hins
  simp only [arena.ArenaParallelSparseTrie.reveal_node, cursor_head_spec ac e hl, bind_ok, core.option.Option.expect,
    Result.ofOption, index_spec a _ _ hn, hlogical, hne, Bool.false_eq_true, ↓reduceIte, hp, uncurry_apply_pair,
    alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, reth_trie_common.trie.ProofTrieNode.empty,
    core.mem.replace, hdec, hstate, hins, hput, spec_ok]
  exact ⟨τ, z, hres, trivial, by rw [hv, Function.update_self], ht⟩

end reth_trie_sparse.spec
