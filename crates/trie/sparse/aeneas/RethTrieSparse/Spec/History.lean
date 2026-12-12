import RethTrieSparse.Spec.Reread
import RethTrieSparse.Spec.UpdNew

/-! # Reuse the returned arena, caches and buffers across any number of batches -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

abbrev Batch := Slice UEntry × traits.TrieNodeEpoch

def batchSize : List Batch → Nat
  | [] => 0
  | (us, _) :: bs => us.val.length + batchSize bs

/-- The driver only passes values between extracted functions. In particular,
the next batch sees the arena and buffers returned by the preceding root call,
not a rebuild and not the state just before hashing. This is a release-mode
single-arena composition: the embedded-subtrie debug guard rejects a nonempty
batch starting at EmptyRoot. -/
noncomputable def batchRoots (thresholds : arena.ArenaParallelismThresholds) :
    Subtrie → List Batch → Result (List LeafKey)
  | _, [] => ok []
  | S, (us, epoch) :: bs => do
    let T ← arena.ArenaSparseSubtrie.update_leaves S us
    let (hash, U) ← arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
      ⟨T.arena, T.root, T.buffers, thresholds⟩ epoch
    let S' := arena.ArenaSparseSubtrie.mk U.upper_arena U.root T.path U.buffers T.required_proofs
      T.num_leaves T.num_dirty_leaves
    let hashes ← batchRoots thresholds S' bs
    ok (hash :: hashes)

/-- Match the entire sequence, not just the last root, to a list of bindings
folded forward once through the inputs. -/
def BatchResults : Entries → List Batch → List LeafKey → Prop
  | _, [], rs => rs = []
  | xs, (us, _) :: bs, rs =>
    let ys := us.val.foldl (applyEntry 0) xs
    ∃ r rest h, rs = r :: rest ∧ EthLib.Execution.Trie.root abstract.keccak (pathTrie ys) = .ok h ∧
      model.toBytes r.val = ⟨h.toArray⟩ ∧ BatchResults ys bs rest

def BatchesFit (bs : List Batch) : Prop :=
  ∀ b ∈ bs, ∀ x ∈ b.1.val, x.2.1.nibbles.length = 64 ∧ ValueFits x.2.2

theorem fold_updates_perm (us : List UEntry) {xs ys : Entries} (h : xs.Perm ys) :
    (us.foldl (applyEntry 0) xs).Perm (us.foldl (applyEntry 0) ys) := by
  induction us generalizing xs ys with
  | nil => exact h
  | cons x us ih =>
    rw [List.foldl_cons, List.foldl_cons]
    apply ih
    unfold applyEntry; split
    · exact h
    · dsimp only
      split
      · exact h.filter _
      · exact .cons _ (h.filter _)

theorem batch_roots_spec (thresholds : arena.ArenaParallelismThresholds) (bs : List Batch)
    (hfit : BatchesFit bs) (S : Subtrie) (hp : S.path.nibbles = []) (hu : S.buffers.updates = none)
    {t : ATrie} (ha : AInv S.arena S.root 0 64 t) (hs : SmallLeaves S.arena) (hc : CacheOK S.arena)
    (cap : S.arena.nodes.val.length + 3 * batchSize bs ≤ TAG) {xs : Entries} (hx : xs.Perm t.entries) :
    batchRoots thresholds S bs ⦃ rs => BatchResults xs bs rs ⦄ := by
  induction bs generalizing S t xs with
  | nil => simp [batchRoots, BatchResults]
  | cons b bs ih =>
    obtain ⟨us, epoch⟩ := b
    have hb := hfit (us, epoch) List.mem_cons_self
    have htail : BatchesFit bs := fun x h => hfit x (List.mem_cons_of_mem _ h)
    rw [batchSize] at cap
    rw [batchRoots]
    apply spec_bind (update_leaves_spec S (t := t) (by rw [hp]; exact ha) S.path.length_le us
      (by rw [hp]; exact fun x h => ⟨rfl, (hb x h).1⟩) (fun _ _ _ _ _ => hu) (by omega))
    rintro T ⟨hp', -, hu', hcache, hl, t', ha', hm⟩
    obtain ⟨hs', hc'⟩ := hcache hs hc (fun x h => (hb x h).2)
    rw [hp, List.length_nil] at ha' hm
    have hperm := (fold_updates_perm us.val hx).trans (hm.perm ha.canon ha'.canon)
    apply spec_bind (root_spec_effect ⟨T.arena, T.root, T.buffers, thresholds⟩ epoch t' t' (.refl _) _ _ ha'.wf (ha'.upper hs') hc' (hu'.trans hu)
      ha'.den (ha'.seekok.noSub _) (fun _ _ _ => ha'.seekok.noSub) ha'.canon
        (by rintro ⟨k, v⟩; exact ha'.keys k v) (prepare_paths ha'.canon ha'.keys hperm) hperm
      (.inl ha'.seekok.noSub))
    rintro ⟨hash, U⟩ ⟨heffect, h, he, hbytes⟩
    dsimp only at heffect hbytes ⊢
    obtain ⟨ha'', hs'', hlen⟩ := heffect.single ha' hs'
    dsimp only at hlen
    simp only [uncurry_apply_pair]
    apply spec_bind (ih htail (arena.ArenaSparseSubtrie.mk U.upper_arena U.root T.path U.buffers T.required_proofs
      T.num_leaves T.num_dirty_leaves) (by simp [hp', hp]) heffect.mode ha'' hs'' heffect.cache
      (by simp only [arena.ArenaSparseSubtrie.arena._simpLemma_]; omega) hperm)
    intro rest hh
    rw [spec_ok, BatchResults]
    exact ⟨_, _, h, rfl, he, hbytes, hh⟩

/-- From new(false), arbitrary epoch choices, repeated keys, touches, deletes,
empty batches and repeated reads all use the returned cache. Only the input
bounds are assumed. -/
theorem new_batch_roots (thresholds : arena.ArenaParallelismThresholds) (bs : List Batch)
    (hfit : BatchesFit bs) (cap : 1 + 3 * batchSize bs ≤ TAG) :
    (do
      let S ← arena.ArenaSparseSubtrie.new false
      batchRoots thresholds S bs) ⦃ rs => BatchResults [] bs rs ⦄ := by
  apply spec_bind subtrie_new_spec
  rintro S ⟨hp, hu, -, h1, ha, hs, hc⟩
  exact batch_roots_spec thresholds bs hfit S hp hu ha hs hc (by omega) (by simp [ATrie.entries])

end reth_trie_sparse.spec
