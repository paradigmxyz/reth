import RethTrieSparse.Spec.CopyLoop

/-! # Pruning a sparse subtrie preserves its Ethereum root -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

/-- A root without a branch or a zero cutoff is left alone. On the copying
path, the returned number is the old arena length minus the packed node count;
the subtraction does not wrap. -/
inductive Outcome (S : Subtrie) (σ : Image) (cutoff : Epoch) : Usize × Subtrie → Prop where
  | skip (why : (∃ n, nodesView S.arena S.root.val = some n ∧ branchIdxOf n S.root = none) ∨
      cutoff = traits.TrieNodeEpoch.UNMODIFIED) : Outcome S σ cutoff (0#usize, S)
  | rebuilt {T : Subtrie} {count : Usize} {ρ : Origin}
      (copy : Copied S.arena σ S.root cutoff T.arena T.root ρ)
      (path : T.path = S.path) (buffers : T.buffers = S.buffers)
      (requests : T.required_proofs = S.required_proofs) (dirty : T.num_dirty_leaves = 0#u64)
      (size : count.val + T.arena.nodes.val.length = S.arena.nodes.val.length - S.arena.free.val.length) :
      Outcome S σ cutoff (count, T)

set_option maxHeartbeats 1000000 in
theorem prune_spec (S : Subtrie) {σ : Image} (h : Input S.arena σ S.root)
    (ho : Live S.arena S.root.val) (ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64)
    (room : S.arena.blinded.val.length + occupied S.arena ≤ TAG) (cutoff : Epoch) :
    arena.ArenaSparseSubtrie.prune S cutoff ⦃ r => Outcome S σ cutoff r ⦄ := by
  obtain ⟨n, hn⟩ := ho
  unfold arena.ArenaSparseSubtrie.prune
  rw [branch_idx_spec _ _ _ hn, bind_ok]
  cases hj : branchIdxOf n S.root with
  | none =>
    simp only [core.option.Option.is_none, Option.isNone_none, ↓reduceIte, spec_ok]
    exact .skip (.inl ⟨_, hn, hj⟩)
  | some j =>
    simp only [core.option.Option.is_none, Option.isNone_some, Bool.false_eq_true, ↓reduceIte,
      traits.TrieNodeEpoch.Insts.CoreCmpPartialEqTrieNodeEpoch.eq, bind_ok]
    by_cases he : cutoff = traits.TrieNodeEpoch.UNMODIFIED
    · simp only [he, decide_true, ↓reduceIte, spec_ok]; exact .skip (.inr rfl)
    rw [ite_eq_right (by simpa using he)]
    obtain ⟨old, hlen, hle, _⟩ := old_count S.arena h.sound.wf
    obtain ⟨old', hlen', heq, _⟩ := len_spec S.arena h.sound.wf
    rw [hlen, ok.injEq] at hlen'; subst old'
    obtain ⟨empty, m, b, a, κ, hnew, hadopt, hinit, htable, hnil, hnodes⟩ := initial_table h old room
    obtain ⟨z, d, a', o, num, st, ρ, us, hmove, hprep, hstack, hmap, hstart⟩ :=
      seed_copy hinit htable h cutoff hnil hnodes ⟨n, hn⟩ S.path ht
    simp only [hlen, hnew, hadopt, bind_ok, uncurry_apply_pair, hmove, hprep]
    conv => lhs; arg 1; equals (ok st) => cases o <;> exact hstack
    rw [bind_ok]
    apply spec_bind (prune_loop_spec h hstart num st hmap)
    rintro ⟨t, m', num'⟩ ⟨a'', η, κ', hend⟩
    dsimp only at hend ⊢
    simp only [uncurry_apply_pair]
    apply spec_bind (finish_copy h hend)
    intro u hcopy
    obtain ⟨size, hsize, hv⟩ := hcopy.dense.size hcopy.input.sound.wf
    have hsub : size.val ≤ old.val := hv.le.trans (hcopy.bound.trans hle)
    simp only [shrink_nodes_to_fit_spec, bind_ok, hsize, lift, spec_ok]
    refine .rebuilt (ρ := η) hcopy rfl rfl rfl rfl ?_
    change (old.wrapping_sub size).val + u.nodes.val.length = _
    rw [sweep.usize_sub _ _ hsub, ← hv, Nat.sub_add_cancel hsub, heq]

theorem Outcome.preserve {S σ cutoff k T} (h : Outcome S σ cutoff (k, T))
    (hi : Input S.arena σ S.root) (ho : Live S.arena S.root.val) :
    T.path = S.path ∧ T.buffers = S.buffers ∧ T.required_proofs = S.required_proofs ∧
    T.arena.nodes.val.length ≤ S.arena.nodes.val.length ∧
    T.arena.blinded.val.length ≤ S.arena.blinded.val.length + occupied S.arena ∧
    Live T.arena T.root.val ∧ ∃ τ, Input T.arena τ T.root ∧ τ T.root.val = σ S.root.val := by
  cases h with
  | skip => exact ⟨rfl, rfl, rfl, le_rfl, Nat.le_add_right _ _, ho, σ, hi, rfl⟩
  | @rebuilt T k ρ hcopy hp hb hr _ _ =>
    exact ⟨hp, hb, hr, hcopy.bound.trans (occupied_le _), hcopy.space, hcopy.live, σ ∘ ρ, hcopy.input,
      congrArg σ hcopy.rootEq⟩

/-- With no trie-update collection, the output is immediately admissible to the
existing subtrie hashing theorem. All live references remain correct. -/
theorem prune_ready (S : Subtrie) {σ : Image} (h : Input S.arena σ S.root) (ho : Live S.arena S.root.val)
    (hc : Canonical (σ S.root.val)) (ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64)
    (hu : S.buffers.updates = none) (room : S.arena.blinded.val.length + occupied S.arena ≤ TAG)
    (cutoff : Epoch) :
    arena.ArenaSparseSubtrie.prune S cutoff ⦃ r => Outcome S σ cutoff r ∧ SubReady r.2 ∧
      UpperNodesOK r.2.arena ∧ CacheOK r.2.arena ⦄ := by
  apply spec_mono (prune_spec S h ho ht room cutoff)
  rintro ⟨k, T⟩ hres
  obtain ⟨hp, hb, _, _, _, hl, τ, hi, he⟩ := hres.preserve h ho
  have hr := hi.sound.real
  exact ⟨hres, Realizes.ready (S := T) hr hi.sound.wf hl (by rwa [he]) (by rwa [hp, he]) (by rwa [hb]),
    hr.upper, hr.cache⟩

/-- **Prune, then call root on the returned arena.** The reference computation
uses the original entries, not the reported root or the output topology. -/
theorem prune_root (S : Subtrie) {σ : Image} (h : Input S.arena σ S.root)
    (ho : Live S.arena S.root.val) (hc : Canonical (σ S.root.val))
    (hk : KeysLen (σ S.root.val) 64) (hpath : S.path.nibbles = []) (hu : S.buffers.updates = none)
    (room : S.arena.blinded.val.length + occupied S.arena ≤ TAG) (cutoff : Epoch)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : Epoch) :
    (do
      let (_, T) ← arena.ArenaSparseSubtrie.prune S cutoff
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
        ⟨T.arena, T.root, T.buffers, thresholds⟩ epoch) ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie (σ S.root.val).entries) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  have ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64 := by
    rw [hpath, List.length_nil, Nat.zero_add]
    exact height_le_of_keys hc (by rintro ⟨k, v⟩; exact hk k v)
  apply spec_bind (prune_spec S h ho ht room cutoff)
  rintro ⟨k, T⟩ hres
  obtain ⟨_, hb, _, _, _, hl, τ, hi, he⟩ := hres.preserve h ho
  exact root_of_image T hi.sound.wf hi.sound.real hl (by rwa [hb]) he (.inr hc) hk thresholds epoch


/-- Proofs that also work after pruning an arbitrary set of previously visible
ancestors. The root is retained; the slice supplies all other strict ancestors. -/
structure SelfContained (t : ATrie) (ps : List ProofNode) : Prop where
  valid : ∀ p ∈ ps, ValidProof [] t p
  order : ∀ pre p rest, ps = pre ++ p :: rest → ∀ q r u, p.path.nibbles = q ++ r → r ≠ [] →
    Route t q u → q = [] ∨ ∃ v ∈ pre, v.path.nibbles = q

theorem SelfContained.proofs {t ps} (h : SelfContained t ps) (a : Arena) (root : Idx) :
    Proofs a root [] t ps := by
  refine ⟨h.valid, ?_⟩
  intro pre p rest he q r u hp hr hu
  rcases h.order _ _ _ he q r u hp hr hu with rfl | ⟨v, hv, hq⟩
  · exact .inl ⟨_, .here _⟩
  · exact .inr ⟨_, hv, hq⟩

/-- Pruning and re-opening an arbitrary prefix-ordered proof slice can change the
arena indices and its sparse view, but not the root. All hypotheses concern the
original arena and the proof slice, not an intermediate state. -/
theorem prune_reveal_root (S : Subtrie) {σ : Image} (h : Input S.arena σ S.root)
    (ho : Live S.arena S.root.val) (hc : Canonical (σ S.root.val))
    (hk : KeysLen (σ S.root.val) 64) (hpath : S.path.nibbles = []) (hu : S.buffers.updates = none)
    (cutoff : Epoch) (ps : ProofSlice) (hp : SelfContained (σ S.root.val) ps.val)
    (cap : S.arena.nodes.val.length + 2 * ps.val.length ≤ TAG)
    (room : S.arena.blinded.val.length + occupied S.arena + 16 * ps.val.length ≤ TAG)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : Epoch) :
    (do
      let (_, T) ← arena.ArenaSparseSubtrie.prune S cutoff
      let (_, V, _) ← arena.ArenaSparseSubtrie.reveal_nodes T ps
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
        ⟨V.arena, V.root, V.buffers, thresholds⟩ epoch) ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie (σ S.root.val).entries) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  have ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64 := by
    rw [hpath, List.length_nil, Nat.zero_add]
    exact height_le_of_keys hc (by rintro ⟨k, v⟩; exact hk k v)
  apply spec_bind (prune_spec S h ho ht (by omega) cutoff)
  rintro ⟨k, T⟩ hres
  obtain ⟨hpt, hb, _, hl, hs, ho', τ, hi, he⟩ := hres.preserve h ho
  have hroot := reveal_nodes_root T hi.sound ho' (by rwa [he]) (by rwa [he]) (by rwa [hpt])
    (by rwa [hb]) ps (by rw [he]; exact hp.proofs _ _) (by omega) (by omega) thresholds epoch
  rwa [he] at hroot

end pruning
end reth_trie_sparse.spec
