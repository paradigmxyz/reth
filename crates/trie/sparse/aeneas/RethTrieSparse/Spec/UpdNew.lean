import RethTrieSparse.Spec.UpdRoot

/-! # Starting from the extracted empty constructor

This version of the batch theorem does not assume any arena, map or cache invariant.
The only inputs are updates, hashing parameters, and representation bounds. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

theorem subtrie_new_spec :
    arena.ArenaSparseSubtrie.new false ⦃ S =>
      S.path.nibbles = [] ∧ S.buffers.updates = none ∧ S.required_proofs.val = [] ∧
      S.arena.nodes.val.length = 1 ∧ AInv S.arena S.root 0 64 .empty ∧ SmallLeaves S.arena ∧ CacheOK S.arena ⦄ := by
  obtain ⟨a, hnew, hw, hv, -⟩ := new_spec
  have hz : a.nodes.val.length = 0 := by
    unfold arena.node_arena.NodeArena.new at hnew
    simp only [ok.injEq] at hnew; subst a; rfl
  obtain ⟨root, b, hins, hw', -, -, hv', -⟩ :=
    insert_spec a (.EmptyRoot .Revealed) hw rfl (.inr (by omega))
  have hlen := insert_len a hw _ _ _ hins
  have hr : nodesView b root.val = some (.EmptyRoot .Revealed) := by rw [hv', Function.update_self]
  have h1 : b.nodes.val.length = 1 := by have := nodesView_lt hr; omega
  have unique : ∀ w n, nodesView b w = some n → w = root.val ∧ n = .EmptyRoot .Revealed := by
    intro w n hn
    by_cases he : w = root.val
    · rw [he, hr] at hn; cases hn; exact ⟨he, rfl⟩
    · rw [hv', Function.update_of_ne he, hv] at hn; cases hn
  have noEdge : ∀ p q, ¬ ChildOf b p q := by
    rintro p q (⟨_, _, _, h, -⟩ | ⟨_, _, h, -⟩) <;> cases (unique _ _ h).2
  have ha : AInv b root 0 64 .empty := by
    refine ⟨hw', ?_, fun p q y h _ => absurd h (noEdge _ _), ?_, fun p => noEdge p _,
      fun w _ h => (unique w _ h).1, ⟨1, by simp [subtreeAt, hr]⟩, .inl rfl, by simp [KeysLen, ATrie.entries]⟩
    · intro w n hn
      rw [(unique _ _ hn).2]; exact ⟨by simp, by simp, by simp, by simp⟩
    · intro w B h; cases (unique w _ h).2
  have hs : SmallLeaves b := by intro w _ _ _ h; cases (unique w _ h).2
  have hc : CacheOK b := by
    intro _ _ _ n _ _ _ hn h
    rw [(unique _ n hn).2] at h; cases h
  unfold arena.ArenaSparseSubtrie.new
  simp only [hnew, bind_ok, hins, uncurry_apply_pair, core.bool.Bool.then, arena.ArenaTrieBuffers.Insts.CoreDefaultDefault.default,
    arena.cursor.ArenaCursor.Insts.CoreDefaultDefault.default, alloc.vec.Vec.Insts.CoreDefaultDefault.default,
    nybbles.nibbles.Nibbles.Insts.CoreDefaultDefault.default, core.default.DefaultBool.default,
    core.option.Option.Insts.CoreDefaultDefault.default, Bool.false_eq_true, ite_false, spec_ok]
  exact ⟨rfl, rfl, rfl, h1, ha, hs, hc⟩

/-- In the release model construct an empty trie, apply the whole slice in order (including repeated paths
and deletions), and read the resulting arena's Ethereum root. -/
theorem new_update_leaves_root (us : Slice UEntry) (hlen : ∀ x ∈ us.val, x.2.1.nibbles.length = 64)
    (hv : ∀ x ∈ us.val, ValueFits x.2.2) (hcap : 1 + 3 * us.val.length ≤ TAG)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : traits.TrieNodeEpoch) :
    (do
      let S ← arena.ArenaSparseSubtrie.new false
      let S' ← arena.ArenaSparseSubtrie.update_leaves S us
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
        ⟨S'.arena, S'.root, S'.buffers, thresholds⟩ epoch) ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie (us.val.foldl (applyEntry 0) [])) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  apply spec_bind subtrie_new_spec
  rintro S ⟨hp, hu, -, h1, ha, hs, hc⟩
  have h := update_leaves_root S hp ha hs hc hu us (fun x hx => ⟨rfl, hlen x hx⟩) hv (by omega) thresholds epoch
  rwa [abstract.ATrie.entries] at h

end reth_trie_sparse.spec
