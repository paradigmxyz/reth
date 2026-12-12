import RethTrieSparse.Spec.Cycle
import RethTrieSparse.Spec.Reread

/-! # Start at the public constructor and install a root proof -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- The supplied node describes a complete tree by its leaf payload or by the
references of its children. The empty trie has its own proof-node variant. -/
structure RootProof (p : ProofNode) (t : ATrie) : Prop where
  path : p.path.nibbles = []
  node : (p.node = .EmptyRoot ∧ t = .empty) ∨ Describes p.node t

structure SoleRoot (a : Arena) (i : Idx) (n : Node) : Prop where
  node : nodesView a i.val = some n
  unique : ∀ j m, nodesView a j = some m → j = i.val ∧ m = n

structure Blank (s : Upper) : Prop where
  wf : Wf s.upper_arena
  root : SoleRoot s.upper_arena s.root (.EmptyRoot .Revealed)
  len : s.upper_arena.nodes.val.length = 1
  side : s.upper_arena.blinded.val = []
  mode : s.buffers.updates = none

theorem upper_default_spec :
    arena.ArenaParallelSparseTrie.Insts.CoreDefaultDefault.default ⦃ s => Blank s ⦄ := by
  obtain ⟨a, hnew, hw, hv, -⟩ := new_spec
  have hz : a.nodes.val.length = 0 ∧ a.blinded.val = [] := by
    unfold arena.node_arena.NodeArena.new at hnew
    simp only [ok.injEq] at hnew; subst a; exact ⟨rfl, rfl⟩
  obtain ⟨root, b, hins, hw', -, -, hv', -⟩ :=
    insert_spec a (.EmptyRoot .Revealed) hw rfl (.inr (by omega))
  obtain ⟨hlen, hside⟩ := insert_sizes _ hw _ _ _ hins
  have hr : nodesView b root.val = some (.EmptyRoot .Revealed) := by rw [hv', Function.update_self]
  have h1 : b.nodes.val.length = 1 := by have := nodesView_lt hr; omega
  unfold arena.ArenaParallelSparseTrie.Insts.CoreDefaultDefault.default
  simp only [hnew, bind_ok, hins, uncurry_apply_pair, arena.ArenaTrieBuffers.Insts.CoreDefaultDefault.default,
    arena.cursor.ArenaCursor.Insts.CoreDefaultDefault.default, alloc.vec.Vec.Insts.CoreDefaultDefault.default,
    nybbles.nibbles.Nibbles.Insts.CoreDefaultDefault.default, core.default.DefaultBool.default,
    core.option.Option.Insts.CoreDefaultDefault.default, arena.ArenaParallelismThresholds.Insts.CoreDefaultDefault.default,
    spec_ok]
  refine ⟨hw', ⟨hr, ?_⟩, h1, by change b.blinded.val = []; rw [hside, hz.2], rfl⟩
  intro j n hn
  dsimp only at hn ⊢
  by_cases hj : j = root.val
  · rw [hj, hr] at hn; exact ⟨hj, (Option.some.inj hn).symm⟩
  · rw [hv', Function.update_of_ne hj, hv] at hn; cases hn

theorem Blank.sound {s} (h : Blank s) : Sound s.upper_arena (fun _ => .empty) := by
  refine ⟨h.wf, ?_, ?_⟩
  · intro i n hn
    rw [(h.root.unique _ _ hn).2]
    exact ⟨.empty _, StateFits.revealed rfl _⟩
  · rintro i j d k c _ ⟨_, hn, B, rfl, -⟩
    cases (h.root.unique _ _ hn).2

/-- A decoded root alone has no pointers to other arena nodes. All branch
slots are freshly allocated side-table handles. -/
structure Seed (b : Arena) (n : Node) (t : ATrie) : Prop where
  image : NodeImage b (fun _ => t) n t
  refs : FreshRefs b n
  hidden : ∀ d c, Uses n d c → TAG ≤ c.val
  state : stateOf n = some .Revealed
  tip : ∀ k j s, n ≠ .Extension k (.Revealed j) s

theorem decode_root {s} (h : Blank s) {p t} (hp : RootProof p t) :
    arena.nodes.ArenaSparseNode.from_proof_node s.upper_arena p none ⦃ y =>
      Sound y.2 (fun _ => .empty) ∧ y.2.nodes = s.upper_arena.nodes ∧
        y.2.blinded.val.length ≤ 16 ∧ Seed y.2 y.1 t ⦄ := by
  have bound : s.upper_arena.blinded.val.length ≤ 16 := by simp [h.side]
  rcases hp.node with ⟨he, rfl⟩ | hd
  · rw [arena.nodes.ArenaSparseNode.from_proof_node, he, spec_ok]
    exact ⟨h.sound, rfl, bound, .empty _, by simp [FreshRefs, Uses], by simp [Uses], rfl, by simp⟩
  generalize he : p.node = n at hd
  cases hd with
  | leaf l hl =>
    rw [arena.nodes.ArenaSparseNode.from_proof_node, he, spec_ok]
    exact ⟨h.sound, rfl, bound, .leaf _ _ _ hl, by simp [FreshRefs, Uses], by simp [Uses], rfl, by simp⟩
  | ext e hk hr =>
    rw [arena.nodes.ArenaSparseNode.from_proof_node, he, spec_ok]
    exact ⟨h.sound, rfl, bound, .blinded _ _ _ hk hr, by simp [FreshRefs, Uses], by simp [Uses], rfl, by simp⟩
  | @branch P ts hb =>
    apply spec_mono (decode_branch _ h.sound p he hb (by omega))
    rintro ⟨n, b⟩ ⟨B, hB, built, hl⟩
    dsimp only at hB built hl ⊢
    subst n
    refine ⟨built.sound, hl, by have := built.bound; rw [h.side] at this; simpa using this,
      ?_, built.fresh, built.loose.hidden, built.state, by simp⟩
    have image := built.image
    cases image with
    | branch hslots =>
      refine .branch (hslots.map rfl rfl ?_)
      intro d c _ hd ht
      have hT := built.loose.hidden d c ⟨_, rfl, hd⟩
      rw [Target, ite_eq_left hT] at ht
      exact ⟨_, hd, by rw [Target, ite_eq_left hT]; exact ht⟩

/-- State obtained from a root proof, without assuming a starting arena,
parent relation, cache, or side table. -/
structure Installed (s : Upper) (t : ATrie) : Prop where
  mode : s.buffers.updates = none
  len : s.upper_arena.nodes.val.length = 1
  side : s.upper_arena.blinded.val.length ≤ 16
  sound : Sound s.upper_arena (fun _ => t)
  live : pruning.Live s.upper_arena s.root.val
  edges : ∀ i j, ¬ ChildOf s.upper_arena i j
  noEmpty : t ≠ .empty → ∀ i st, nodesView s.upper_arena i ≠ some (.EmptyRoot st)

theorem Blank.installed {s} (h : Blank s) : Installed s .empty := by
  refine ⟨h.mode, h.len, by simp [h.side], h.sound, ⟨_, h.root.node⟩, ?_, by simp⟩
  rintro _ _ (⟨_, _, _, he, -⟩ | ⟨_, _, he, -⟩) <;> cases (h.root.unique _ _ he).2

theorem Installed.input {s t} (h : Installed s t) (hne : t ≠ .empty) :
    pruning.Input s.upper_arena (fun _ => t) s.root := by
  refine ⟨h.sound, ⟨h.sound.wf, h.sound.real.seek, fun _ _ _ he _ => absurd he (h.edges _ _),
    ?_, fun p => h.edges p _, h.noEmpty hne⟩, ?_⟩
  · intro i B hB d _ c hd _ ht
    exact absurd (.inr ⟨_, _, hB, List.mem_of_getElem? hd, ht, rfl⟩ : ChildOf s.upper_arena i c.val) (h.edges _ _)
  · intro i d c hr hlt
    exact absurd (pruning.ref_child hr hlt) (h.edges _ _)

theorem Installed.root {s t} (h : Installed s t) (hc : t = .empty ∨ Canonical t)
    (hk : KeysLen t 64) (e : traits.TrieNodeEpoch) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root s e ⦃ r =>
      RootEffect s r.2 ∧ ∃ hash, EthLib.Execution.Trie.root abstract.keccak (pathTrie t.entries) = .ok hash ∧
        model.toBytes r.1.val = ⟨hash.toArray⟩ ⦄ := by
  obtain ⟨n, hn⟩ := h.live
  obtain ⟨u, hd, hv⟩ := h.sound.real.denotes (i := s.root) hn
  have hsub := h.sound.real.seek.noSub
  exact root_spec_effect s e u t hv _ _ h.sound.wf h.sound.real.upper h.sound.real.cache h.mode hd
    (hsub _) (fun _ _ _ => hsub) hc (by rintro ⟨k, v⟩; exact hk k v)
    (prepare_paths hc hk (.refl _)) (.refl _) (.inl hsub)

theorem set_root_spec {s : Upper} (h : Blank s) (p : ProofNode) {t} (hp : RootProof p t) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.set_root s p false ⦃ r =>
      r.1 = .Ok () ∧ Installed r.2 t ⦄ := by
  obtain ⟨⟨n, b⟩, hdec, hs, hnodes, hbound, seed⟩ := spec_to_ok (decode_root h hp)
  dsimp only at hs hnodes hbound seed
  have hb : nodesView b = nodesView s.upper_arena := by unfold nodesView; rw [hnodes]
  have hroot : nodesView b s.root.val = some (.EmptyRoot .Revealed) := hb ▸ h.root.node
  obtain ⟨back, hind, hwrite⟩ := index_mut_spec _ _ _ hroot
  obtain ⟨hw, hv, hbl⟩ := hwrite n seed.image.occupied hs.wf
  obtain ⟨hlen, hside⟩ := index_mut_sizes _ _ _ hroot _ _ hind n
  have hn : nodesView (back n) s.root.val = some n := by rw [hv, Function.update_self]
  have unique : ∀ j m, nodesView (back n) j = some m → j = s.root.val ∧ m = n := by
    intro j m hj
    by_cases he : j = s.root.val
    · rw [he, hn] at hj; cases hj; exact ⟨he, rfl⟩
    · rw [hv, Function.update_of_ne he, hb] at hj
      exact absurd (h.root.unique _ _ hj).1 he
  have support : Supports b (fun _ => t) (back n) (fun _ => t) := by
    refine ⟨?_, ?_⟩
    · intro j m hm; rw [hb] at hm
      rw [(h.root.unique _ _ hm).1]; exact ⟨⟨_, hn⟩, rfl⟩
    · intro j B hB; rw [hb] at hB; cases (h.root.unique _ _ hB).2
  have img := seed.image.frame support (by rw [BlindedLe, hbl]; simp)
  have sound : Sound (back n) (fun _ => t) := by
    refine ⟨hw, ?_, hs.own.allocate seed.refs hv⟩
    intro j m hm
    rw [(unique _ _ hm).2]; exact ⟨img, StateFits.revealed seed.state _⟩
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.set_root
  simp only [nybbles.nibbles.Nibbles.is_empty, hp.path, List.isEmpty_nil, bind_ok, massert, ite_true,
    hdec, uncurry_apply_pair, hind,
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.set_updates, Bool.false_eq_true,
    ite_false, spec_ok]
  refine ⟨trivial, rfl, hlen.trans (by rw [hnodes, h.len]), by simpa only [hside] using hbound, sound,
    ⟨_, hn⟩, ?_, ?_⟩
  · rintro i j (⟨k, y, st, he, -⟩ | ⟨B, y, he, hm, ht, -⟩)
    · exact seed.tip k y st (unique _ _ he).2.symm
    · obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
      exact absurd ht (Nat.not_lt_of_ge (seed.hidden d _ ⟨_, (unique _ _ he).2.symm, hd⟩))
  · intro hne i st he
    have hh := (sound.real i _ he).1
    change NodeImage _ _ _ t at hh
    cases hh; contradiction

/-- The empty-path check is a release assertion, not just a debug guard. -/
theorem set_root_wrong_path (s : Upper) (p : ProofNode) (hp : p.path.nibbles ≠ []) (collect : Bool) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.set_root s p collect =
      fail .assertionFailure := by
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.set_root
  simp [nybbles.nibbles.Nibbles.is_empty, hp, massert]

theorem default_root (e : traits.TrieNodeEpoch) :
    (do
      let s ← arena.ArenaParallelSparseTrie.Insts.CoreDefaultDefault.default
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root s e) ⦃ r =>
      ∃ hash, EthLib.Execution.Trie.root abstract.keccak (pathTrie []) = .ok hash ∧
        model.toBytes r.1.val = ⟨hash.toArray⟩ ⦄ := by
  apply spec_bind upper_default_spec
  intro s hs
  exact spec_mono (hs.installed.root (.inl rfl) (by simp [KeysLen, ATrie.entries]) e) (fun _ h => h.2)

/-- The actual public constructor, set_root and root, for a valid root proof.
Children not yet revealed are allowed. -/
theorem default_set_root (p : ProofNode) {t} (hp : RootProof p t) (hc : t = .empty ∨ Canonical t)
    (hk : KeysLen t 64) (e : traits.TrieNodeEpoch) :
    (do
      let s ← arena.ArenaParallelSparseTrie.Insts.CoreDefaultDefault.default
      let (ok, s') ← arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.set_root s p false
      let (hash, _) ← arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root s' e
      pure (ok, hash)) ⦃ r =>
      r.1 = .Ok () ∧ ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie t.entries) = .ok h ∧
        model.toBytes r.2.val = ⟨h.toArray⟩ ⦄ := by
  apply spec_bind upper_default_spec
  intro s hs
  apply spec_bind (set_root_spec hs p hp)
  rintro ⟨result, s'⟩ ⟨hr, hi⟩
  simp only [uncurry_apply_pair]
  apply spec_bind (hi.root hc hk e)
  rintro ⟨hash, _⟩ ⟨-, hh⟩
  simp only [uncurry_apply_pair, pure, spec_ok]
  exact ⟨hr, hh⟩

end reth_trie_sparse.spec
