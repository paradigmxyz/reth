import RethTrieSparse.Spec.WalkBody

/-! # The hashing walk, part 7: update_cached_rlp computes the root's reference -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

theorem walk_loop_spec (a0 : Arena) (root : arena.node_arena.Index) (base : Nat) (new_epoch : traits.TrieNodeEpoch)
    (a : Arena) (c : Cursor) (rb : alloc.vec.Vec U8) (buf : alloc.vec.Vec RlpNode)
    (hok0 : NodesOK a0) (hinv : WalkInv a0 root base a c) :
    arena.ArenaParallelSparseTrie.encode_dirty_branches_loop0 a new_epoch c rb buf none ⦃ r =>
      WalkDone a0 root r.1 ∧ r.2.2.2.2 = none ⦄ := by
  unfold arena.ArenaParallelSparseTrie.encode_dirty_branches_loop0
  apply loop.spec_decr_nat (fun x => descCount x.1) (fun x => x.2.2.2.2 = none ∧ WalkInv a0 root base x.1 x.2.1)
  · rintro ⟨a, c, rb, buf, u⟩ ⟨hu, hinv⟩
    simp only at hu hinv; subst hu
    simp only
    exact spec_mono (body_spec a0 root base new_epoch a c rb buf hok0 hinv) (fun r h => by cases r <;> exact h)
  · exact ⟨rfl, hinv⟩

theorem encode_dirty_branches_spec (a : Arena) (root : arena.node_arena.Index) (base_path : nybbles.nibbles.Nibbles)
    (buffers : arena.ArenaTrieBuffers) (new_epoch : traits.TrieNodeEpoch) (f : Nat) (t : ATrie) (nod : Node)
    (hok0 : NodesOK a) (hwf : Wf a) (hok : CacheOK a) (hupd : buffers.updates = none)
    (ht : subtreeAt (f + 1) a root = some t) (hn : nodesView a root.val = some nod) (hd : descendable nod = true)
    (hlen : base_path.nibbles.length + height t ≤ 64) :
    arena.ArenaParallelSparseTrie.encode_dirty_branches a root base_path buffers new_epoch ⦃ r =>
      WalkDone a root r.1 ∧ r.2.updates = none ⦄ := by
  obtain ⟨c', e, hreset, hst, hidx, hpl, hnext, hpath, hnp⟩ := cursor_reset_spec buffers.cursor a root base_path
  unfold arena.ArenaParallelSparseTrie.encode_dirty_branches
  simp only [hreset, bind_ok, hupd]
  have hinv : WalkInv a root base_path.nibbles.length a c' := by
    refine ⟨SameShape.refl a, hwf, hok, ⟨⟨?_, ?_, ?_, ?_⟩, ?_⟩, by rw [hst]; simp⟩
    · intro x hx; rw [hst] at hx; simp at hx; subst hx
      exact ⟨f, t, nod, by rw [hidx]; exact ht, by rw [hidx]; exact hn, by cases nod <;> simp [descendable] at hd ⊢, by rw [hpl]; exact hlen⟩
    · intro x hx; rw [hst] at hx; simp at hx; subst hx; rw [hpl, hpath]
    · rw [hst]; trivial
    · intro x hx; rw [hst] at hx; simp at hx; subst hx; exact ⟨hidx, hpl⟩
    · intro x hx; rw [hst] at hx; simp at hx; subst hx
      rw [hnp]; simp only [Bool.false_eq_true, ite_false]
      refine ⟨nod, by rw [hidx]; exact hn, hd, fun j B _ _ d hd' => ?_⟩
      rw [hnext] at hd'; simp at hd'
  apply spec_bind (walk_loop_spec a root base_path.nibbles.length new_epoch a c' buffers.rlp_buf buffers.rlp_node_buf
    hok0 hinv)
  rintro ⟨a1, c1, rb1, buf1, u1⟩ hdone
  simp only [uncurry_apply_pair, spec_ok]
  exact hdone

/-- After the walk, the root's state holds the reference of what it denotes. -/
theorem read_root {a0 a1 : Arena} {root : arena.node_arena.Index} {f : Nat} {t : ATrie} {nod : Node}
    (ht : subtreeAt f a0 root = some t) (hn : nodesView a0 root.val = some nod) (hnsub : ∀ s, nod ≠ .Subtrie s)
    (hd : WalkDone a0 root a1) :
    ∃ r ep, arena.node_state_ref a1 root = ok (some (.Cached r ep)) ∧ cachedRef t = some r.bytes := by
  obtain ⟨hss, -, hok, n, r, ep, hn1, hst⟩ := hd
  obtain ⟨n0, hn0, he⟩ := hss.nodesView_some hn1
  rw [hn] at hn0; cases hn0
  have hns : ∀ s, n ≠ .Subtrie s := by
    rintro s rfl; cases nod with
    | Subtrie s' => exact hnsub s' rfl
    | _ => simp [erase] at he
  refine ⟨r, ep, by rw [node_state_ref_plain a1 root n hn1 hns, hst], ?_⟩
  exact hok f root t n r ep (by rw [hss.subtreeAt_eq]; exact ht) hn1 hst

theorem subtreeAt_emptyRoot {f : Nat} {a : Arena} {i : arena.node_arena.Index} {s : State} {t : ATrie}
    (hn : nodesView a i.val = some (.EmptyRoot s)) (ht : subtreeAt f a i = some t) : t = .empty := by
  obtain ⟨f', rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht; rw [hn] at ht; simp at ht; exact ht.symm

/-- **The hashing walk.** On an arena whose nodes are well formed (see NodesOK) and whose cached
references are right, update_cached_rlp (with no trie updates collected) returns the reference
of the trie the root denotes, as the MPT would compute it, and leaves an arena of the same shape
whose cached references are all right. -/
theorem update_cached_rlp_spec (a : Arena) (root : arena.node_arena.Index) (base_path : nybbles.nibbles.Nibbles)
    (buffers : arena.ArenaTrieBuffers) (new_epoch : traits.TrieNodeEpoch) (t : ATrie)
    (hok0 : NodesOK a) (hwf : Wf a) (hok : CacheOK a) (hupd : buffers.updates = none)
    (hden : Denotes a root t) (hlen : base_path.nibbles.length + height t ≤ 64)
    (hsub : ∀ s, nodesView a root.val ≠ some (.Subtrie s)) :
    arena.ArenaParallelSparseTrie.update_cached_rlp a root base_path buffers new_epoch ⦃ r =>
      cachedRef t = some r.1.bytes ∧ SameShape a r.2.1 ∧ Wf r.2.1 ∧ CacheOK r.2.1 ∧
        r.2.2.updates = none ∧ IsCached r.2.1 root ⦄ := by
  obtain ⟨f, ht⟩ := hden
  obtain ⟨f, rfl⟩ := subtreeAt_pos ht
  obtain ⟨nod, hn⟩ := subtreeAt_occ ht
  have hnsub : ∀ s, nod ≠ .Subtrie s := by rintro s rfl; exact hsub s hn
  have hcached : ∀ r ep, stateOf nod = some (.Cached r ep) → cachedRef t = some r.bytes :=
    fun r ep hst => hok _ root t nod r ep ht hn hst
  unfold arena.ArenaParallelSparseTrie.update_cached_rlp
  simp only [alloc.vec.Vec.clear, bind_ok]
  rw [arena.has_blinded_branch, index_spec a root nod hn]
  cases nod with
  | EmptyRoot st =>
    have := subtreeAt_emptyRoot hn ht; subst this
    obtain ⟨h, w, hh, hw, hcr⟩ := cachedRef_empty
    obtain ⟨back, hback, hbackp⟩ := index_mut_spec a root _ hn
    have key : ∀ ep, cachedRef .empty = some w.bytes ∧ SameShape a (back (.EmptyRoot (.Cached w ep))) ∧
        Wf (back (.EmptyRoot (.Cached w ep))) ∧ CacheOK (back (.EmptyRoot (.Cached w ep))) ∧
        buffers.updates = none ∧ IsCached (back (.EmptyRoot (.Cached w ep))) root := by
      intro ep
      obtain ⟨hwf', hview, -⟩ := hbackp (.EmptyRoot (.Cached w ep)) rfl hwf
      have hss := index_mut_sameShape a root hn hback (.EmptyRoot (.Cached w ep)) rfl
      refine ⟨hcr, hss, hwf', hok.update hss hview (fun f' t' r ep' ht' hst => ?_),
        hupd, ⟨.EmptyRoot (.Cached w ep), w, ep, by rw [hview]; simp, rfl⟩⟩
      rw [subtreeAt_emptyRoot hn ht']
      simp only [stateOf, Option.some.injEq, arena.nodes.ArenaSparseNodeState.Cached.injEq] at hst
      obtain ⟨rfl, -⟩ := hst; exact hcr
    simp only [bind_ok, Bool.false_eq_true, ite_false, hh, hw,
      alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, hback, arena.nodes.ArenaSparseNode.state_mut,
      uncurry_apply_pair]
    cases st <;> simp only [bind_ok, spec_ok] <;>
      exact key _
  | Leaf s v k =>
    have hv := (hok0 _ _ hn).1 s v k rfl
    obtain ⟨r, a', rb', buf', ep, hEnc, hvv, href, hss', hwf', hok', -, -, hnv⟩ :=
      encode_leaf_walk a root buffers.rlp_buf (alloc.vec.Vec.new _) new_epoch s v k (f + 1) t hwf hok hn ht
        (by simp [U32.max, U32.numBits]) hv
    obtain ⟨v', hpop⟩ : ∃ v', alloc.vec.Vec.pop alloc.alloc.Global buf' = ok (some r, v') := by
      unfold alloc.vec.Vec.pop
      split
      · rename_i h; rw [hvv] at h; simp at h
      · rename_i x h; rw [hvv] at h; simp at h; subst h; exact ⟨_, rfl⟩
    simp only [bind_ok, Bool.false_eq_true, ite_false, hEnc, uncurry_apply_pair, hpop,
      core.option.Option.expect, Result.ofOption, spec_ok]
    have := subtreeAt_leaf hn ht; subst this
    exact ⟨cachedRef_of_ref (by simp) href, hss', hwf', hok', hupd, ⟨_, r, ep, hnv, rfl⟩⟩
  | Extension k ch st =>
    cases ch with
    | Blinded r =>
      have htb := subtreeAt_extBlinded hn ht
      simp only [bind_ok, ite_true]
      cases st with
      | Cached c ep =>
        obtain ⟨back, hback, hbackp⟩ := index_mut_spec a root _ hn
        obtain ⟨hwf', hview, -⟩ := hbackp (.Extension k (.Blinded r) (.Cached c ep)) rfl hwf
        have hss := index_mut_sameShape a root hn hback (.Extension k (.Blinded r) (.Cached c ep)) rfl
        have hview' : nodesView (back (.Extension k (.Blinded r) (.Cached c ep))) = nodesView a := by
          rw [hview]; funext x; by_cases hx : x = root.val
          · subst hx; simp [hn]
          · simp [Function.update_of_ne hx]
        have hn' : nodesView (back (.Extension k (.Blinded r) (.Cached c ep))) root.val =
            some (.Extension k (.Blinded r) (.Cached c ep)) := by rw [hview']; exact hn
        have hok' : CacheOK (back (.Extension k (.Blinded r) (.Cached c ep))) :=
          hok.update hss hview (fun f' t' r' ep' ht' hst => hok f' root t' _ r' ep' ht' hn hst)
        simp only [arena.ArenaParallelSparseTrie.encode_blinded_extension, hback, bind_ok, ite_true,
          uncurry_apply_pair, node_state_ref_plain _ root _ hn' (by intro s h; cases h), stateOf,
          alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, spec_ok]
        exact ⟨hcached c ep rfl, hss, hwf', hok', hupd, ⟨_, c, ep, hn', rfl⟩⟩
      | Revealed =>
        obtain ⟨a', rb', r', ep, hEnc, hss', hwf', hok', hview⟩ :=
          encode_blinded_ext_walk a root buffers.rlp_buf new_epoch k r .Revealed hwf hok hn (by intro c ep h; cases h)
        have hn' : nodesView a' root.val = some (.Extension k (.Blinded r) (.Cached r' ep)) := by rw [hview]; simp
        simp only [hEnc, bind_ok, uncurry_apply_pair, node_state_ref_plain _ root _ hn' (by intro s h; cases h),
          stateOf, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, spec_ok]
        exact ⟨hok' _ root t _ r' ep (by rw [hss'.subtreeAt_eq]; exact ht) hn' rfl, hss', hwf', hok', hupd, ⟨_, r', ep, hn', rfl⟩⟩
      | Dirty =>
        obtain ⟨a', rb', r', ep, hEnc, hss', hwf', hok', hview⟩ :=
          encode_blinded_ext_walk a root buffers.rlp_buf new_epoch k r .Dirty hwf hok hn (by intro c ep h; cases h)
        have hn' : nodesView a' root.val = some (.Extension k (.Blinded r) (.Cached r' ep)) := by rw [hview]; simp
        simp only [hEnc, bind_ok, uncurry_apply_pair, node_state_ref_plain _ root _ hn' (by intro s h; cases h),
          stateOf, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, spec_ok]
        exact ⟨hok' _ root t _ r' ep (by rw [hss'.subtreeAt_eq]; exact ht) hn' rfl, hss', hwf', hok', hupd, ⟨_, r', ep, hn', rfl⟩⟩
    | Revealed j =>
      simp only [bind_ok, Bool.false_eq_true, ite_false, node_state_ref_plain a root _ hn (by intro s h; cases h), stateOf]
      cases st with
      | Cached c ep =>
        simp only [alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, bind_ok, spec_ok]
        exact ⟨hcached c ep rfl, SameShape.refl a, hwf, hok, hupd, ⟨_, c, ep, hn, rfl⟩⟩
      | _ =>
        split <;> (try (simp_all; done))
        refine spec_bind (Pₘ := fun r => WalkDone a root r.1 ∧ r.2.updates = none)
          (encode_dirty_branches_spec a root base_path _ new_epoch f t _ hok0 hwf hok hupd ht hn rfl hlen) ?_
        rintro ⟨a1, b1⟩ ⟨hdone, hbuf⟩
        obtain ⟨r, ep, hread, hcr⟩ := read_root ht hn hnsub hdone
        simp only [uncurry_apply_pair, hread, bind_ok, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, spec_ok]
        exact ⟨hcr, hdone.1, hdone.2.1, hdone.2.2.1, hbuf, hdone.2.2.2⟩
  | Branch B =>
    simp only [bind_ok, Bool.false_eq_true, ite_false, node_state_ref_plain a root _ hn (by intro s h; cases h), stateOf]
    cases hs : B.state with
    | Cached c ep =>
      simp only [alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, bind_ok, spec_ok]
      exact ⟨hcached c ep (by simp [stateOf, hs]), SameShape.refl a, hwf, hok, hupd, ⟨_, c, ep, hn, by simp [stateOf, hs]⟩⟩
    | _ =>
      split <;> (try (simp_all; done))
      refine spec_bind (Pₘ := fun r => WalkDone a root r.1 ∧ r.2.updates = none) (encode_dirty_branches_spec a root base_path _ new_epoch f t _
        hok0 hwf hok hupd ht hn (by simp [descendable, hs]) hlen) ?_
      rintro ⟨a1, b1⟩ ⟨hdone, hbuf⟩
      obtain ⟨r, ep, hread, hcr⟩ := read_root ht hn hnsub hdone
      simp only [uncurry_apply_pair, hread, bind_ok, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, spec_ok]
      exact ⟨hcr, hdone.1, hdone.2.1, hdone.2.2.1, hbuf, hdone.2.2.2⟩
  | Subtrie s => exact absurd rfl (hnsub s)
  | TakenSubtrie => exact absurd rfl ((hok0 _ _ hn).2.2.2.1)
  | Free => have := nodesView_not_free hn; simp [isFree] at this


/-- **update_cached_rlp computes the Ethereum state root.** When the root denotes a canonical trie
holding exactly the entries of an EthLib trie, the RLP node update_cached_rlp returns is the MPT
reference of the root's encoding `e` (the encoding itself when shorter than 32 bytes, otherwise
0xa0 followed by its hash), and `keccak e` is the root EthLib computes. -/
theorem update_cached_rlp_root (a : Arena) (rootIdx : arena.node_arena.Index) (base_path : nybbles.nibbles.Nibbles)
    (buffers : arena.ArenaTrieBuffers) (new_epoch : traits.TrieNodeEpoch) (t : ATrie)
    (trie : Trie) (obj : List (List Nibble × ByteArray))
    (hok0 : NodesOK a) (hwf : Wf a) (hok : CacheOK a) (hupd : buffers.updates = none)
    (hden : Denotes a rootIdx t) (hlen : base_path.nibbles.length + height t ≤ 64)
    (hsub : ∀ s, nodesView a rootIdx.val ≠ some (.Subtrie s)) (hcan : abstract.Canonical t)
    (hprep : prepareData abstract.keccak trie.data trie.secured = .ok obj) (hperm : obj.Perm t.entries) :
    arena.ArenaParallelSparseTrie.update_cached_rlp a rootIdx base_path buffers new_epoch ⦃ r =>
      ∃ e, t.enc = .ok e ∧ EthLib.Execution.Trie.root abstract.keccak trie = .ok (abstract.keccak e) ∧
        model.toBytes r.1.bytes = abstract.refOf e ∧ SameShape a r.2.1 ∧ Wf r.2.1 ∧ CacheOK r.2.1 ⦄ := by
  apply spec_mono (update_cached_rlp_spec a rootIdx base_path buffers new_epoch t hok0 hwf hok hupd hden hlen hsub)
  rintro ⟨r, a', b'⟩ ⟨hc, hs, hw, ho, -⟩
  have hne : t ≠ .empty := by rintro rfl; cases hcan
  have href := ref_of_cachedRef hne hc
  rw [abstract.ref_eq_of_canonical hcan] at href
  have hroot := abstract.root_eq_rootHash (Or.inr hcan) hprep hperm
  cases he : t.enc with
  | error err => rw [he] at href; simp [Functor.map, Except.map] at href
  | ok e =>
    rw [he] at href
    simp only [Functor.map, Except.map, Except.ok.injEq] at href
    refine ⟨e, rfl, ?_, href.symm, hs, hw, ho⟩
    rw [hroot, abstract.ATrie.rootHash, he]; rfl

end reth_trie_sparse.spec
