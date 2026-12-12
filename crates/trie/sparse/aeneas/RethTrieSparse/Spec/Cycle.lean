import RethTrieSparse.Spec.Remaining
import RethTrieSparse.Spec.Prune

/-! # Prune, open proofs, edit leaves and read the root -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

open pruning (Input Epoch Live)

/-- A reveal can be followed by another prune: the ownership and cache
assumptions used to follow child slots survive the entire proof batch. -/
theorem Revealed.input {a σ i base ps b τ} (h : Revealed a σ i base ps b τ)
    (ha : Input a σ i) (ho : Live a i.val) : Input b τ i := by
  obtain ⟨n, hn⟩ := ho
  exact ⟨h.sound, h.layout.forest _ (by rw [hn]; simp) ha.forest, h.layout.cached ha.cached⟩

noncomputable def revealUpdateRoot (S : Subtrie) (ps : ProofSlice) (us : Slice UEntry)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : Epoch) :
    Result (alloc.vec.Vec Ticket × LeafKey) := do
  let (_, V, _) ← arena.ArenaSparseSubtrie.reveal_nodes S ps
  updateAndRoot V us thresholds epoch

/-- The specification only mentions the original complete trie, input slices
and observed outputs. Nothing is assumed about any intermediate state. -/
def UpdatedRoot (t : ATrie) (ps : List ProofNode) (us : List UEntry)
    (queue : List Ticket) (out : alloc.vec.Vec Ticket × LeafKey) : Prop :=
  ∃ rs h, out.1.val = queue ++ rs ∧ Remaining t ps us rs ∧
    EthLib.Execution.Trie.root abstract.keccak
      (pathTrie ((accepted us rs).foldl (applyEntry 0) t.entries)) = .ok h ∧
    model.toBytes out.2.val = ⟨h.toArray⟩

theorem reveal_update_root (S : Subtrie) {σ : Image} (h : Sound S.arena σ) (hf : Forest S.arena S.root)
    (ho : Live S.arena S.root.val) (hc : Canonical (σ S.root.val)) (hk : KeysLen (σ S.root.val) 64)
    (hpath : S.path.nibbles = []) (hu : S.buffers.updates = none)
    (ps : ProofSlice) (hp : Proofs S.arena S.root [] (σ S.root.val) ps.val)
    (us : Slice UEntry) (hok : ∀ x ∈ us.val, UpdOK 0 64 [] x) (hv : ∀ x ∈ us.val, ValueFits x.2.2)
    (cap : S.arena.nodes.val.length + 2 * ps.val.length + 3 * us.val.length ≤ TAG)
    (room : S.arena.blinded.val.length + 16 * ps.val.length ≤ TAG)
    (queue : S.required_proofs.val.length + us.val.length ≤ U32.max)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : Epoch) :
    revealUpdateRoot S ps us thresholds epoch ⦃ r =>
      UpdatedRoot (σ S.root.val) ps.val us.val S.required_proofs.val r ⦄ := by
  have ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64 := by
    rw [hpath, List.length_nil, Nat.zero_add]
    exact height_le_of_keys hc (by rintro ⟨k, v⟩; exact hk k v)
  unfold revealUpdateRoot
  apply spec_bind (reveal_nodes_spec S h ho hc ht ps (by rwa [hpath]) (by omega) room)
  rintro ⟨_, V, _⟩ ⟨-, hpath', hi, hbuf, hqueue, τ, hr, he, ho', -⟩
  dsimp only at hpath' hi hbuf hqueue hr he ho' ⊢
  have hvf : Forest V.arena V.root := by
    obtain ⟨n, hn⟩ := ho
    rw [hi]; exact hr.layout.forest _ (by rw [hn]; simp) hf
  have hA := hr.sound.real.ainv hvf ho' he hc (base := 0) hk
  apply spec_mono (update_leaves_sparse_root V (hpath' ▸ hpath) hA hr.sound.real.small hr.sound.real.cache
    (hbuf.trans hu) us hok hv (by have := hr.size; omega) (by rw [hqueue]; exact queue) thresholds epoch)
  rintro r ⟨rs, hash, hq, hreq, hhash, hout⟩
  refine ⟨rs, hash, by rw [hq, hqueue], ?_, hhash, hout⟩
  rw [hpath] at hr
  have hd := hA.den
  rw [hi] at hd hreq
  exact hr.remaining hd hc hreq

namespace pruning

noncomputable def pruneRevealUpdateRoot (S : Subtrie) (cutoff : Epoch) (ps : ProofSlice) (us : Slice UEntry)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : Epoch) :
    Result (alloc.vec.Vec Ticket × LeafKey) := do
  let (_, T) ← arena.ArenaSparseSubtrie.prune S cutoff
  revealUpdateRoot T ps us thresholds epoch

/-- **After pruning, applying a self-contained proof slice and making an
arbitrary batch of edits, root returns EthLib's root of the original entries
with just the non-deferred edits applied, in order.** -/
theorem prune_reveal_update_root (S : Subtrie) {σ : Image} (h : Input S.arena σ S.root)
    (ho : Live S.arena S.root.val) (hc : Canonical (σ S.root.val))
    (hk : KeysLen (σ S.root.val) 64) (hpath : S.path.nibbles = []) (hu : S.buffers.updates = none)
    (cutoff : Epoch) (ps : ProofSlice) (hp : SelfContained (σ S.root.val) ps.val)
    (us : Slice UEntry) (hok : ∀ x ∈ us.val, UpdOK 0 64 [] x) (hv : ∀ x ∈ us.val, ValueFits x.2.2)
    (cap : S.arena.nodes.val.length + 2 * ps.val.length + 3 * us.val.length ≤ TAG)
    (room : S.arena.blinded.val.length + occupied S.arena + 16 * ps.val.length ≤ TAG)
    (queue : S.required_proofs.val.length + us.val.length ≤ U32.max)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : Epoch) :
    pruneRevealUpdateRoot S cutoff ps us thresholds epoch ⦃ r =>
      UpdatedRoot (σ S.root.val) ps.val us.val S.required_proofs.val r ⦄ := by
  have ht : S.path.nibbles.length + height (σ S.root.val) ≤ 64 := by
    rw [hpath, List.length_nil, Nat.zero_add]
    exact height_le_of_keys hc (by rintro ⟨k, v⟩; exact hk k v)
  unfold pruneRevealUpdateRoot
  apply spec_bind (prune_spec S h ho ht (by omega) cutoff)
  rintro ⟨k, T⟩ hres
  obtain ⟨hpt, hb, hr, hl, hs, ho', τ, hi, he⟩ := hres.preserve h ho
  have hroot := reveal_update_root T hi.sound hi.forest ho' (by rwa [he]) (by rwa [he]) (by rwa [hpt])
    (by rwa [hb]) ps (by rw [he]; exact hp.proofs _ _) us hok hv (by omega) (by omega)
    (by rw [hr]; exact queue) thresholds epoch
  rwa [he, hr] at hroot

/-- When every non-root node is supplied, no operation is deferred and the
queue is unchanged. Even when the same key occurs more than once, the full
unfiltered fold computes the returned root. -/
theorem prune_reveal_all_update_root (S : Subtrie) {σ : Image} (h : Input S.arena σ S.root)
    (ho : Live S.arena S.root.val) (hc : Canonical (σ S.root.val))
    (hk : KeysLen (σ S.root.val) 64) (hpath : S.path.nibbles = []) (hu : S.buffers.updates = none)
    (cutoff : Epoch) (ps : ProofSlice) (hp : SelfContained (σ S.root.val) ps.val)
    (hall : ∀ q v, Route (σ S.root.val) q v → q ≠ [] → ∃ p ∈ ps.val, p.path.nibbles = q)
    (us : Slice UEntry) (hok : ∀ x ∈ us.val, UpdOK 0 64 [] x) (hv : ∀ x ∈ us.val, ValueFits x.2.2)
    (cap : S.arena.nodes.val.length + 2 * ps.val.length + 3 * us.val.length ≤ TAG)
    (room : S.arena.blinded.val.length + occupied S.arena + 16 * ps.val.length ≤ TAG)
    (queue : S.required_proofs.val.length + us.val.length ≤ U32.max)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : Epoch) :
    pruneRevealUpdateRoot S cutoff ps us thresholds epoch ⦃ r =>
      r.1 = S.required_proofs ∧
      ∃ h, EthLib.Execution.Trie.root abstract.keccak
        (pathTrie (us.val.foldl (applyEntry 0) (σ S.root.val).entries)) = .ok h ∧
        model.toBytes r.2.val = ⟨h.toArray⟩ ⦄ := by
  apply spec_mono (prune_reveal_update_root S h ho hc hk hpath hu cutoff ps hp us hok hv cap room queue thresholds epoch)
  rintro r ⟨rs, hash, hq, hrem, he, hb⟩
  have hn := hrem.none hall
  subst rs; rw [accepted_all] at he
  exact ⟨alloc.vec.Vec.ext _ _ (by simpa using hq), _, he, hb⟩

end pruning
end reth_trie_sparse.spec
