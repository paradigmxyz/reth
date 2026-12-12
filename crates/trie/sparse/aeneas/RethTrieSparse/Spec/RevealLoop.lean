import RethTrieSparse.Spec.ProofPair

/-! # Revealing a complete proof batch -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- The processed prefix consists of visible nodes; the untouched suffix is still
an ordered proof for the same completion. Allocation bounds are per input, including
when two entries were consumed together. -/
structure RevealInv (a : Arena) (σ : Image) (root : Idx) (base : Path) (ps : ProofSlice)
    (b : Arena) (τ : Image) (ac : Cursor) (ys : ProofSlice) (i : Usize) : Prop where
  sound : Sound b τ
  grows : Opens a σ b τ
  layout : Retains a b
  inv : SInv b root base.length ac.path.nibbles ac.stack.val
  prefixEq : ac.path.nibbles.take base.length = base
  le : i.val ≤ ys.val.length
  len : ys.val.length = ps.val.length
  size : b.nodes.val.length ≤ a.nodes.val.length + 2 * i.val
  bound : b.blinded.val.length ≤ a.blinded.val.length + 16 * i.val
  seen : ∃ done, ps.val = done ++ ys.val.drop i.val ∧ ∀ p ∈ done, Visible b root (relative base p)
  rest : Proofs b root base (σ root.val) (ys.val.drop i.val)

theorem Proofs.opens {a σ b τ root base t ps} (h : Proofs a root base t ps) (hg : Opens a σ b τ) :
    Proofs b root base t ps :=
  Proofs.advance (ps := []) (by simpa using h) hg (by simp)

theorem RevealInv.next {a σ root base ps b τ ac ys i} (h : RevealInv a σ root base ps b τ ac ys i)
    {d : Arena} {ν} {c : Cursor} {p : ProofNode} {q xs} {k : Usize}
    (hopen : Opens b τ d ν) (hkeep : Retains b d) (hinv : SInv d root base.length p.path.nibbles c.stack.val) (hp : c.path = p.path)
    (hbase : p.path.nibbles.take base.length = base)
    (hl : d.nodes.val.length ≤ b.nodes.val.length + 2) (hb : d.blinded.val.length ≤ b.blinded.val.length + 16)
    (hs : Sound d ν) (hsel : Selected ys i p xs q) (hk : k.val = i.val + 1 + q.toList.length) (v : ProofNode)
    (hvis : ∀ z ∈ p :: q.toList, Visible d root (relative base z)) :
    RevealInv a σ root base ps d ν c (xs.set i v) k := by
  obtain ⟨hi, hle, hlen, hd, hrest⟩ := hsel.advance hk v h.rest hopen hvis
  refine ⟨hs, h.grows.trans hopen, h.layout.trans hkeep, by rwa [hp], by rwa [hp], hle, hlen.trans h.len, by have := h.size; omega,
    by have := h.bound; omega, ?_, hrest⟩
  obtain ⟨prev, he, hv⟩ := h.seen
  refine ⟨prev ++ (p :: q.toList), by rw [he, hd, List.append_assoc], ?_⟩
  intro z hz
  rcases List.mem_append.mp hz with hz | hz
  · exact (hv _ hz).opens hopen
  · exact hvis _ hz

structure Revealed (a : Arena) (σ : Image) (root : Idx) (base : Path) (ps : ProofSlice)
    (b : Arena) (τ : Image) : Prop where
  sound : Sound b τ
  grows : Opens a σ b τ
  layout : Retains a b
  size : b.nodes.val.length ≤ a.nodes.val.length + 2 * ps.val.length
  bound : b.blinded.val.length ≤ a.blinded.val.length + 16 * ps.val.length
  seen : ∀ p ∈ ps.val, Visible b root (relative base p)

theorem RevealInv.finish {a σ root base ps b τ ac ys i} (h : RevealInv a σ root base ps b τ ac ys i)
    (hi : ¬ i.val < ys.val.length) : Revealed a σ root base ps b τ := by
  have hl := h.len
  have he := h.le
  obtain ⟨prev, hp, hv⟩ := h.seen
  rw [List.drop_eq_nil_of_le (Nat.le_of_not_lt hi), List.append_nil] at hp
  exact ⟨h.sound, h.grows, h.layout, by have := h.size; omega, by have := h.bound; omega, by rwa [hp]⟩

theorem Revealed.same {a σ root base ps b τ d} (h : Revealed a σ root base ps b τ)
    (hs : SameShape b d) (hkeep : Retains b d) (hd : Sound d τ) : Revealed a σ root base ps d τ :=
  ⟨hd, h.grows.trans (.same hs _), h.layout.trans hkeep, by rw [hs.length]; exact h.size, by rw [hs.2.2.1]; exact h.bound,
    fun p hp => (h.seen _ hp).opens (.same hs τ)⟩

set_option maxHeartbeats 1400000 in
theorem reveal_nodes_loop_spec (a : Arena) {σ} (h : Sound a σ) (root : Idx)
    (ho : ∃ n, nodesView a root.val = some n) (hc : Canonical (σ root.val))
    (base : Path) (ht : base.length + height (σ root.val) ≤ 64)
    (ps : ProofSlice) (hp : Proofs a root base (σ root.val) ps.val)
    (cap : a.nodes.val.length + 2 * ps.val.length ≤ TAG) (room : a.blinded.val.length + 16 * ps.val.length ≤ TAG)
    (ac : Cursor) (hi : SInv a root base.length ac.path.nibbles ac.stack.val)
    (hbase : ac.path.nibbles.take base.length = base) (num : U64) :
    arena.ArenaSparseSubtrie.reveal_nodes_loop a ac num ps 0#usize ⦃ y =>
      ∃ τ, Revealed a σ root base ps y.1 τ ∧ SInv y.1 root base.length y.2.1.path.nibbles y.2.1.stack.val ⦄ := by
  unfold arena.ArenaSparseSubtrie.reveal_nodes_loop
  apply loop.spec_decr_nat (fun x => ps.val.length - x.2.2.2.2.val)
    (fun x => ∃ τ, RevealInv a σ root base ps x.1 τ x.2.1 x.2.2.2.1 x.2.2.2.2)
  · rintro ⟨b, c, count, ys, i⟩ ⟨τ, loopInv⟩
    dsimp only at loopInv ⊢
    unfold arena.ArenaSparseSubtrie.reveal_nodes_loop.body
    dsimp only
    by_cases hlt : i.val < ys.val.length
    · rw [ite_eq_left (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), slice_index_ok _ _ hlt, bind_ok]
      generalize he : ys.val[i.val] = p
      have hget := List.getElem?_eq_getElem hlt
      rw [he] at hget
      have hrest := loopInv.rest
      rw [List.drop_eq_getElem_cons hlt, he] at hrest
      have hvalid := hrest.valid _ (.head _)
      have hcm := commonPrefix_ge _ _ _ loopInv.inv.base_le hvalid.depth
        (loopInv.prefixEq.trans hvalid.prefixEq.symm)
      apply spec_bind (seek_spec b loopInv.sound.wf loopInv.sound.real.seek root _ c p.path loopInv.inv hcm)
      rintro ⟨res, c', d⟩ ⟨-, -, hshape, hsinv, hpath, hmoves, e, hl, hout⟩
      dsimp only at hshape hsinv hpath hmoves hl hout ⊢
      have hd := hmoves.sound loopInv.sound
      have hop := Opens.same hshape τ
      obtain ⟨_, hn⟩ := ho
      have hroot := (loopInv.grows.occ _ _ hn).2
      have hcan : Canonical (τ root.val) := hroot.symm ▸ hc
      have hproofs := hrest.opens hop
      rw [← hroot] at hproofs
      obtain ⟨flag, xs, q, hflag, hxs, hsel, hopt⟩ := select_spec hget hvalid ht res
      obtain ⟨u, k, hu, hnext, hk⟩ := hsel.next
      have hpair : ∀ v, q = some v → res = .Blinded ∧ v ∈ ys.val.drop (i.val + 1) ∧ Adjacent p v := by
        intro v hv
        have htail := hsel.tailEq
        rw [List.drop_eq_getElem_cons hlt, he, hv] at htail
        simp only [Option.toList_some, List.cons_append, List.nil_append, List.cons.injEq] at htail
        exact ⟨hopt _ hv, by rw [htail.2]; exact .head _, hsel.pair _ hv⟩
      have hlen := loopInv.len
      have cap' : d.nodes.val.length + 2 ≤ TAG := by rw [hshape.length]; have := loopInv.size; omega
      have room' : d.blinded.val.length + 16 ≤ TAG := by rw [hshape.2.2.1]; have := loopInv.bound; omega
      simp only [uncurry_apply_pair]
      conv => lhs; arg 1; equals (ok flag) => cases res <;> exact hflag
      rw [bind_ok]
      conv => lhs; arg 1; equals (ok (xs, q)) => exact hxs
      rw [bind_ok]
      simp only [uncurry_apply_pair, hu, bind_ok]
      rw [show (lift (core.convert.num.FromUsizeBool.from (core.option.Option.is_some q)) : Result Usize) =
          ok _ from rfl, bind_ok, hnext, bind_ok, slice_mut_hit _ _ hsel.headEq, bind_ok]
      simp only [uncurry_apply_pair]
      apply spec_bind (reveal_node_spec hd hcan hproofs hpath hsinv hl hout hpair cap' room')
      rintro ⟨oi, z, val⟩ ⟨hread, ⟨ν, hz⟩, hvis⟩
      dsimp only at hread hz hvis ⊢
      obtain ⟨isLeaf, htest⟩ := leaf_counter_read z oi hread
      have hI := loopInv.next (hop.trans hz.grows) (hmoves.retains.trans hz.layout)
        (hz.grows.stack hsinv) hpath hvalid.prefixEq
        (by rw [← hshape.length]; exact hz.size) (by rw [← hshape.2.2.1]; exact hz.bound)
        hz.sound hsel hk val hvis
      have hdec : ps.val.length - k.val < ps.val.length - i.val := by omega
      cases isLeaf <;> simp only [uncurry_apply_pair, htest, bind_ok, Bool.false_eq_true, ↓reduceIte,
        lift, spec_ok] <;> exact ⟨⟨ν, hI⟩, hdec⟩
    · rw [ite_eq_right (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), spec_ok]
      exact ⟨τ, loopInv.finish hlt, loopInv.inv⟩
  · exact ⟨σ, h, (Grows.refl _ _).opens, .refl _, hi, hbase, Nat.zero_le _, rfl, by simp, by simp,
      ⟨[], by simp, by simp⟩, by simpa using hp⟩


/-- A canonical nonempty completion with enough path space supplies the exact
input to the subtrie hashing pass, even if the arena still contains hidden edges. -/
theorem Realizes.ready {S : Subtrie} {σ : Image} (h : Realizes S.arena σ) (hw : Wf S.arena)
    (ho : ∃ n, nodesView S.arena S.root.val = some n) (hc : Canonical (σ S.root.val))
    (ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64) (hu : S.buffers.updates = none) : SubReady S := by
  obtain ⟨n, hn⟩ := ho
  obtain ⟨v, hv, hh⟩ := h.denotes (i := S.root) hn
  refine ⟨nodesOK_of_hashed h.upper (UpperSim.refl _) (fun _ _ _ hn _ => absurd hn (h.seek.noSub _ _)),
    hw, h.cache, hu, ⟨v, hv, by have := hh.height_le; omega⟩, n, hn, (h.seek _ _ hn).2.1, ?_⟩
  rintro s rfl
  have hi := (h _ _ hn).1
  generalize σ S.root.val = t at hi hc
  cases hi; cases hc

/-- All supplied proof paths become visible. No previously revealed edge disappears,
and the completed subtree at the original root is unchanged. -/
theorem reveal_nodes_spec (S : Subtrie) {σ} (h : Sound S.arena σ)
    (ho : ∃ n, nodesView S.arena S.root.val = some n) (hc : Canonical (σ S.root.val))
    (ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64)
    (ps : ProofSlice) (hp : Proofs S.arena S.root S.path.nibbles (σ S.root.val) ps.val)
    (cap : S.arena.nodes.val.length + 2 * ps.val.length ≤ TAG)
    (room : S.arena.blinded.val.length + 16 * ps.val.length ≤ TAG) :
    arena.ArenaSparseSubtrie.reveal_nodes S ps ⦃ y =>
      let T := y.2.1
      y.1 = .Ok () ∧ T.path = S.path ∧ T.root = S.root ∧ T.buffers.updates = S.buffers.updates ∧
      T.required_proofs = S.required_proofs ∧
      ∃ τ, Revealed S.arena σ S.root S.path.nibbles ps T.arena τ ∧ τ T.root.val = σ S.root.val ∧
        (∃ n, nodesView T.arena T.root.val = some n) ∧ (S.buffers.updates = none → SubReady T) ⦄ := by
  unfold arena.ArenaSparseSubtrie.reveal_nodes
  simp only [core.slice.Slice.is_empty, bind_ok]
  split
  · rename_i hempty
    have hnil : ps.val = [] := by simpa [Slice.length] using hempty
    rw [spec_ok]
    exact ⟨rfl, rfl, rfl, rfl, rfl, σ,
      ⟨h, (Grows.refl _ _).opens, .refl _, by simp, by simp, by simp [hnil]⟩,
      rfl, ho, h.real.ready h.wf ho hc ht⟩
  · obtain ⟨ac, e, hrs, hst, hei, hplen, -, hcp, -⟩ := cursor_reset_spec S.buffers.cursor S.arena S.root S.path
    rw [hrs, bind_ok]
    have hi : SInv S.arena S.root S.path.nibbles.length ac.path.nibbles ac.stack.val := by
      refine ⟨by rw [hst]; trivial, ⟨e, [], hst, hei, hplen⟩, by rw [hcp], fun x hx => ?_⟩
      rw [hst] at hx; simp only [List.mem_singleton] at hx; subst hx; rw [hei]; exact ho
    apply spec_bind (reveal_nodes_loop_spec S.arena h S.root ho hc S.path.nibbles ht ps hp cap room ac hi
      (by rw [hcp]; simp) S.num_leaves)
    rintro ⟨b, c, num, xs⟩ ⟨τ, hrev, hI⟩
    dsimp only at hrev hI ⊢
    simp only [uncurry_apply_pair]
    apply spec_bind (drain_spec b hrev.sound.wf hrev.sound.real.seek S.root _ c hI)
    rintro ⟨c', d⟩ ⟨-, -, -, -, hs, -, hm⟩
    dsimp only at hs hm ⊢
    have hres := hrev.same hs hm.retains (hm.sound hrev.sound)
    obtain ⟨_, hn⟩ := ho
    obtain ⟨ho', he⟩ := hres.grows.occ _ _ hn
    simp only [uncurry_apply_pair, spec_ok]
    refine ⟨trivial, rfl, rfl, rfl, rfl, τ, hres, ?_, ho', ?_⟩
    · exact he
    · intro hu
      refine Realizes.ready (σ := τ) hres.sound.real hres.sound.wf ho' ?_ ?_ ?_
      · change Canonical (τ S.root.val); rwa [he]
      · change S.path.nibbles.length + height (τ S.root.val) ≤ 64; rwa [he]
      · exact hu

/-- **Revealing proofs then hashing gives the same Ethereum root**, and does
not require a serial/parallel equivalence hypothesis for a single arena. -/
theorem reveal_nodes_root (S : Subtrie) {σ} (h : Sound S.arena σ)
    (ho : ∃ n, nodesView S.arena S.root.val = some n) (hc : Canonical (σ S.root.val))
    (hk : KeysLen (σ S.root.val) 64) (hpath : S.path.nibbles = []) (hu : S.buffers.updates = none)
    (ps : ProofSlice) (hp : Proofs S.arena S.root [] (σ S.root.val) ps.val)
    (cap : S.arena.nodes.val.length + 2 * ps.val.length ≤ TAG)
    (room : S.arena.blinded.val.length + 16 * ps.val.length ≤ TAG)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : traits.TrieNodeEpoch) :
    (do
      let (_, T, _) ← arena.ArenaSparseSubtrie.reveal_nodes S ps
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
        ⟨T.arena, T.root, T.buffers, thresholds⟩ epoch) ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie (σ S.root.val).entries) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  have ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64 := by
    rw [hpath, List.length_nil, Nat.zero_add]
    exact height_le_of_keys hc (by rintro ⟨k, v⟩; exact hk k v)
  apply spec_bind (reveal_nodes_spec S h ho hc ht ps (by rwa [hpath]) cap room)
  rintro ⟨_, T, _⟩ ⟨-, -, -, hbuf, -, τ, hr, he, ho', -⟩
  exact root_of_image T hr.sound.wf hr.sound.real ho' (hbuf.trans hu) he (.inr hc) hk thresholds epoch

end reth_trie_sparse.spec
