import RethTrieSparse.Spec.CopyFinish

/-! # Termination and correctness of the extracted pruning loop -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

abbrev Stack := alloc.vec.Vec Frame

/- This is the transition of the generated loop body. The ghost job list is
not an input to the model; it supplies the decreasing natural-number measure. -/
set_option maxHeartbeats 1600000 in
theorem prune_step {A σ root cutoff newRoot a b ρ m κ us u}
    (ha : Input A σ root) (h : Copying A σ root cutoff newRoot a b ρ m κ (us ++ [u]))
    (num : U64) (st : Stack) (hst : st.val = (us ++ [u]).map Job.frame) :
    ∃ (a' b' : Arena) (m' : Marks) (num' : U64) (st' : Stack) (η : Origin) (κ' : Owners) (vs : List Job),
      arena.ArenaSparseSubtrie.prune_loop.body cutoff a b m num st =
        ok (.cont (a', b', m', num', st')) ∧
      st'.val = vs.map Job.frame ∧ Copying A σ root cutoff newRoot a' b' η m' κ' vs ∧
      budget a' vs < budget a (us ++ [u]) := by
  have hst' : st.slice.val = us.map Job.frame ++ [u.frame] := by
    change st.val = _; rw [hst]; simp
  obtain ⟨back, hback, hbs⟩ := last_mut_concat _ _ _ hst'
  have hframe := h.stack.frames u (by simp)
  unfold arena.ArenaSparseSubtrie.prune_loop.body
  simp only [lift, alloc.vec.Vec.deref_mut, bind_ok, uncurry_apply_pair, hback]
  by_cases hd : u.pos = (setBits u.mask).length
  · have hnone := next_none hframe hd
    let popped : Stack := ⟨back (some u.frame)⟩
    obtain ⟨st', hpop, hlen⟩ := vec_pop_concat popped _ _ (hbs u.frame)
    obtain ⟨h', hdec⟩ := h.pop hd
    unfold popped at hpop
    exact ⟨a, b, m, num, st', ρ, κ, us,
      by simp only [hnone, bind_ok, uncurry_apply_pair, hpop], hlen, h', hdec⟩
  have hlt : u.pos < (setBits u.mask).length := lt_of_le_of_ne hframe.progress.le hd
  obtain ⟨v, i, x, c, n, B, hnext, step, hv, hi, hat, hg, hr, hb⟩ := next_some hframe hlt
  have visit : Visit b σ ρ u v i x c n B := ⟨hlt, step, hv, hi, hat, hg, hr, hb⟩
  let st1 : Stack := ⟨back (some v.frame)⟩
  have hs1 : st1.val = (us ++ [v]).map Job.frame := by simp only [List.map_append, List.map_cons, List.map_nil]; exact hbs _
  simp only [hnext, bind_ok, uncurry_apply_pair, revealed_index_spec]
  by_cases htag : TAG ≤ c.val
  · obtain ⟨m', hmark, h', hdec⟩ := h.hidden ha visit htag
    exact ⟨a, b, m', num, st1, ρ, κ, us ++ [v],
      by simp only [htag, ↓reduceIte, hmark, bind_ok]; rfl, hs1, h', hdec⟩
  have hlow := Nat.lt_of_not_le htag
  obtain ⟨path, node, r, ep, hpath, hn, hs, hread, hdet, hlen⟩ := h.read ha visit hlow
  simp only [htag, ↓reduceIte, hpath, bind_ok, hread, traits.TrieNodeEpoch.should_prune]
  by_cases hcut : ep < cutoff
  · obtain ⟨z, b1, marks, write, put, a1, a', κ', hin, hmark, hwrite, hput, hdrain, hchild, h', hdec⟩ :=
      h.prune ha visit hlow hn hs hcut hdet
    refine ⟨a', write { B with children := put z }, marks, num, st1, ρ, κ', us ++ [v], ?_, hs1, h', hdec⟩
    simp only [hcut, decide_true, ↓reduceIte, index_spec a _ _ hn, bind_ok, uncurry_apply_pair,
      alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, hin, hmark, hwrite, hput, hdrain, extension_child_spec]
    cases he : extSlot node <;> rw [he] at hchild
    · subst a'; rfl
    · obtain ⟨_, he'⟩ := hchild
      simp only [he', bind_ok, uncurry_apply_pair]; rfl
  · obtain ⟨z, d, a', o, num', more, η, write, put, hmove, hprep, hmap, hrev, hwrite, hput, h', hdec⟩ :=
      h.keep ha visit hlow hn hs hcut hdet path hlen num
    simp only [hcut, decide_false, Bool.false_eq_true, ↓reduceIte, hmove, bind_ok, uncurry_apply_pair, hprep]
    cases o with
    | none =>
      refine ⟨a', _, m, num', st1, η, κ, (us ++ [v]) ++ more, ?_, ?_, h', hdec⟩
      · simp only [bind_ok, hrev, uncurry_apply_pair, hwrite, hput]; rfl
      · rw [List.map_append, hmap]; simpa using hs1
    | some frame =>
      have hcap : st1.val.length < U32.max := by
        rw [hs1, List.length_map, List.length_append, List.length_singleton]
        have hl := h.stack.length
        rw [List.length_append, List.length_singleton] at hl
        have hlim := h.layout.wf.nodes_le
        simp [U32.max, U32.numBits]; omega
      obtain ⟨st', hpush, hss⟩ := push_ex st1 frame hcap
      unfold st1 at hpush
      refine ⟨a', _, m, num', st', η, κ, (us ++ [v]) ++ more, ?_, ?_, h', hdec⟩
      · simp only [hpush, bind_ok, hrev, uncurry_apply_pair, hwrite, hput]
      · simp only [hss, hs1, List.map_append, hmap, Option.toList_some]


/-- Termination uses the annotated stack, not a special fuel parameter in Rust.
Draining a node can create at most 17 units of work. All other steps consume
a slot of a frame or pop the frame. -/
theorem prune_loop_spec {A σ root cutoff newRoot a b ρ m κ us} (ha : Input A σ root)
    (h : Copying A σ root cutoff newRoot a b ρ m κ us)
    (num : U64) (st : Stack) (hst : st.val = us.map Job.frame) :
    arena.ArenaSparseSubtrie.prune_loop a cutoff b m num st ⦃ r =>
      ∃ s η owners, Copying A σ root cutoff newRoot s r.1 η r.2.1 owners [] ⦄ := by
  suffices ∀ fuel, budget a us ≤ fuel →
      arena.ArenaSparseSubtrie.prune_loop a cutoff b m num st ⦃ r =>
        ∃ s η owners, Copying A σ root cutoff newRoot s r.1 η r.2.1 owners [] ⦄ from
    this _ (le_refl _)
  intro fuel
  induction fuel using Nat.strong_induction_on generalizing a b m num st ρ κ us with
  | ind fuel ih =>
    intro hle
    unfold arena.ArenaSparseSubtrie.prune_loop
    rw [loop.eq_1]
    dsimp only
    rcases List.eq_nil_or_concat us with hnil | ⟨prev, u, hlast⟩
    · subst us
      obtain ⟨bk, he, _⟩ := last_mut_nil st.slice hst
      simp only [arena.ArenaSparseSubtrie.prune_loop.body, lift, alloc.vec.Vec.deref_mut, bind_ok,
        uncurry_apply_pair, he, spec_ok]
      exact ⟨a, ρ, κ, h⟩
    · rw [List.concat_eq_append] at hlast
      subst us
      obtain ⟨a', b', m', num', st', η, owners, vs, he, hs, h', hdec⟩ := prune_step ha h num st hst
      rw [he, bind_ok]
      exact ih _ (lt_of_lt_of_le hdec hle) h' num' st' hs le_rfl

theorem Source.start {A a} (h : SeekOK A) (hw : Wf a) (hv : nodesView a = nodesView A) : Source A a := by
  refine ⟨hw, fun _ _ hn => by rwa [hv] at hn, ?_⟩
  rintro i j _ (⟨k, z, s, hn, rfl⟩ | ⟨B, z, hB, hm, ht, rfl⟩)
  · obtain ⟨_, hb⟩ := ((h _ _ hn).2.2.1 _ _ _ rfl).2 z rfl
    exact ⟨_, by rw [hv]; exact hb⟩
  · rw [Live, hv]
    exact ((h _ _ hB).2.2.2 B rfl).2 _ hm ht

theorem initial_table {A σ root} (input : Input A σ root) (n : Usize)
    (room : A.blinded.val.length + occupied A ≤ TAG) :
    ∃ empty m b a κ,
      arena.node_arena.NodeArena.with_capacity n = ok empty ∧
      arena.node_arena.NodeArena.adopt_blinded empty A = ok (m, b, a) ∧
      Layout A a b id ∧ Table A b m κ ∧ (∀ i, nodesView b i = none) ∧ nodesView a = nodesView A := by
  obtain ⟨empty, he, hw, hempty, _⟩ := with_capacity_spec n
  have hlen : empty.nodes.val.length = 0 := by
    simp [arena.node_arena.NodeArena.with_capacity, arena.node_arena.NodeArena.new,
      alloc.vec.Vec.with_capacity] at he
    subst empty; rfl
  obtain ⟨m, b, a, hadopt, hw', hw0, hb, _, hn, _, hbl, hf, hm, hl⟩ := adopt_blinded_spec _ _ hw input.sound.wf
  have ha : nodesView a = nodesView A := by unfold nodesView; rw [hn]
  have hd : nodesView b = nodesView empty := by unfold nodesView; rw [hb]
  have hnil : ∀ i, nodesView b i = none := by rw [hd, hempty]; simp
  have hzero : b.nodes.val.length = 0 := by rw [hb, hlen]
  have hside : blindedView b = blindedView A := by unfold blindedView; rw [hbl, hf]
  have hcount := occupied_eq ha
  obtain ⟨κ, hreg⟩ := register input.sound.own
  refine ⟨empty, m, b, a, κ, he, hadopt, ⟨Source.start input.forest.seek hw0 ha, hw', ?_, ?_, ?_, ?_, ?_, room⟩,
    ⟨by rw [BlindedLe, hside]; simp, hreg, hl, fun i hi => absurd hi (hm i)⟩, hnil, ha⟩
  · intro i hi; omega
  · exact ⟨fun i hi => absurd (hnil i) (live_iff.mp hi), fun i _ hi => absurd (hnil i) (live_iff.mp hi)⟩
  · intro i v hv; rw [hnil] at hv; contradiction
  · omega
  · rw [hbl, hcount]

theorem Rows.after_root {A σ root t a a' b ρ m κ us n} (h : Rows A t a b ρ m κ us)
    (ha : Input A σ root) (src : Source A a) (hp : Pulled A a a' root n) : Rows A t a' b ρ m κ us := by
  intro i k c hc
  rcases h _ _ _ hc with ⟨ht, hA, hl⟩ | h
  · refine .inl ⟨ht, hA, ?_⟩
    intro hlt
    have hne : c.val ≠ root.val := fun he => ha.forest.free _ (he ▸ ref_child hA hlt)
    obtain ⟨_, hn, _, rfl, hget⟩ := hA
    exact hp.not_child src hn (List.mem_of_getElem? hget) hlt (hl hlt) hne ha.forest.uniq
  · exact .inr h

theorem seed_stack (o : Option Frame) :
    ∃ st, (match o with
       | none => ok (alloc.vec.Vec.new Frame)
       | some frame => alloc.vec.Vec.push (alloc.vec.Vec.new Frame) frame) = ok st ∧ st.val = o.toList := by
  cases o with
  | none => exact ⟨_, rfl, rfl⟩
  | some frame =>
    obtain ⟨v, he, hv⟩ := push_ex (alloc.vec.Vec.new Frame) frame (by simp [U32.max, U32.numBits])
    exact ⟨v, he, hv⟩


theorem seed_copy {A σ root a b m κ} (h : Layout A a b id) (htab : Table A b m κ)
    (ha : Input A σ root) (cutoff : Epoch) (empty : ∀ i, nodesView b i = none)
    (hv : nodesView a = nodesView A) (ho : Live A root.val) (path : Nibs)
    (ht : path.nibbles.length + height (σ root.val) ≤ 64) :
    ∃ (z : Idx) (d a' : Arena) (o : Option Frame) (num : U64) (st : Stack) (ρ : Origin) (us : List Job),
      arena.move_node b a root = ok (z, d, a') ∧
      arena.ArenaSparseSubtrie.prune.prepare_retained_node d z path 0#u64 = ok (o, num) ∧
      (match o with
       | none => ok (alloc.vec.Vec.new Frame)
       | some frame => alloc.vec.Vec.push (alloc.vec.Vec.new Frame) frame) = ok st ∧
      st.val = us.map Job.frame ∧ Copying A σ root cutoff z a' d ρ m κ us := by
  obtain ⟨n, hn⟩ := ho
  have hn' : nodesView a root.val = some n := by rw [hv, hn]
  have hd : Detached A a root.val := fun i _ => ha.forest.free i
  obtain ⟨z, d, a', ρ, v, hmove, pl⟩ := move_node_spec h.src ha.forest.seek ha.forest.uniq h.wf h.dense
    h.origins hn' hd (h.cap ha.sound.wf)
  obtain ⟨o, us, hp, he, hprep⟩ := pl.prepare ha.sound.real h.src path 0#u64 ht
  obtain ⟨st, hst, hval⟩ := seed_stack o
  have hrow : Rows A cutoff a b id m κ [] := by
    rintro i k c ⟨n, hi, _⟩; rw [empty] at hi; contradiction
  have rows := (hrow.place h.src pl hprep).after_root ha h.src pl.pull
  exact ⟨z, d, a', o, countLeaf v 0#u64, st, ρ, us, hmove, hp, by cases o <;> exact hst, hval.trans he.symm,
    h.place pl, htab.same pl.blind, hprep.valid, rows, ⟨_, pl.here⟩, pl.root⟩

end pruning
end reth_trie_sparse.spec
