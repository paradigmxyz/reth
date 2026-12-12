import RethTrieSparse.Spec.UpdRoot

/-! # Mixed updates on a partially revealed trie -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- The initial sparse view can be completed locally. In particular the
bindings used to interpret the update need not all be visible to the cursor. -/
theorem update_leaves_sparse_ready (S : Subtrie) {t : ATrie}
    (hA : AInv S.arena S.root S.path.nibbles.length 64 t true)
    (hs : SmallLeaves S.arena) (hc : CacheOK S.arena) (hu : S.buffers.updates = none) (us : Slice UEntry)
    (hok : ∀ x ∈ us.val, UpdOK S.path.nibbles.length 64 S.path.nibbles x) (hv : ∀ x ∈ us.val, ValueFits x.2.2)
    (hcap : S.arena.nodes.val.length + 3 * us.val.length ≤ TAG)
    (hroom : S.required_proofs.val.length + us.val.length ≤ U32.max) :
    arena.ArenaSparseSubtrie.update_leaves S us ⦃ S' =>
      S'.path = S.path ∧ S'.buffers.updates = none ∧ UpperNodesOK S'.arena ∧
      SmallLeaves S'.arena ∧ CacheOK S'.arena ∧ Protects S.arena S.root S'.arena S'.root ∧
      ∃ rs t', S'.required_proofs.val = S.required_proofs.val ++ rs ∧
        Requests S.arena S.root S.path.nibbles us.val rs ∧ AInv S'.arena S'.root S.path.nibbles.length 64 t' true ∧
        UpdsOf S.path.nibbles.length (accepted us.val rs) t t' ∧ (t' ≠ .empty → SubReady S') ⦄ := by
  apply spec_mono (update_leaves_view S hA S.path.length_le us hok (fun _ _ _ _ _ => hu) hcap (fun _ => hroom))
  rintro S' ⟨hp, hb, hcache, -, hkeep, rs, t', hr, hreq, hi, hm⟩
  obtain ⟨hs', hc'⟩ := hcache hs hc hv
  have hu' := hb.trans hu
  refine ⟨hp, hu', hi.upper hs', hs', hc', hkeep, rs, t', hr, hreq, hi, hm, ?_⟩
  exact AInv.subReady (S := S') (t := t') (sparse := true) (by rw [hp]; exact hi) hs' hc' hu'

/-- Read out the request queue alongside the actual root. No second run or
hypothesis about which keys will be deferred is needed. -/
noncomputable def updateAndRoot (S : Subtrie) (us : Slice UEntry) (thresholds : arena.ArenaParallelismThresholds)
    (epoch : traits.TrieNodeEpoch) : Result (alloc.vec.Vec Ticket × LeafKey) := do
  let S' ← arena.ArenaSparseSubtrie.update_leaves S us
  let r ← arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
    ⟨S'.arena, S'.root, S'.buffers, thresholds⟩ epoch
  ok (S'.required_proofs, r.1)

/-- **On a sparse input, the bytes returned by root equal EthLib's root after
applying exactly the updates not deferred for a proof.** The indices in the new
queue suffix strictly increase. Each request addresses an actual hidden edge
of the original input, even if the parent or the root has since moved. -/
theorem update_leaves_sparse_root (S : Subtrie) (hpath : S.path.nibbles = []) {t : ATrie}
    (hA : AInv S.arena S.root 0 64 t true) (hs : SmallLeaves S.arena) (hc : CacheOK S.arena)
    (hu : S.buffers.updates = none) (us : Slice UEntry) (hok : ∀ x ∈ us.val, UpdOK 0 64 [] x)
    (hv : ∀ x ∈ us.val, ValueFits x.2.2) (hcap : S.arena.nodes.val.length + 3 * us.val.length ≤ TAG)
    (hroom : S.required_proofs.val.length + us.val.length ≤ U32.max)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : traits.TrieNodeEpoch) :
    updateAndRoot S us thresholds epoch ⦃ r =>
      ∃ rs h, r.1.val = S.required_proofs.val ++ rs ∧ Requests S.arena S.root [] us.val rs ∧
        EthLib.Execution.Trie.root abstract.keccak
          (pathTrie ((accepted us.val rs).foldl (applyEntry 0) t.entries)) = .ok h ∧
        model.toBytes r.2.val = ⟨h.toArray⟩ ⦄ := by
  unfold updateAndRoot
  apply spec_bind (update_leaves_sparse_ready S (t := t) (by rw [hpath]; exact hA) hs hc hu us
    (by rw [hpath]; exact hok) hv hcap hroom)
  rintro S' ⟨-, hu', hupper, -, hc', -, rs, t', hr, hreq, ha, hm, -⟩
  rw [hpath, List.length_nil] at ha hm
  rw [hpath] at hreq
  obtain ⟨f, u, ht, hview⟩ := ha.den.unpack
  have hp := hm.perm hA.canon ha.canon
  apply spec_bind (root_spec_sparse _ epoch u t' hview.hides _ _ ha.wf hupper hc' hu' ⟨f, ht⟩
    (ha.seekok.noSub _) (fun _ _ _ => ha.seekok.noSub) ha.canon (by rintro ⟨k, v⟩; exact ha.keys k v)
    (prepare_paths ha.canon ha.keys hp) hp (.inl ha.seekok.noSub))
  rintro r ⟨h, he, hh⟩
  rw [spec_ok]; exact ⟨rs, h, hr, hreq, he, hh⟩

end reth_trie_sparse.spec
