import RethTrieSparse.Spec.Initialize
import RethTrieSparse.Spec.History

/-! # From a single supplied root proof through pruning and mixed updates -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

open pruning (Input Live SelfContained Epoch)

/-- Interpret the one arena as a subtrie at the empty prefix. No slots,
references or buffers are created here. The public parallel scheduling and
dispatch layer is not part of this single-arena driver. -/
noncomputable def asSingle (s : Upper) (p : ProofNode) : Subtrie :=
  .mk s.upper_arena s.root p.path s.buffers (alloc.vec.Vec.new _)
    (match p.node with | .Leaf _ => 1#u64 | _ => 0#u64) 0#u64

/-- Compute the installed root's reference before opening any of its edges.
The proof output, rather than an assumed cache, supplies the input to prune. -/
theorem hash_installed {s t} (hi : Installed s t) (hc : Canonical t) (hk : KeysLen t 64)
    (p : ProofNode) (hp : p.path.nibbles = []) (epoch : Epoch) :
    arena.ArenaSparseSubtrie.update_cached_rlp (asSingle s p) epoch ⦃ S =>
      S.path.nibbles = [] ∧ S.buffers.updates = none ∧ S.required_proofs.val = [] ∧
      S.arena.nodes.val.length = 1 ∧ S.arena.blinded.val.length ≤ 16 ∧
      Live S.arena S.root.val ∧ Input S.arena (fun _ => t) S.root ∧ IsCached S.arena S.root ⦄ := by
  obtain ⟨n, hn⟩ := hi.live
  have h := hi.sound.real
  obtain ⟨u, ⟨f, hu⟩, hv⟩ := h.denotes (i := s.root) hn
  have ht : height t ≤ 64 := height_le_of_keys hc (by rintro ⟨k, v⟩; exact hk k v)
  have hlen : p.path.nibbles.length + height u ≤ 64 := by
    rw [hp, List.length_nil, Nat.zero_add]; exact hv.height_le.trans ht
  have hno := h.seek.noSub
  have hok := nodesOK_of_hashed h.upper (UpperSim.refl _) (fun _ _ _ hn _ => absurd hn (hno _ _))
  unfold arena.ArenaSparseSubtrie.update_cached_rlp
  simp only [asSingle, arena.ArenaSparseSubtrie.arena._simpLemma_, arena.ArenaSparseSubtrie.root._simpLemma_,
    arena.ArenaSparseSubtrie.buffers._simpLemma_, arena.ArenaSparseSubtrie.path._simpLemma_]
  apply spec_bind (update_cached_rlp_spec s.upper_arena s.root p.path s.buffers epoch u hok hi.sound.wf h.cache
    hi.mode ⟨_, hu⟩ hlen (hno _))
  rintro ⟨r, b, buf⟩ ⟨-, hshape, hw, hcache, hmode, hroot⟩
  dsimp only at hshape hw hcache hmode hroot
  have hsize := hshape.length.trans hi.len
  have hs : Sound b (fun _ => t) := by
    apply hi.sound.same hshape
    intro i m hm ref ep he
    have hri : i = s.root.val := by
      have := nodesView_lt hm; have := nodesView_lt hn; have := hi.len; omega
    subst i
    have hcached := hcache f _ _ m ref ep ((hshape.subtreeAt_eq f s.root).trans hu) hm he
    rw [← hv.cachedRef_eq]
    exact hcached
  have noEdge : ∀ i j, ¬ ChildOf b i j := fun _ _ he => hi.edges _ _ (hshape.childOf he)
  have hi' : Installed {s with upper_arena := b, buffers := buf} t := by
    refine ⟨hmode, hsize, ?_, hs, ?_, noEdge, ?_⟩
    · change b.blinded.val.length ≤ 16
      rw [hshape.2.2.1]; exact hi.side
    · obtain ⟨_, hm, -⟩ := hshape.symm.nodesView_some hn; exact ⟨_, hm⟩
    · intro hne i st he
      obtain ⟨_, hh⟩ := hshape.empty he
      exact hi.noEmpty hne _ _ hh
  simp only [uncurry_apply_pair, spec_ok]
  exact ⟨hp, hmode, rfl, hsize, hi'.side, hi'.live, hi'.input (by rintro rfl; cases hc), hroot⟩

/-- The first slice may populate the entire arena or only a few paths.
The second may reopen any prefix-ordered subset after pruning. -/
noncomputable def prepareProof (p : ProofNode) (first : ProofSlice) (initial cutoff : Epoch)
    (second : ProofSlice) : Result (Subtrie × arena.ArenaParallelismThresholds) := do
  let s ← arena.ArenaParallelSparseTrie.Insts.CoreDefaultDefault.default
  let (_, u) ← arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.set_root s p false
  let S ← arena.ArenaSparseSubtrie.update_cached_rlp (asSingle u p) initial
  let (_, T, _) ← arena.ArenaSparseSubtrie.reveal_nodes S first
  let (_, V) ← arena.ArenaSparseSubtrie.prune T cutoff
  let (_, W, _) ← arena.ArenaSparseSubtrie.reveal_nodes V second
  ok (W, u.parallelism_thresholds)

/-- The same preparation supports one batch or a whole history. All later
requests can be checked against the original proof slice. -/
structure Prepared (S : Subtrie) (t : ATrie) (ps : List ProofNode) (count : Nat) : Prop where
  path : S.path.nibbles = []
  mode : S.buffers.updates = none
  empty : S.required_proofs.val = []
  inv : AInv S.arena S.root 0 64 t true
  small : SmallLeaves S.arena
  cache : CacheOK S.arena
  capacity : S.arena.nodes.val.length + 3 * count ≤ TAG
  queue : S.required_proofs.val.length + count ≤ U32.max
  missing : ∀ us rs, Requests S.arena S.root [] us rs → Remaining t ps us rs

theorem prepare_proof_spec (p : ProofNode) {t} (hp : RootProof p t) (hc : Canonical t) (hk : KeysLen t 64)
    (first : ProofSlice) (hfirst : SelfContained t first.val) (initial cutoff : Epoch)
    (second : ProofSlice) (hsecond : SelfContained t second.val) (count : Nat)
    (cap : 1 + 2 * (first.val.length + second.val.length) + 3 * count ≤ TAG)
    (room : 17 + 18 * first.val.length + 16 * second.val.length ≤ TAG) :
    prepareProof p first initial cutoff second ⦃ r => Prepared r.1 t second.val count ⦄ := by
  unfold prepareProof
  apply spec_bind upper_default_spec
  intro s hblank
  apply spec_bind (set_root_spec hblank p hp)
  rintro ⟨_, u⟩ ⟨-, hi⟩
  simp only [uncurry_apply_pair]
  apply spec_bind (hash_installed hi hc hk p hp.path initial)
  rintro S ⟨hpath, hu, hq, hl, hb, ho, hinput, -⟩
  have ht : S.path.nibbles.length + height t ≤ 64 := by
    rw [hpath, List.length_nil, Nat.zero_add]
    exact height_le_of_keys hc (by rintro ⟨k, v⟩; exact hk k v)
  apply spec_bind (reveal_nodes_spec S hinput.sound ho hc ht first
    (by rw [hpath]; exact hfirst.proofs _ _) (by omega) (by omega))
  rintro ⟨_, T, _⟩ ⟨-, hpt, hir, hbuf, hr, τ, hrev, he, ho', -⟩
  dsimp only at hpt hir hbuf hr hrev he ho' ⊢
  have hinput' := hrev.input hinput ho
  rw [← hir] at hinput'
  have hsize := hrev.size
  have hbound := hrev.bound
  have hocc := pruning.occupied_le T.arena
  apply spec_bind (pruning.prune_spec T hinput' ho' (by rwa [he, hpt]) (by omega) cutoff)
  rintro ⟨_, V⟩ hv
  obtain ⟨hpv, hbv, hqv, hlv, hrv, hov, υ, hiv, hev⟩ := hv.preserve hinput' ho'
  rw [he] at hev
  have hpathV := hpv.trans hpt
  apply spec_bind (reveal_nodes_spec V hiv.sound hov (by rwa [hev]) (by rwa [hpathV, hev]) second
    (by rw [hpathV, hpath, hev]; exact hsecond.proofs _ _) (by omega) (by omega))
  rintro ⟨_, W, _⟩ ⟨-, hpw, hiw, hbw, hqw, ω, hw, hew, how, -⟩
  dsimp only at hpw hiw hbw hqw hw hew how ⊢
  have hin := hw.input hiv hov
  rw [← hiw] at hin
  have ha := hin.sound.real.ainv hin.forest how (hew.trans hev) hc (base := 0) hk
  have hempty : W.required_proofs.val = [] := by rw [hqw, hqv, hr, hq]
  simp only [uncurry_apply_pair, spec_ok]
  refine ⟨by rw [hpw, hpathV, hpath], by rw [hbw, hbv, hbuf, hu], hempty, ha, hin.sound.real.small,
    hin.sound.real.cache, by have := hw.size; omega, ?_, ?_⟩
  · rw [hempty, List.length_nil, Nat.zero_add]
    have h32 : U32.max = 4294967295 := by simp [U32.max, U32.numBits]
    omega
  · intro us rs hreq
    have hd := ha.den
    rw [hiw] at hd hreq
    rw [hpathV, hpath] at hw
    exact hw.remaining hd hc hreq

noncomputable def fromProof (p : ProofNode) (first : ProofSlice) (initial cutoff : Epoch)
    (second : ProofSlice) (us : Slice UEntry) (epoch : Epoch) :
    Result (alloc.vec.Vec Ticket × LeafKey) := do
  let (S, thresholds) ← prepareProof p first initial cutoff second
  updateAndRoot S us thresholds epoch

/-- **No initial arena, cached references, dirty flags, or forest assumptions.**
Start with the public default constructor and set_root. After hashing the root,
revealing, pruning, revealing a second slice, editing and reading the root,
the observed proof requests and bytes satisfy the independent list model. -/
theorem from_proof_root (p : ProofNode) {t} (hp : RootProof p t) (hc : Canonical t) (hk : KeysLen t 64)
    (first : ProofSlice) (hfirst : SelfContained t first.val) (initial cutoff : Epoch)
    (second : ProofSlice) (hsecond : SelfContained t second.val)
    (us : Slice UEntry) (hkeys : ∀ x ∈ us.val, x.2.1.nibbles.length = 64)
    (hv : ∀ x ∈ us.val, ValueFits x.2.2)
    (cap : 1 + 2 * (first.val.length + second.val.length) + 3 * us.val.length ≤ TAG)
    (room : 17 + 18 * first.val.length + 16 * second.val.length ≤ TAG) (epoch : Epoch) :
    fromProof p first initial cutoff second us epoch ⦃ r => UpdatedRoot t second.val us.val [] r ⦄ := by
  unfold fromProof
  apply spec_bind (prepare_proof_spec p hp hc hk first hfirst initial cutoff second hsecond us.val.length cap room)
  rintro ⟨S, thresholds⟩ h
  simp only [uncurry_apply_pair] at h ⊢
  apply spec_mono (update_leaves_sparse_root S h.path h.inv h.small h.cache h.mode us
    (fun x hx => ⟨rfl, hkeys x hx⟩) hv h.capacity h.queue thresholds epoch)
  rintro r ⟨rs, hash, hr, hreq, he, hh⟩
  exact ⟨rs, hash, by rwa [h.empty] at hr, h.missing _ _ hreq, he, hh⟩

/-- A complete second slice removes even the dependence on the returned
request indices. All writes and deletions apply and the queue is empty. -/
theorem from_proof_complete (p : ProofNode) {t} (hp : RootProof p t) (hc : Canonical t) (hk : KeysLen t 64)
    (first : ProofSlice) (hfirst : SelfContained t first.val) (initial cutoff : Epoch)
    (second : ProofSlice) (hsecond : SelfContained t second.val)
    (hall : ∀ q v, Route t q v → q ≠ [] → ∃ p ∈ second.val, p.path.nibbles = q)
    (us : Slice UEntry) (hkeys : ∀ x ∈ us.val, x.2.1.nibbles.length = 64)
    (hv : ∀ x ∈ us.val, ValueFits x.2.2)
    (cap : 1 + 2 * (first.val.length + second.val.length) + 3 * us.val.length ≤ TAG)
    (room : 17 + 18 * first.val.length + 16 * second.val.length ≤ TAG) (epoch : Epoch) :
    fromProof p first initial cutoff second us epoch ⦃ r =>
      r.1.val = [] ∧ ∃ h, EthLib.Execution.Trie.root abstract.keccak
        (pathTrie (us.val.foldl (applyEntry 0) t.entries)) = .ok h ∧ model.toBytes r.2.val = ⟨h.toArray⟩ ⦄ := by
  apply spec_mono (from_proof_root p hp hc hk first hfirst initial cutoff second hsecond us hkeys hv cap room epoch)
  rintro r ⟨rs, hash, hr, hrem, he, hh⟩
  have hn := hrem.none hall
  subst rs; rw [accepted_all] at he
  exact ⟨hr, _, he, hh⟩

noncomputable def proofHistory (p : ProofNode) (first : ProofSlice) (initial cutoff : Epoch)
    (second : ProofSlice) (bs : List Batch) : Result (List Readout) := do
  let (S, thresholds) ← prepareProof p first initial cutoff second
  batchReads thresholds S bs

/-- Start at the public constructor. Each read returns the EthLib root of
all accepted edits up to this point. Even a request in a later batch must
target a path missing from the original second slice. -/
theorem from_proof_history (p : ProofNode) {t} (hp : RootProof p t) (hc : Canonical t) (hk : KeysLen t 64)
    (first : ProofSlice) (hfirst : SelfContained t first.val) (initial cutoff : Epoch)
    (second : ProofSlice) (hsecond : SelfContained t second.val)
    (bs : List Batch) (hf : BatchesFit bs)
    (cap : 1 + 2 * (first.val.length + second.val.length) + 3 * batchSize bs ≤ TAG)
    (room : 17 + 18 * first.val.length + 16 * second.val.length ≤ TAG) :
    proofHistory p first initial cutoff second bs ⦃ out => Readouts (Remaining t second.val) t.entries bs out ⦄ := by
  unfold proofHistory
  apply spec_bind (prepare_proof_spec p hp hc hk first hfirst initial cutoff second hsecond (batchSize bs) cap room)
  rintro ⟨S, thresholds⟩ h
  simp only [uncurry_apply_pair] at h ⊢
  exact batch_reads_spec thresholds bs hf S h.path h.mode h.inv h.small h.cache h.capacity
    (fun _ => h.queue) (.refl _) _ h.missing

/-- With a complete second slice all batches run without further proof
requests. This includes deletion to empty and later reinsertion. -/
theorem from_proof_history_complete (p : ProofNode) {t} (hp : RootProof p t) (hc : Canonical t) (hk : KeysLen t 64)
    (first : ProofSlice) (hfirst : SelfContained t first.val) (initial cutoff : Epoch)
    (second : ProofSlice) (hsecond : SelfContained t second.val)
    (hall : ∀ q v, Route t q v → q ≠ [] → ∃ p ∈ second.val, p.path.nibbles = q)
    (bs : List Batch) (hf : BatchesFit bs)
    (cap : 1 + 2 * (first.val.length + second.val.length) + 3 * batchSize bs ≤ TAG)
    (room : 17 + 18 * first.val.length + 16 * second.val.length ≤ TAG) :
    proofHistory p first initial cutoff second bs ⦃ out =>
      (∀ o ∈ out, o.1 = []) ∧ BatchResults t.entries bs (out.map Prod.snd) ⦄ := by
  apply spec_mono (from_proof_history p hp hc hk first hfirst initial cutoff second hsecond bs hf cap room)
  exact fun _ hr => hr.complete (fun _ _ h => h.none hall)

end reth_trie_sparse.spec
