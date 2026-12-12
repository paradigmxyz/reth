import RethTrieSparse.Spec.UpdRoot

/-! # The state returned by root is ready for the next call -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

open EthLib.Execution.Trie

abbrev Upper := arena.ArenaParallelSparseTrie

def NoEmbedded (a : Arena) : Prop := ∀ i s, nodesView a i ≠ some (.Subtrie s)

def ParallelLaw : Prop :=
  ∀ v e, arena.ArenaParallelSparseTrie.hash_subtries_in_parallel v e =
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0 e v 0#usize

/-- The operational preconditions of root_spec_sparse, separate from the
EthLib statement about the completion of the view. -/
structure RootReady (s : Upper) (view : ATrie) : Prop where
  wf : Wf s.upper_arena
  upper : UpperNodesOK s.upper_arena
  cache : CacheOK s.upper_arena
  mode : s.buffers.updates = none
  den : Denotes s.upper_arena s.root view
  top : ∀ sub, nodesView s.upper_arena s.root.val ≠ some (.Subtrie sub)
  below : ∀ n, nodesView s.upper_arena s.root.val = some n → branchIdxOf n s.root = none →
    NoEmbedded s.upper_arena
  hashing : NoEmbedded s.upper_arena ∨ ParallelLaw

theorem UpperSim.sub {a b i s'} (h : UpperSim a b) (hn : nodesView b i = some (.Subtrie s')) :
    ∃ s, nodesView a i = some (.Subtrie s) := by
  obtain ⟨n, hm, hr⟩ := h.2.1 _ _ hn
  rcases hr with he | ⟨_, _, he, -⟩
  · subst n; exact ⟨_, hm⟩
  · subst n; exact ⟨_, hm⟩

theorem SameShape.sub {a b i s} (h : SameShape a b) (hn : nodesView b i = some (.Subtrie s)) :
    nodesView a i = some (.Subtrie s) := by
  obtain ⟨n, hm, he⟩ := h.nodesView_some hn
  cases n <;> simp [erase] at he
  subst_vars; exact hm

theorem RootEffect.upper {s s'} (h : RootEffect s s') (hp : UpperNodesOK s.upper_arena) :
    UpperNodesOK s'.upper_arena := by
  obtain ⟨a, sim, hashed, shape, -⟩ := h.stages
  have hok := (nodesOK_of_hashed hp sim hashed).sameShape shape
  intro i n hn
  obtain ⟨hv, hk, -, ht, hb⟩ := hok _ _ hn
  refine ⟨hv, hk, ?_, ht, hb⟩
  rintro sub rfl
  have ha := shape.sub hn
  obtain ⟨sub0, h0⟩ := sim.sub ha
  exact (hashed _ _ _ h0 ha).2.2.2.2

/-- In particular every hashed embedded subtrie is still SubReady. Both the
single-arena case and the case with the rayon hypothesis are closed under root. -/
theorem RootEffect.ready {s s' view} (h : RootEffect s s') (hp : RootReady s view) :
    RootReady s' view := by
  obtain ⟨a, sim, -, shape, -⟩ := h.stages
  have hs : ∀ i sub, nodesView s'.upper_arena i = some (.Subtrie sub) →
      ∃ old, nodesView s.upper_arena i = some (.Subtrie old) :=
    fun _ _ hn => sim.sub (shape.sub hn)
  have hnone : NoEmbedded s.upper_arena → NoEmbedded s'.upper_arena := by
    intro hh i sub hn; obtain ⟨_, ho⟩ := hs i sub hn; exact hh _ _ ho
  refine ⟨h.wf, h.upper hp.upper, h.cache, h.mode, ?_, ?_, ?_, hp.hashing.imp_left hnone⟩
  · obtain ⟨f, ht⟩ := hp.den
    exact ⟨f, by rw [shape.subtreeAt_eq, sim.subtreeAt_eq, h.index]; exact ht⟩
  · intro sub hn
    obtain ⟨_, ho⟩ := hs _ _ hn
    rw [h.index] at ho; exact hp.top _ ho
  · intro n hn hj
    rw [h.index] at hn hj
    obtain ⟨m, hm, he⟩ := shape.nodesView_some hn
    obtain ⟨o, ho, hr⟩ := sim.2.1 _ _ hm
    rcases hr with rfl | ⟨_, _, rfl, -⟩
    · rw [erase_branchIdxOf he] at hj
      exact hnone (hp.below _ ho hj)
    · exact absurd ho (hp.top _)

/-- A caller may use a new epoch and the *returned* root, arena and buffers.
The theorem gives the same root and the same preconditions for another call. -/
theorem root_reusable (s : Upper) (e : traits.TrieNodeEpoch) {view t} (hp : RootReady s view)
    (hv : Hides view t) (hc : t = .empty ∨ Canonical t) (hk : KeysLen t 64) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root s e ⦃ r =>
      RootReady r.2 view ∧ IsCached r.2.upper_arena r.2.root ∧
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie t.entries) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  apply spec_mono (root_spec_effect s e _ _ hv _ _ hp.wf hp.upper hp.cache hp.mode hp.den hp.top
    hp.below hc (by rintro ⟨k, v⟩; exact hk k v) (prepare_paths hc hk (.refl _)) (.refl _) hp.hashing)
  rintro r ⟨he, hr⟩
  exact ⟨he.ready hp, he.cached, hr⟩

theorem UpperSim.single {a b} (h : UpperSim a b) (hs : NoEmbedded a) : nodesView b = nodesView a := by
  funext i
  cases hn : nodesView b i with
  | none => exact ((h.1 _).mp hn).symm
  | some n =>
    obtain ⟨m, hm, he⟩ := h.2.1 _ _ hn
    rcases he with rfl | ⟨_, _, rfl, -⟩
    · exact hm.symm
    · exact absurd hm (hs _ _)

theorem AInv.sim {a b i base L t sparse} (h : AInv a i base L t sparse) (hs : UpperSim a b) (hw : Wf b) :
    AInv b i base L t sparse := by
  have he := hs.single h.seekok.noSub
  refine ⟨hw, ?_, ?_, ?_, ?_, ?_, ?_, h.canon, h.keys⟩
  · unfold SeekOK; rw [he]; exact h.seekok
  · unfold UniqParent ChildOf; rw [he]; exact h.uniq
  · unfold ChildNodup; rw [he]; exact h.nodup
  · unfold ChildOf; rw [he]; exact h.free
  · rw [he]; exact h.emp
  · obtain ⟨f, u, ht, hv⟩ := h.den.unpack
    exact hv.present (f := f) (by rw [hs.subtreeAt_eq]; exact ht)

/-- In a single arena, reading the root preserves both the update invariant
and the available space for the next batch, regardless of cache hits. -/
theorem RootEffect.single {s s' t sparse} (h : RootEffect s s')
    (ha : AInv s.upper_arena s.root 0 64 t sparse) (hs : SmallLeaves s.upper_arena) :
    AInv s'.upper_arena s'.root 0 64 t sparse ∧ SmallLeaves s'.upper_arena ∧
      s'.upper_arena.nodes.val.length = s.upper_arena.nodes.val.length := by
  obtain ⟨a, sim, -, shape, hlen⟩ := h.stages
  have hi := ha.sim sim (shape.symm.wf h.wf)
  exact ⟨by rw [h.index]; exact hi.sameShape shape h.wf,
    fun i s v k hn => (h.upper (ha.upper hs) i _ hn).1 s v k rfl,
    shape.length.trans (hlen ha.seekok.noSub)⟩

end reth_trie_sparse.spec
