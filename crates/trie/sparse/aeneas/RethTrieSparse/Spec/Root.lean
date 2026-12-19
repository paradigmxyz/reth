import RethTrieSparse.Spec.Blind
import RethTrieSparse.Spec.RootSize

/-! # root(): hashing the subtries, then the upper trie

update_subtrie_hashes takes every subtrie that needs hashing out of the upper arena, hashes them
(serially, or with an extracted closure over an ordered parallel map) and puts each back into
the slot it was taken from. root() then runs the hashing walk over the upper arena and returns
the hash of the root's encoding.

* SubReady: what hashing a subtrie needs; Hashed: what hashing it gives.
* UpperSim: the upper arena after update_subtrie_hashes differs from the one before only inside
  subtries, and there only in node states, so every node denotes the same trie. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

abbrev Subtrie := arena.ArenaSparseSubtrie

/-! ## Subtries -/

/-- What hashing a subtrie (update_cached_rlp) needs: well-formed nodes, right cached references,
no trie updates collected, a root that denotes a trie within the 64-nibble bound, and a root that
is neither a subtrie nor an empty root. -/
def SubReady (s : Subtrie) : Prop :=
  NodesOK s.arena ∧ Wf s.arena ∧ CacheOK s.arena ∧ s.buffers.updates = none ∧
  (∃ t, Denotes s.arena s.root t ∧ s.path.nibbles.length + height t ≤ 64) ∧
  ∃ rn, nodesView s.arena s.root.val = some rn ∧ (∀ s', rn ≠ .Subtrie s') ∧ ∀ st, rn ≠ .EmptyRoot st

/-- s' is s with the same nodes, every cached reference right and its root cached. -/
def Hashed (s s' : Subtrie) : Prop :=
  s'.root = s.root ∧ SameShape s.arena s'.arena ∧ CacheOK s'.arena ∧ IsCached s'.arena s'.root ∧ SubReady s'

theorem hashed_self {s : Subtrie} (hr : SubReady s) (hc : IsCached s.arena s.root) : Hashed s s :=
  ⟨rfl, SameShape.refl _, hr.2.2.1, hc, hr⟩

/-- A hashed subtrie is what the walk over the upper arena needs (the subtrie clause of NodeOK). -/
theorem subtrie_clause {s s' : Subtrie} (hr : SubReady s) (hh : Hashed s s') :
    ∃ rn r ep, nodesView s'.arena s'.root.val = some rn ∧ (∀ s'', rn ≠ .Subtrie s'') ∧
      (∀ st, rn ≠ .EmptyRoot st) ∧ stateOf rn = some (.Cached r ep) ∧ CacheOK s'.arena ∧
      ChildReady s'.arena s'.root := by
  obtain ⟨-, -, -, -, ⟨t, ⟨f, ht⟩, -⟩, rn0, hrn0, hns0, hne0⟩ := hr
  obtain ⟨hroot, hss, hok, ⟨nod, r, ep, hn, hst⟩, -⟩ := hh
  rw [hroot] at hn ⊢
  obtain ⟨n0, hn0, he⟩ := hss.nodesView_some hn
  rw [hrn0] at hn0
  cases hn0
  refine ⟨nod, r, ep, hn, ?_, ?_, hst, hok, ?_⟩
  · rintro s'' rfl
    cases rn0 <;> simp [erase] at he
    exact hns0 _ rfl
  · rintro st rfl
    cases rn0 <;> simp [erase] at he
    exact hne0 _ rfl
  · cases nod with
    | EmptyRoot st => exact .emptyRoot hn
    | Leaf st v k => exact .leaf hn
    | Branch b => exact .branch hn (by simpa [stateOf] using hst)
    | Extension k c st =>
      cases c with
      | Blinded r' => exact .extBlinded hn
      | Revealed j =>
        cases rn0 <;> simp [erase] at he
        obtain ⟨rfl, rfl⟩ := he
        obtain ⟨f, rfl⟩ := subtreeAt_pos ht
        unfold subtreeAt at ht
        rw [hrn0] at ht
        simp only at ht
        rcases hj : nodesView s.arena j.val with _ | m
        · simp [hj] at ht
        · rw [hj] at ht
          cases m with
          | Branch b =>
            obtain ⟨m', hm', hme⟩ := hss.symm.nodesView_some hj
            cases m' <;> simp [erase] at hme
            exact .extRevealed hn hm'
          | _ => simp at ht
    | Subtrie _ => simp [stateOf] at hst
    | TakenSubtrie => simp [stateOf] at hst
    | Free => simp [stateOf] at hst

/-- Hashing a subtrie that is ready to hash. -/
theorem subtrie_hash_spec (s : Subtrie) (e : traits.TrieNodeEpoch) (hr : SubReady s) :
    arena.ArenaSparseSubtrie.update_cached_rlp s e ⦃ s' => Hashed s s' ⦄ := by
  obtain ⟨hok0, hwf, hok, hupd, ⟨t, hden, hlen⟩, rn, hrn, hns, hne⟩ := hr
  unfold arena.ArenaSparseSubtrie.update_cached_rlp
  apply spec_bind (update_cached_rlp_spec s.arena s.root s.path s.buffers e t hok0 hwf hok hupd hden hlen
    (fun s' h => hns s' (by rw [hrn] at h; cases h; rfl)))
  rintro ⟨r, na, atb⟩ ⟨-, hss, hw', hok', hbuf, hc⟩
  simp only [uncurry_apply_pair, spec_ok]
  obtain ⟨n, hn, he⟩ := hss.symm.nodesView_some hrn
  obtain ⟨f, ht⟩ := hden
  refine ⟨rfl, hss, hok', hc, hok0.sameShape hss, hw', hok', hbuf,
    ⟨t, ⟨f, by change subtreeAt f na s.root = some t; dsimp only at hss; rwa [hss.subtreeAt_eq]⟩, hlen⟩, n, hn, ?_, ?_⟩
  · change ∀ x, n ≠ .Subtrie x
    rintro x rfl
    cases rn <;> simp [erase] at he
    exact hns _ rfl
  · change ∀ x, n ≠ .EmptyRoot x
    rintro x rfl
    cases rn <;> simp [erase] at he
    exact hne _ rfl

/-! ## The upper arena before and after -/

/-- Nodes alike up to node states inside subtries. -/
def SubSim (n n' : Node) : Prop :=
  n' = n ∨ ∃ s s', n = .Subtrie s ∧ n' = .Subtrie s' ∧ s'.root = s.root ∧ SameShape s.arena s'.arena

/-- a' has the nodes of a, up to node states inside subtries. -/
def UpperSim (a a' : Arena) : Prop :=
  (∀ i, nodesView a' i = none ↔ nodesView a i = none) ∧
  (∀ i n', nodesView a' i = some n' → ∃ n, nodesView a i = some n ∧ SubSim n n') ∧
  blindedView a' = blindedView a

theorem slots_of {a a' : Arena} {f : Nat} (hbl : blindedView a' = blindedView a)
    (hs : ∀ i, subtreeAt f a' i = subtreeAt f a i) :
    (∀ b n, slotTree f a' b n = slotTree f a b n) ∧ (∀ b k n, slotsTree f a' b k n = slotsTree f a b k n) ∧
      (∀ b, branchTree f a' b = branchTree f a b) := by
  have h1 : ∀ b n, slotTree f a' b n = slotTree f a b n := by
    intro b n; rw [slotTree, slotTree, hbl]; simp only [hs]
  have h2 : ∀ b k n, slotsTree f a' b k n = slotsTree f a b k n := by
    intro b k
    induction k with
    | zero => intro n; rw [slotsTree, slotsTree]
    | succ k ih => intro n; rw [slotsTree, slotsTree, h1, ih]
  exact ⟨h1, h2, fun b => by rw [branchTree, branchTree, h2]⟩

theorem UpperSim.subtreeAt_eq {a a' : Arena} (h : UpperSim a a') : ∀ f i, subtreeAt f a' i = subtreeAt f a i
  | 0, i => by simp [subtreeAt]
  | f + 1, i => by
    have hbr := (slots_of h.2.2 (UpperSim.subtreeAt_eq h f)).2.2
    rw [subtreeAt, subtreeAt]
    rcases hn' : nodesView a' i.val with _ | n'
    · rw [(h.1 _).mp hn']
    · obtain ⟨n, hn, hsim⟩ := h.2.1 _ _ hn'
      rw [hn]
      rcases hsim with heq | ⟨s, s', rfl, rfl, hr, hss⟩
      · subst heq
        cases n' with
        | Extension k c st =>
          cases c with
          | Blinded r => rfl
          | Revealed j =>
            dsimp only
            rcases hj' : nodesView a' j.val with _ | m'
            · rw [(h.1 _).mp hj']
            · obtain ⟨m, hm, hmsim⟩ := h.2.1 _ _ hj'
              rw [hm]
              rcases hmsim with heq | ⟨_, _, rfl, rfl, -, -⟩
              · subst heq
                cases m' with
                | Branch b => dsimp only; rw [hbr]
                | _ => rfl
              · rfl
        | Branch b => dsimp only; rw [hbr]
        | _ => rfl
      · dsimp only; rw [hr, hss.subtreeAt_eq]

theorem UpperSim.refl (a : Arena) : UpperSim a a :=
  ⟨fun _ => Iff.rfl, fun _ n' h => ⟨n', h, Or.inl rfl⟩, rfl⟩

theorem UpperSim.denotes_iff {a a' : Arena} (h : UpperSim a a') (i : arena.node_arena.Index) (t : ATrie) :
    Denotes a' i t ↔ Denotes a i t := by
  unfold Denotes; simp only [h.subtreeAt_eq]

theorem UpperSim.cacheOK {a a' : Arena} (h : UpperSim a a') (hok : CacheOK a) : CacheOK a' := by
  intro f i t n r ep hsub hn hst
  rw [h.subtreeAt_eq] at hsub
  obtain ⟨n0, hn0, hsim⟩ := h.2.1 _ _ hn
  rcases hsim with rfl | ⟨s, s', -, rfl, -⟩
  · exact hok f i t n r ep hsub hn0 hst
  · simp [stateOf] at hst

/-! ## What root() needs of the upper arena -/

/-- As NodeOK, except that a subtrie need only be ready to hash. -/
def UpperNodeOK (a : Arena) (n : Node) : Prop :=
  (∀ s v k, n = .Leaf s v k → v.val.length < 2 ^ 30) ∧
  (∀ k c s, n = .Extension k c s → k.nibbles ≠ []) ∧
  (∀ s, n = .Subtrie s → SubReady s) ∧
  n ≠ .TakenSubtrie ∧
  (∀ B, n = .Branch B → (childrenOf B).length = popcount16 (maskOf B) ∧
      ∀ c ∈ childrenOf B, c.val < TAG → ∀ m, nodesView a c.val = some m → ∀ st, m ≠ .EmptyRoot st)

def UpperNodesOK (a : Arena) : Prop := ∀ i n, nodesView a i = some n → UpperNodeOK a n

/-- Once every subtrie is hashed, the upper arena is what the walk needs. -/
theorem nodesOK_of_hashed {a0 a : Arena} (hpre : UpperNodesOK a0) (hsim : UpperSim a0 a)
    (hh : ∀ i s0 s', nodesView a0 i = some (.Subtrie s0) → nodesView a i = some (.Subtrie s') → Hashed s0 s') :
    NodesOK a := by
  intro i n' hn'
  obtain ⟨n, hn, hs⟩ := hsim.2.1 _ _ hn'
  obtain ⟨h1, h2, h3, h4, h5⟩ := hpre i n hn
  rcases hs with rfl | ⟨s, s', rfl, rfl, -, -⟩
  · refine ⟨h1, h2, fun s hs => ?_, h4, fun B hB => ?_⟩
    · subst hs; exact subtrie_clause (h3 s rfl) (hh i s s hn hn')
    · obtain ⟨hl, hch⟩ := h5 B hB
      refine ⟨hl, fun c hc hct m hm st hst => ?_⟩
      obtain ⟨m0, hm0, hms⟩ := hsim.2.1 _ _ hm
      rcases hms with rfl | ⟨_, _, -, rfl, -, -⟩
      · exact hch c hc hct m hm0 st hst
      · cases hst
  · refine ⟨(by intro _ _ _ h; cases h), (by intro _ _ _ h; cases h), fun s'' hs'' => ?_, (by intro h; cases h),
      (by intro _ h; cases h)⟩
    simp only [arena.nodes.ArenaSparseNode.Subtrie.injEq] at hs''
    subst hs''
    exact subtrie_clause (h3 s rfl) (hh i s _ hn hn')

/-! ## Small facts -/

theorem usize_size_ge : 4294967296 ≤ UScalar.size .Usize := by
  simp only [UScalar.size_def, UScalarTy.numBits]
  rcases System.Platform.numBits_eq with h | h <;> simp [h]

theorem usize_max_lt : Usize.max < UScalar.size .Usize := by
  simp only [Usize.max, UScalar.size_def, UScalarTy.numBits, Usize.numBits]
  have : 0 < 2 ^ System.Platform.numBits := by positivity
  omega

theorem usize_succ (x : Usize) (h : x.val + 1 < UScalar.size .Usize) :
    ∃ y, (lift (Usize.wrapping_add x 1#usize) : Result Usize) = ok y ∧ y.val = x.val + 1 :=
  ⟨_, rfl, by
    rw [Usize.wrapping_add_val_eq]
    have h1 : (1#usize : Usize).val = 1 := by simp
    rw [h1]; exact Nat.mod_eq_of_lt h⟩

theorem nodesView_beyond {a : Arena} {i : Nat} (h : a.nodes.val.length ≤ i) : nodesView a i = none := by
  unfold nodesView; rw [List.getElem?_eq_none h]

theorem nodesView_lt {a : Arena} {i : Nat} {n : Node} (h : nodesView a i = some n) : i < a.nodes.val.length :=
  (List.getElem?_eq_some_iff.mp (nodesView_some.mp h).1).1

/-- arena[idx] through IndexMut, with the arena it gives back. -/
theorem index_mut_eq (a : Arena) (idx : arena.node_arena.Index) (n : Node) (h : nodesView a idx.val = some n) :
    ∃ u : Usize, u.val = idx.val ∧
      arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
        ok (n, fun n' => arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u n') a.free a.blinded
          a.blinded_free) := by
  obtain ⟨hget, hnf⟩ := nodesView_some.mp h
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hlt : u.val < a.nodes.val.length := by rw [huv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.nodes.val[u.val] = n := by
    have := (List.getElem?_eq_some_iff.mp hget).2
    simp only [huv]; exact this
  refine ⟨u, huv, ?_⟩
  unfold arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut
  simp only [hu, bind_ok, index_mut_usize_eq _ _ hlt, hel]
  cases n <;> simp_all [isFree, massert]

/-- Writing a node that is not Free into an occupied slot. -/
theorem index_mut_write (a : Arena) (idx : arena.node_arena.Index) (n : Node) (h : nodesView a idx.val = some n)
    (hwf : Wf a) (n' : Node) (hn' : isFree n' = false) :
    ∃ back, arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
        ok (n, back) ∧ Wf (back n') ∧ nodesView (back n') = Function.update (nodesView a) idx.val (some n') ∧
        blindedView (back n') = blindedView a ∧ (back n').nodes.val.length = a.nodes.val.length := by
  obtain ⟨back, hback, hp⟩ := index_mut_spec a idx n h
  obtain ⟨u, -, heq⟩ := index_mut_eq a idx n h
  rw [hback] at heq
  simp only [ok.injEq, Prod.mk.injEq, true_and] at heq
  obtain ⟨h1, h2, h3⟩ := hp n' hn' hwf
  refine ⟨back, hback, h1, h2, h3, ?_⟩
  rw [heq]; simp [alloc.vec.Vec.set_val_eq]

/-! ## Taking the subtries out -/

/-- The state of the loop of take_unhashed_subtries, having looked at the slots below slot: each
of them still holds its node, which is not a subtrie needing a hash, or held a subtrie that is now
in taken, with TakenSubtrie in its place. -/
def TakeInv (a0 a : Arena) (taken : List (arena.node_arena.Index × Subtrie)) (slot : Nat) : Prop :=
  Wf a ∧ a.nodes.val.length = a0.nodes.val.length ∧ blindedView a = blindedView a0 ∧
  (∀ i, slot ≤ i → nodesView a i = nodesView a0 i) ∧
  (∀ i, i < slot → (nodesView a i = nodesView a0 i ∧
      ∀ s, nodesView a0 i = some (.Subtrie s) → IsCached s.arena s.root) ∨
    ∃ x ∈ taken, x.1.val = i ∧ nodesView a0 i = some (.Subtrie x.2) ∧ nodesView a i = some .TakenSubtrie) ∧
  (∀ x ∈ taken, x.1.val < slot ∧ nodesView a0 x.1.val = some (.Subtrie x.2) ∧
    nodesView a x.1.val = some .TakenSubtrie) ∧
  (taken.map (·.1.val)).Nodup

theorem is_root_cached_spec (s : Subtrie) (hr : SubReady s) :
    ∃ b, arena.ArenaSparseSubtrie.is_root_cached s = ok b ∧ (b = true → IsCached s.arena s.root) := by
  obtain ⟨-, -, -, -, -, rn, hrn, hns, -⟩ := hr
  unfold arena.ArenaSparseSubtrie.is_root_cached
  rw [node_state_ref_plain s.arena s.root rn hrn hns]
  simp only [bind_ok]
  cases h : stateOf rn with
  | none => exact ⟨false, rfl, by simp⟩
  | some st =>
    cases st with
    | Revealed => exact ⟨false, rfl, by simp⟩
    | Cached r ep => exact ⟨true, rfl, fun _ => ⟨rn, r, ep, hrn, h⟩⟩
    | Dirty => exact ⟨false, rfl, by simp⟩

/-- Taking the subtrie of slot slot out. -/
theorem take_step {a0 a : Arena} {taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie)} {slot : Nat}
    {idx : arena.node_arena.Index} {s : Subtrie} (hinv : TakeInv a0 a taken.val slot) (hidx : idx.val = slot)
    (hslot : slot < a0.nodes.val.length) (hn0 : nodesView a0 slot = some (.Subtrie s)) :
    ∃ back tk1, arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
        ok (.Subtrie s, back) ∧ alloc.vec.Vec.push taken (idx, s) = ok tk1 ∧
      TakeInv a0 (back .TakenSubtrie) tk1.val (slot + 1) := by
  obtain ⟨hwf, hlen, hbl, hhi, hlo, htk, hNodup⟩ := hinv
  have hv : nodesView a slot = some (.Subtrie s) := by rw [hhi slot (le_refl _)]; exact hn0
  obtain ⟨back, hback, hwf1, hview1, hbl1, hlen1⟩ :=
    index_mut_write a idx _ (by rw [hidx]; exact hv) hwf .TakenSubtrie rfl
  have htl : taken.val.length ≤ slot := by
    have := nodup_length_le hNodup slot (by
      intro y hy; obtain ⟨x, hx, rfl⟩ := List.mem_map.mp hy; exact (htk x hx).1)
    simpa using this
  have htag : slot < TAG := lt_of_lt_of_le hslot (hlen ▸ hwf.nodes_le)
  obtain ⟨tk1, hpush, htk1⟩ := push_ex taken (idx, s) (by simp [U32.max, U32.numBits]; omega)
  refine ⟨back, tk1, hback, hpush, hwf1, by rw [hlen1, hlen], by rw [hbl1, hbl], ?_, ?_, ?_, ?_⟩
  · intro i hi
    rw [hview1, Function.update_of_ne (by omega)]
    exact hhi i (by omega)
  · intro i hi
    rcases Nat.lt_or_ge i slot with h | h
    · rcases hlo i h with ⟨he, hc⟩ | ⟨x, hx, hxi, hx0, hxa⟩
      · left; rw [hview1, Function.update_of_ne (by omega)]; exact ⟨he, hc⟩
      · right
        refine ⟨x, by rw [htk1]; exact List.mem_append_left _ hx, hxi, hx0, ?_⟩
        rw [hview1, Function.update_of_ne (by omega)]; exact hxa
    · have : i = slot := by omega
      subst this
      right
      refine ⟨(idx, s), by rw [htk1]; simp, hidx, hn0, ?_⟩
      rw [hview1, ← hidx]; simp
  · intro x hx
    rw [htk1] at hx
    rcases List.mem_append.mp hx with hx | hx
    · obtain ⟨h1, h2, h3⟩ := htk x hx
      refine ⟨by omega, h2, ?_⟩
      rw [hview1, Function.update_of_ne (by omega)]; exact h3
    · simp only [List.mem_singleton] at hx
      subst hx
      refine ⟨by simp only; omega, by simp only; rw [hidx]; exact hn0, ?_⟩
      simp only; rw [hview1]; simp
  · rw [htk1, List.map_append, List.nodup_append]
    refine ⟨hNodup, by simp, ?_⟩
    intro y hy z hz
    simp only [List.map_cons, List.map_nil, List.mem_singleton] at hz
    obtain ⟨x, hx, rfl⟩ := List.mem_map.mp hy
    subst hz
    have := (htk x hx).1
    simp only [hidx]
    omega

theorem take_body_spec (a0 : Arena) (hpre : UpperNodesOK a0) (a : Arena)
    (taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie)) (total : U64) (slot : Usize)
    (hinv : TakeInv a0 a taken.val slot.val) :
    arena.ArenaParallelSparseTrie.take_unhashed_subtries_loop.body a taken total slot ⦃ r =>
      match r with
      | .done y => TakeInv a0 y.1 y.2.1.val a0.nodes.val.length
      | .cont x => TakeInv a0 x.1 x.2.1.val x.2.2.2.val ∧
          a0.nodes.val.length - x.2.2.2.val < a0.nodes.val.length - slot.val ⦄ := by
  have hinv' := hinv
  obtain ⟨hwf, hlen, hbl, hhi, hlo, htk, hNodup⟩ := hinv
  unfold arena.ArenaParallelSparseTrie.take_unhashed_subtries_loop.body
  simp only [arena.node_arena.NodeArena.slots, bind_ok]
  split
  · rename_i hlt
    have hlt' : slot.val < a0.nodes.val.length := by rw [← hlen]; simpa using hlt
    have htag : slot.val < TAG := lt_of_lt_of_le hlt' (hlen ▸ hwf.nodes_le)
    obtain ⟨idx, hidx, hidxv⟩ := Index.new_spec slot htag
    obtain ⟨slot1, hs1, hs1v⟩ := usize_succ slot (by have := usize_size_ge; omega)
    have hv : nodesView a slot.val = nodesView a0 slot.val := hhi _ (le_refl _)
    have skip : (∀ s, nodesView a0 slot.val = some (.Subtrie s) → IsCached s.arena s.root) →
        TakeInv a0 a taken.val slot1.val ∧ a0.nodes.val.length - slot1.val < a0.nodes.val.length - slot.val := by
      intro hc
      refine ⟨⟨hwf, hlen, hbl, fun i hi => hhi i (by omega), fun i hi => ?_, fun x hx => ?_, hNodup⟩, by omega⟩
      · rcases Nat.lt_or_ge i slot.val with h | h
        · exact hlo i h
        · have : i = slot.val := by omega
          subst this; exact Or.inl ⟨hv, hc⟩
      · obtain ⟨h1, h2, h3⟩ := htk x hx; exact ⟨by omega, h2, h3⟩
    simp only [hidx, hs1, bind_ok, get_spec, hidxv, hv]
    rcases hn0 : nodesView a0 slot.val with _ | n
    · exact (spec_ok _).mpr (skip (by intro s h; rw [hn0] at h; cases h))
    · cases n with
      | Subtrie s =>
        have hr : SubReady s := (hpre _ _ hn0).2.2.1 s rfl
        obtain ⟨back, tk1, hback, hpush, hinv1⟩ := take_step hinv' hidxv hlt' hn0
        have post : TakeInv a0 (back .TakenSubtrie) tk1.val slot1.val ∧
            a0.nodes.val.length - slot1.val < a0.nodes.val.length - slot.val := ⟨by rw [hs1v]; exact hinv1, by omega⟩
        simp only
        split
        · obtain ⟨b, hb, hbc⟩ := is_root_cached_spec s hr
          simp only [hb, bind_ok]
          split
          · rename_i hbt; simp only [spec_ok]; exact skip (by intro s' h; rw [hn0] at h; cases h; exact hbc hbt)
          · simp only [hback, core.mem.replace, lift, bind_ok, uncurry_apply_pair]
            simp only [hpush, bind_ok, spec_ok]; exact post
        · simp only [hback, core.mem.replace, lift, bind_ok, uncurry_apply_pair]
          simp only [hpush, bind_ok, spec_ok]; exact post
      | _ => simp only [spec_ok]; exact skip (by intro s h; rw [hn0] at h; cases h)
  · rename_i hGe
    have hGe' : a0.nodes.val.length ≤ slot.val := by rw [← hlen]; simpa using hGe
    simp only [spec_ok]
    refine ⟨hwf, hlen, hbl, fun i hi => by rw [nodesView_beyond (by omega), nodesView_beyond (by omega)],
      fun i hi => hlo i (by omega), fun x hx => ?_, hNodup⟩
    obtain ⟨-, h2, h3⟩ := htk x hx
    exact ⟨nodesView_lt h2, h2, h3⟩

theorem take_spec (a0 : Arena) (hwf : Wf a0) (hpre : UpperNodesOK a0) :
    arena.ArenaParallelSparseTrie.take_unhashed_subtries a0 ⦃ r => TakeInv a0 r.2 r.1.1.val a0.nodes.val.length ⦄ := by
  unfold arena.ArenaParallelSparseTrie.take_unhashed_subtries arena.ArenaParallelSparseTrie.take_unhashed_subtries_loop
  apply spec_bind (loop.spec_decr_nat (fun x => a0.nodes.val.length - x.2.2.2.val)
    (fun x => TakeInv a0 x.1 x.2.1.val x.2.2.2.val) (fun y => TakeInv a0 y.1 y.2.1.val a0.nodes.val.length)
    _ _ (fun x h => by
      obtain ⟨a, tk, tot, sl⟩ := x
      refine spec_mono (take_body_spec a0 hpre a tk tot sl h) ?_
      intro r hr; cases r <;> exact hr) ?_)
  · rintro ⟨a1, tk, tot⟩ h
    simp only [uncurry_apply_pair, spec_ok]
    exact h
  · refine ⟨hwf, rfl, rfl, fun i _ => rfl, fun i hi => by simp at hi, fun x hx => by simp at hx, by simp⟩

/-! ## Hashing the taken subtries -/

abbrev Taken := List (arena.node_arena.Index × Subtrie)

/-- The state of the serial hashing loop: the subtries below i are hashed, the others untouched. -/
def HashInv (L0 L : Taken) (i : Nat) (post : Subtrie → Subtrie → Prop := Hashed) : Prop :=
  L.length = L0.length ∧ ∀ j x0, L0[j]? = some x0 → ∃ x, L[j]? = some x ∧ x.1 = x0.1 ∧
    (j < i → post x0.2 x.2) ∧ (i ≤ j → x = x0)

theorem hash_body_spec (e : traits.TrieNodeEpoch) (L0 : Taken) (post : Subtrie → Subtrie → Prop)
    (hr : ∀ x ∈ L0, arena.ArenaSparseSubtrie.update_cached_rlp x.2 e ⦃ post x.2 ⦄)
    (taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie)) (i : Usize) (hinv : HashInv L0 taken.val i.val post) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0.body e taken i
      ⦃ r => match r with
        | .done y => HashInv L0 y.val L0.length post
        | .cont x => HashInv L0 x.1.val x.2.val post ∧ L0.length - x.2.val < L0.length - i.val ⦄ := by
  obtain ⟨hlen, hget⟩ := hinv
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0.body
  simp only []
  split
  · rename_i hlt
    have hlt' : i.val < taken.val.length := by simpa using hlt
    obtain ⟨x0, hx0⟩ : ∃ x0, L0[i.val]? = some x0 := ⟨_, List.getElem?_eq_getElem (by omega)⟩
    obtain ⟨x, hx, -, -, hxe⟩ := hget i.val x0 hx0
    have hxx : taken.val[i.val] = x0 := by
      rw [List.getElem?_eq_getElem hlt'] at hx; cases hx; exact hxe (le_refl _)
    have hr0 := hr x0 (List.mem_of_getElem? hx0)
    have hmax : taken.val.length ≤ Usize.max := taken.property
    obtain ⟨i3, hi3, hi3v⟩ := usize_succ i (by have := usize_max_lt; omega)
    rw [index_mut_usize_eq _ _ hlt']
    simp only [bind_ok]
    obtain ⟨idx0, s0⟩ := x0
    simp only [hxx]
    apply spec_bind hr0
    intro s' hs'
    simp only [hi3, bind_ok, spec_ok]
    refine ⟨⟨by simp [alloc.vec.Vec.set_val_eq, hlen], fun j y0 hy0 => ?_⟩, by omega⟩
    by_cases hj : j = i.val
    · subst hj
      rw [hx0] at hy0; cases hy0
      refine ⟨(idx0, s'), by simp [alloc.vec.Vec.set_val_eq, hlt'], rfl, fun _ => hs', fun h => by omega⟩
    · obtain ⟨y, hy, h1, h2, h3⟩ := hget j y0 hy0
      refine ⟨y, by rw [alloc.vec.Vec.set_val_eq, List.getElem?_set_ne (Ne.symm hj)]; exact hy, h1,
        fun h => h2 (by omega), fun h => h3 (by omega)⟩
  · rename_i hGe
    have hGe' : taken.val.length ≤ i.val := by simpa using hGe
    simp only [spec_ok]
    refine ⟨hlen, fun j x0 hx0 => ?_⟩
    obtain ⟨x, hx, h1, h2, -⟩ := hget j x0 hx0
    have : j < L0.length := (List.getElem?_eq_some_iff.mp hx0).1
    exact ⟨x, hx, h1, fun _ => h2 (by omega), fun h => by omega⟩

theorem hash_loop_post (e : traits.TrieNodeEpoch) (taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie))
    (post : Subtrie → Subtrie → Prop)
    (hr : ∀ x ∈ taken.val, arena.ArenaSparseSubtrie.update_cached_rlp x.2 e ⦃ post x.2 ⦄) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0 e taken 0#usize
      ⦃ r => HashInv taken.val r.val taken.val.length post ⦄ := by
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0
  apply loop.spec_decr_nat (fun x => taken.val.length - x.2.val) (fun x => HashInv taken.val x.1.val x.2.val post)
  · intro x h
    obtain ⟨t, i⟩ := x
    refine spec_mono (hash_body_spec e taken.val post hr t i h) ?_
    intro r hr; cases r <;> exact hr
  · exact ⟨rfl, fun j x0 hx0 => ⟨x0, hx0, rfl, fun h => by simp at h, fun _ => rfl⟩⟩

theorem hash_loop_spec (e : traits.TrieNodeEpoch) (taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie))
    (hr : ∀ x ∈ taken.val, SubReady x.2) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0 e taken 0#usize
      ⦃ r => HashInv taken.val r.val taken.val.length ⦄ :=
  hash_loop_post e taken Hashed fun x hx => subtrie_hash_spec x.2 e (hr x hx)

open arena.SparseTrieArenaParallelSparseTrie.update_subtrie_hashes.closure.Insts in
/-- The generated parallel worker produces exactly the same vector (including
indices, buffers and epochs) as the generated in-place loop on ready inputs.
Only the generic ordered map on owned values is modelled. -/
theorem hash_parallel_eq_loop (e : traits.TrieNodeEpoch) (taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie))
    (hr : ∀ x ∈ taken.val, SubReady x.2) (span : tracing.Span) :
    arena.ArenaParallelSparseTrie.map_in_parallel
      CoreOpsFunctionFnTuplePairIndexBoxArenaSparseSubtriePairIndexBoxArenaSparseSubtrie taken (span, e) =
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0
      e taken 0#usize := by
  let computed := fun s s' => arena.ArenaSparseSubtrie.update_cached_rlp s e = ok s'
  have step : ∀ x ∈ taken.val, arena.ArenaSparseSubtrie.update_cached_rlp x.2 e ⦃ computed x.2 ⦄ := by
    intro x hx
    obtain ⟨r, he, -⟩ := spec_to_ok (subtrie_hash_spec x.2 e (hr x hx))
    rw [he, spec_ok]; exact he
  obtain ⟨r, he, hl, hg⟩ := spec_to_ok (hash_loop_post e taken computed step)
  rw [he]
  suffices h : arena.ArenaParallelSparseTrie.map_in_parallel
      CoreOpsFunctionFnTuplePairIndexBoxArenaSparseSubtriePairIndexBoxArenaSparseSubtrie taken (span, e)
      ⦃ v => v = r ⦄ by
    obtain ⟨v, hres, hv⟩ := spec_to_ok h
    rw [hres, hv]
  unfold arena.ArenaParallelSparseTrie.map_in_parallel
  apply spec_bind (List.mapM_with_length_spec (post := fun j x => r.val[j]? = some x) ?_)
  · rintro ⟨ys, hys⟩ hy
    rw [spec_ok]
    apply alloc.vec.Vec.ext
    simp only [alloc.vec.Vec.from_val]
    apply List.ext_getElem (hys.trans hl.symm)
    intro j hj hr
    exact (Option.some.inj ((hy j hj).symm.trans (List.getElem?_eq_getElem hr)))
  · intro j hj
    obtain ⟨x, hx, hi, hf, -⟩ := hg j _ (List.getElem?_eq_getElem hj)
    have hm := hf hj
    unfold computed at hm
    generalize taken.val[j] = pair at hi hm ⊢
    obtain ⟨idx, sub⟩ := pair
    obtain ⟨idx', sub'⟩ := x
    change idx' = idx at hi
    subst idx'
    change arena.ArenaSparseSubtrie.update_cached_rlp sub e = ok sub' at hm
    simp only [CoreOpsFunctionFnTuplePairIndexBoxArenaSparseSubtriePairIndexBoxArenaSparseSubtrie.call,
      uncurry_apply_pair, tracing.Span.enter, bind_ok, hm, spec_ok, hx]

theorem loop2_eq (e : traits.TrieNodeEpoch) (t : alloc.vec.Vec (arena.node_arena.Index × Subtrie)) (i : Usize) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop2 e t i =
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop0 e t i := rfl

/-! ## Putting them back -/

theorem merge_none (src : Option traits.SparseTrieUpdates) :
    arena.ArenaParallelSparseTrie.merge_subtrie_updates none src = ok (none, src) := by
  simp [arena.ArenaParallelSparseTrie.merge_subtrie_updates]

theorem subtrie_eta (s : Subtrie) :
    arena.ArenaSparseSubtrie.mk s.arena s.root s.path { s.buffers with updates := s.buffers.updates }
      s.required_proofs s.num_leaves s.num_dirty_leaves = s := by
  cases s; rfl

/-- The state of the restoring loop: the entries already popped are back in their slots. -/
def RestoreInv (L : Taken) (na0 na : Arena) (taken : Taken) (atb : arena.ArenaTrieBuffers) : Prop :=
  ∃ R, taken ++ R = L ∧ Wf na ∧ blindedView na = blindedView na0 ∧ atb.updates = none ∧
    (∀ x ∈ taken, nodesView na x.1.val = some .TakenSubtrie) ∧
    (∀ x ∈ R, nodesView na x.1.val = some (.Subtrie x.2)) ∧
    (∀ i, (∀ x ∈ L, x.1.val ≠ i) → nodesView na i = nodesView na0 i)

theorem restore_body_spec (L : Taken) (hNodup : (L.map (·.1.val)).Nodup) (na0 : Arena)
    (taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie)) (na : Arena) (atb : arena.ArenaTrieBuffers)
    (hinv : RestoreInv L na0 na taken.val atb) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop1.body taken na atb
      ⦃ r => match r with
        | .done y => RestoreInv L na0 y.1 [] y.2
        | .cont x => RestoreInv L na0 x.2.1 x.1.val x.2.2 ∧ x.1.val.length < taken.val.length ⦄ := by
  obtain ⟨R, hLR, hwf, hbl, hupd, hT, hS, hO⟩ := hinv
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop1.body
  rcases List.eq_nil_or_concat taken.val with h | ⟨l, x, h⟩
  · rw [pop_nil taken h]
    simp only [bind_ok, uncurry_apply_pair]
    rw [h] at hLR hT
    exact (spec_ok _).mpr ⟨R, hLR, hwf, hbl, hupd, hT, hS, hO⟩
  · rw [List.concat_eq_append] at h
    obtain ⟨hl, hpop⟩ := pop_concat taken l x h
    rw [hpop]
    obtain ⟨idx, s⟩ := x
    have hTx : nodesView na idx.val = some .TakenSubtrie := hT (idx, s) (by rw [h]; simp)
    obtain ⟨back, hback, hwf1, hview1, hbl1, -⟩ := index_mut_write na idx _ hTx hwf (.Subtrie s) rfl
    simp only [bind_ok, uncurry_apply_pair, hupd, merge_none]
    simp only [bind_ok, hback, uncurry_apply_pair, subtrie_eta, spec_ok]
    have hL : L = l ++ (idx, s) :: R := by rw [← hLR, h]; simp
    have hNodup' := hNodup
    rw [hL, List.map_append, List.map_cons, List.nodup_append] at hNodup'
    obtain ⟨-, hNodupR, hdisj⟩ := hNodup'
    have hnotR : ∀ y ∈ R, y.1.val ≠ idx.val := by
      intro y hy he; exact (List.nodup_cons.mp hNodupR).1 (List.mem_map.mpr ⟨y, hy, he⟩)
    have hnotl : ∀ y ∈ l, y.1.val ≠ idx.val := by
      intro y hy he
      exact hdisj _ (List.mem_map.mpr ⟨y, hy, rfl⟩) _ (List.mem_cons_self) he
    refine ⟨⟨(idx, s) :: R, by rw [hL]; simp [alloc.vec.Vec.from_val], hwf1, by rw [hbl1, hbl], rfl, fun y hy => ?_, fun y hy => ?_,
      fun i hi => ?_⟩, by simp [h, alloc.vec.Vec.from_val]⟩
    · have hy' : y ∈ l := by simpa [alloc.vec.Vec.from_val] using hy
      rw [hview1, Function.update_of_ne (hnotl y hy')]; exact hT y (by rw [h]; exact List.mem_append_left _ hy')
    · rcases List.mem_cons.mp hy with rfl | hy
      · rw [hview1]; simp
      · rw [hview1, Function.update_of_ne (hnotR y hy)]; exact hS y hy
    · have hne : i ≠ idx.val := fun he => hi (idx, s) (by rw [hL]; simp) he.symm
      rw [hview1, Function.update_of_ne hne]; exact hO i hi

theorem restore_loop_spec (L : Taken) (hNodup : (L.map (·.1.val)).Nodup) (na0 : Arena)
    (taken : alloc.vec.Vec (arena.node_arena.Index × Subtrie)) (atb : arena.ArenaTrieBuffers)
    (htk : taken.val = L) (hwf : Wf na0) (hupd : atb.updates = none)
    (hT : ∀ x ∈ L, nodesView na0 x.1.val = some .TakenSubtrie) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop1 taken na0 atb
      ⦃ r => RestoreInv L na0 r.1 [] r.2 ⦄ := by
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop1
  apply loop.spec_decr_nat (fun x => x.1.val.length) (fun x => RestoreInv L na0 x.2.1 x.1.val x.2.2)
  · intro x h
    obtain ⟨t, na, atb'⟩ := x
    refine spec_mono (restore_body_spec L hNodup na0 t na atb' h) ?_
    intro r hr; cases r <;> exact hr
  · exact ⟨[], by simp [htk], hwf, rfl, hupd, by rw [htk]; exact hT, by simp, fun _ _ => rfl⟩

theorem loop3_eq (t : alloc.vec.Vec (arena.node_arena.Index × Subtrie)) (na : Arena) (atb : arena.ArenaTrieBuffers) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop3 t na atb =
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop1 t na atb := rfl

theorem loop4_eq (t : alloc.vec.Vec (arena.node_arena.Index × Subtrie)) (na : Arena) (atb : arena.ArenaTrieBuffers) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop4 t na atb =
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop1 t na atb := rfl

/-! ## update_subtrie_hashes -/

/-- Every subtrie of a is s0 of a0, hashed. -/
def HashedSubs (a0 a : Arena) : Prop :=
  ∀ i s0 s', nodesView a0 i = some (.Subtrie s0) → nodesView a i = some (.Subtrie s') → Hashed s0 s'

theorem hashInv_fst {L0 L : Taken} (hH : HashInv L0 L L0.length) : L.map (·.1.val) = L0.map (·.1.val) := by
  obtain ⟨hl, hg⟩ := hH
  apply List.ext_getElem (by simp [hl])
  intro j h1 h2
  simp only [List.length_map] at h1 h2
  obtain ⟨x, hx, hx1, -, -⟩ := hg j L0[j] (List.getElem?_eq_getElem h2)
  rw [List.getElem?_eq_getElem h1] at hx
  cases hx
  simp [hx1]

theorem mem_hashInv {L0 L : Taken} (hH : HashInv L0 L L0.length) {x : arena.node_arena.Index × Subtrie}
    (hx : x ∈ L) : ∃ x0 ∈ L0, x0.1 = x.1 ∧ Hashed x0.2 x.2 := by
  obtain ⟨hl, hg⟩ := hH
  obtain ⟨j, hj, rfl⟩ := List.mem_iff_getElem.mp hx
  obtain ⟨y, hy, hy1, hh, -⟩ := hg j L0[j] (List.getElem?_eq_getElem (by omega))
  rw [List.getElem?_eq_getElem hj] at hy
  cases hy
  exact ⟨L0[j], List.getElem_mem _, hy1.symm, hh (by omega)⟩

theorem restore_pre {a0 a1 : Arena} {L0 L : Taken} (htk : TakeInv a0 a1 L0 a0.nodes.val.length)
    (hH : HashInv L0 L L0.length) :
    (L.map (·.1.val)).Nodup ∧ ∀ x ∈ L, nodesView a1 x.1.val = some .TakenSubtrie := by
  obtain ⟨-, -, -, -, -, htk', hNodup⟩ := htk
  refine ⟨by rw [hashInv_fst hH]; exact hNodup, fun x hx => ?_⟩
  obtain ⟨x0, hx0, h1, -⟩ := mem_hashInv hH hx
  rw [← h1]; exact (htk' x0 hx0).2.2

theorem after_restore {a0 a1 a2 : Arena} {L0 L : Taken} {atb : arena.ArenaTrieBuffers} (hpre : UpperNodesOK a0)
    (htk : TakeInv a0 a1 L0 a0.nodes.val.length) (hH : HashInv L0 L L0.length) (hR : RestoreInv L a1 a2 [] atb) :
    atb.updates = none ∧ Wf a2 ∧ UpperSim a0 a2 ∧ HashedSubs a0 a2 := by
  obtain ⟨-, -, hbl1, hhi, hlo, htk', -⟩ := htk
  obtain ⟨R, hR, hwf2, hbl2, hupd2, -, hS, hO⟩ := hR
  simp only [List.nil_append] at hR
  subst hR
  have key : ∀ i, (∃ s0 s', nodesView a0 i = some (.Subtrie s0) ∧ nodesView a2 i = some (.Subtrie s') ∧
      Hashed s0 s') ∨ (nodesView a2 i = nodesView a0 i ∧
        ∀ s, nodesView a0 i = some (.Subtrie s) → IsCached s.arena s.root) := by
    intro i
    by_cases hin : ∃ x ∈ R, x.1.val = i
    · obtain ⟨x, hx, rfl⟩ := hin
      obtain ⟨x0, hx0, h1, hh⟩ := mem_hashInv hH hx
      left
      refine ⟨x0.2, x.2, by rw [← h1]; exact (htk' x0 hx0).2.1, hS x hx, hh⟩
    · push Not at hin
      right
      rw [hO i hin]
      rcases Nat.lt_or_ge i a0.nodes.val.length with h | h
      · rcases hlo i h with hl | ⟨x0, hx0, hx0i, -, -⟩
        · exact hl
        · exfalso
          have : x0.1.val ∈ R.map (·.1.val) := by rw [hashInv_fst hH]; exact List.mem_map.mpr ⟨x0, hx0, rfl⟩
          obtain ⟨x, hx, hxe⟩ := List.mem_map.mp this
          exact hin x hx (by rw [hxe, hx0i])
      · refine ⟨hhi i h, fun s hs => ?_⟩
        rw [nodesView_beyond h] at hs; cases hs
  refine ⟨hupd2, hwf2, ⟨fun i => ?_, fun i n' hn' => ?_, by rw [hbl2, hbl1]⟩, fun i s0 s' h0 h2 => ?_⟩
  · rcases key i with ⟨s0, s', h0, h2, -⟩ | ⟨he, -⟩
    · rw [h0, h2]; simp
    · rw [he]
  · rcases key i with ⟨s0, s', h0, h2, hh⟩ | ⟨he, -⟩
    · rw [h2] at hn'; cases hn'
      exact ⟨_, h0, Or.inr ⟨s0, s', rfl, rfl, hh.1, hh.2.1⟩⟩
    · exact ⟨n', by rw [← he]; exact hn', Or.inl rfl⟩
  · rcases key i with ⟨s0', s'', h0', h2', hh⟩ | ⟨he, hc⟩
    · rw [h0] at h0'; rw [h2] at h2'; cases h0'; cases h2'; exact hh
    · rw [he, h0] at h2; cases h2
      exact hashed_self ((hpre _ _ h0).2.2.1 s0 rfl) (hc s0 h0)

theorem update_subtrie_hashes_spec (self : arena.ArenaParallelSparseTrie) (e : traits.TrieNodeEpoch)
    (hwf : Wf self.upper_arena) (hpre : UpperNodesOK self.upper_arena) (hupd : self.buffers.updates = none)
    (n : Node) (hn : nodesView self.upper_arena self.root.val = some n)
    (hnosub : branchIdxOf n self.root = none → ∀ i s, nodesView self.upper_arena i ≠ some (.Subtrie s)) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes self e ⦃ self' =>
      self'.root = self.root ∧ self'.buffers.updates = none ∧ Wf self'.upper_arena ∧
        UpperSim self.upper_arena self'.upper_arena ∧ HashedSubs self.upper_arena self'.upper_arena ∧
        ((∀ i s, nodesView self.upper_arena i ≠ some (.Subtrie s)) →
          self'.upper_arena.nodes.val.length = self.upper_arena.nodes.val.length) ⦄ := by
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes
  rw [branch_idx_spec _ _ n hn]
  simp only [bind_ok]
  split
  · rename_i hb
    have hnone : branchIdxOf n self.root = none := by
      cases h : branchIdxOf n self.root <;> simp_all [core.option.Option.is_none]
    rw [spec_ok]
    exact ⟨rfl, hupd, hwf, UpperSim.refl _, fun i s0 s' h0 _ => absurd h0 (hnosub hnone i s0), fun _ => rfl⟩
  · apply spec_bind (take_spec self.upper_arena hwf hpre)
    rintro ⟨⟨taken, total⟩, a1⟩ htk
    simp only at htk
    have hr : ∀ x ∈ taken.val, SubReady x.2 := fun x hx => (hpre _ _ (htk.2.2.2.2.2.1 x hx).2.1).2.2.1 x.2 rfl
    have hwf1 : Wf a1 := htk.1
    simp only [uncurry_apply_pair, alloc.vec.Vec.is_empty, bind_ok]
    split
    · rename_i hemp
      have hnil : taken.val = [] := by simpa using hemp
      rw [spec_ok]
      have hH : HashInv taken.val [] taken.val.length := by rw [hnil]; exact ⟨rfl, fun j x0 h => by simp at h⟩
      have hR : RestoreInv [] a1 a1 [] self.buffers := ⟨[], rfl, hwf1, rfl, hupd, by simp, by simp, fun _ _ => rfl⟩
      obtain ⟨-, hwf2, hsim, hhs⟩ := after_restore hpre (hnil ▸ htk) (by simpa [hnil] using hH) hR
      exact ⟨rfl, hupd, hwf2, hsim, hhs, fun _ => htk.2.1⟩
    · rename_i hnonempty
      have finish : ∀ t1 : alloc.vec.Vec (arena.node_arena.Index × Subtrie),
          HashInv taken.val t1.val taken.val.length →
          (do
            let (na1, atb) ← arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.update_subtrie_hashes_loop1
              t1 a1 self.buffers
            ok { self with upper_arena := na1, buffers := atb }) ⦃ self' =>
            self'.root = self.root ∧ self'.buffers.updates = none ∧ Wf self'.upper_arena ∧
              UpperSim self.upper_arena self'.upper_arena ∧ HashedSubs self.upper_arena self'.upper_arena ∧
        ((∀ i s, nodesView self.upper_arena i ≠ some (.Subtrie s)) →
          self'.upper_arena.nodes.val.length = self.upper_arena.nodes.val.length) ⦄ := by
        intro t1 hH
        obtain ⟨hNodup1, hT1⟩ := restore_pre htk hH
        apply spec_bind (restore_loop_spec t1.val hNodup1 a1 t1 self.buffers rfl hwf1 hupd hT1)
        rintro ⟨a2, atb2⟩ hR
        obtain ⟨hupd2, hwf2, hsim, hhs⟩ := after_restore hpre htk hH hR
        simp only [uncurry_apply_pair, spec_ok]
        refine ⟨trivial, hupd2, hwf2, hsim, hhs, ?_⟩
        intro hnone
        have hne : taken.val ≠ [] := by simpa using hnonempty
        obtain ⟨x, hx⟩ := List.exists_mem_of_ne_nil _ hne
        exact absurd (htk.2.2.2.2.2.1 x hx).2.1 (hnone _ _)
      split
      · exact spec_bind (hash_loop_spec e taken hr) finish
      · split
        · rw [loop2_eq]
          refine spec_bind (hash_loop_spec e taken hr) (fun t1 hH => ?_)
          simp only [loop3_eq]
          exact finish t1 hH
        · simp only [tracing.Span.current, bind_ok, hash_parallel_eq_loop e taken hr]
          refine spec_bind (hash_loop_spec e taken hr) (fun t1 hH => ?_)
          simp only [loop4_eq]
          exact finish t1 hH

/-! ## root() -/

theorem heightList_le {m : Nat} : ∀ {cs : List ATrie}, (∀ c ∈ cs, height c ≤ m) → heightList cs ≤ m
  | [], _ => by simp [heightList]
  | c :: cs, h => by
    simp only [heightList]
    exact max_le (h c List.mem_cons_self) (heightList_le (fun c' hc' => h c' (List.mem_cons_of_mem _ hc')))

/-- With keys of n nibbles, the walk appends at most n nibbles to the path. -/
theorem height_le_of_keys {t : ATrie} (ht : abstract.Canonical t) :
    ∀ {n : Nat}, abstract.KeysLen n t → height t ≤ n := by
  induction ht with
  | leaf _ => intro n _; simp [height]
  | @ext k c _ _ hc ih =>
    intro n hk
    obtain ⟨e0, he0⟩ := List.exists_mem_of_ne_nil _ (abstract.Canonical.entries_ne_nil hc)
    have hlen0 := hk (k ++ e0.1, e0.2) (by rw [abstract.entries_ext]; exact List.mem_map.mpr ⟨e0, he0, rfl⟩)
    simp only [List.length_append] at hlen0
    have hkc : abstract.KeysLen (n - k.length) c := fun e' he' => by
      have := hk (k ++ e'.1, e'.2) (by rw [abstract.entries_ext]; exact List.mem_map.mpr ⟨e', he', rfl⟩)
      simp only [List.length_append] at this
      omega
    have := ih hkc
    simp only [height]
    omega
  | @branch cs _ h2 hcs ih =>
    intro n hk
    obtain ⟨c0, hc0⟩ := List.exists_mem_of_length_pos (lt_of_lt_of_le (by decide : 0 < 2) h2)
    have hc0' := List.mem_filter.mp hc0
    have hne0 : c0 ≠ .empty := by rintro rfl; simp at hc0'
    obtain ⟨e0, he0⟩ := List.exists_mem_of_ne_nil _ (abstract.Canonical.entries_ne_nil (hcs c0 hc0'.1 hne0))
    obtain ⟨x, hx⟩ := abstract.mem_entriesFrom_of_mem cs 0 hc0'.1 he0
    have hn1 := hk _ (by rw [abstract.entries_branch]; exact hx)
    simp only [List.length_cons] at hn1
    have hle : heightList cs ≤ n - 1 := heightList_le (fun c hc => by
      by_cases hce : c = .empty
      · subst hce; simp [height]
      · refine ih c hc hce (fun e' he' => ?_)
        obtain ⟨y, hy⟩ := abstract.mem_entriesFrom_of_mem cs 0 hc he'
        have := hk _ (by rw [abstract.entries_branch]; exact hy)
        simp only [List.length_cons] at this
        omega)
    simp only [height]
    omega

theorem toBytes_empty_rlp : model.toBytes [128#u8] = ⟨#[0x80]⟩ := by decide

/-- The returned trie is the input after hashing its embedded subtries and
then updating only states and masks. It is still in non-collecting mode. -/
structure RootEffect (s s' : arena.ArenaParallelSparseTrie) : Prop where
  index : s'.root = s.root
  mode : s'.buffers.updates = none
  wf : Wf s'.upper_arena
  cache : CacheOK s'.upper_arena
  cached : IsCached s'.upper_arena s'.root
  stages : ∃ a, UpperSim s.upper_arena a ∧ HashedSubs s.upper_arena a ∧ SameShape a s'.upper_arena ∧
    ((∀ i sub, nodesView s.upper_arena i ≠ some (.Subtrie sub)) → a.nodes.val.length = s.upper_arena.nodes.val.length)

/-- The sparse root theorem, including the state returned by the mutable call. -/
theorem root_spec_effect (self : arena.ArenaParallelSparseTrie) (e : traits.TrieNodeEpoch) (view t : ATrie)
    (hview : Hides view t) (trie : Trie)
    (obj : List (List Nibble × ByteArray))
    (hwf : Wf self.upper_arena) (hpre : UpperNodesOK self.upper_arena) (hok : CacheOK self.upper_arena)
    (hupd : self.buffers.updates = none) (hden : Denotes self.upper_arena self.root view)
    (hsub : ∀ s, nodesView self.upper_arena self.root.val ≠ some (.Subtrie s))
    (hnosub : ∀ n, nodesView self.upper_arena self.root.val = some n → branchIdxOf n self.root = none →
      ∀ i s, nodesView self.upper_arena i ≠ some (.Subtrie s))
    (hcan : t = .empty ∨ abstract.Canonical t) (hkeys : abstract.KeysLen 64 t)
    (hprep : prepareData abstract.keccak trie.data trie.secured = .ok obj) (hperm : obj.Perm t.entries) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root self e ⦃ r =>
      RootEffect self r.2 ∧ ∃ h, EthLib.Execution.Trie.root abstract.keccak trie = .ok h ∧ model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  obtain ⟨f, ht⟩ := hden
  obtain ⟨n, hn⟩ := subtreeAt_occ ht
  unfold arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
  apply spec_bind (update_subtrie_hashes_spec self e hwf hpre hupd n hn (hnosub n hn))
  rintro self1 ⟨hr1, hupd1, hwf1, hsim, hhs, hsize⟩
  have hok0 : NodesOK self1.upper_arena := nodesOK_of_hashed hpre hsim hhs
  have hok1 : CacheOK self1.upper_arena := hsim.cacheOK hok
  have hden1 : Denotes self1.upper_arena self1.root view := by
    rw [hr1, hsim.denotes_iff]; exact ⟨f, ht⟩
  have hsub1 : ∀ s, nodesView self1.upper_arena self1.root.val ≠ some (.Subtrie s) := by
    intro s h
    rw [hr1] at h
    obtain ⟨n0, hn0, hs⟩ := hsim.2.1 _ _ h
    rcases hs with rfl | ⟨s0, _, rfl, -, -, -⟩
    · exact hsub s hn0
    · exact hsub s0 hn0
  simp only [nybbles.nibbles.Nibbles.Insts.CoreDefaultDefault.default, bind_ok]
  have hheight : height view ≤ 64 := by
    apply le_trans hview.height_le
    rcases hcan with rfl | hc
    · simp [height]
    · exact height_le_of_keys hc hkeys
  apply spec_bind (update_cached_rlp_spec self1.upper_arena self1.root ⟨[], by simp⟩ self1.buffers e view
    hok0 hwf1 hok1 hupd1 hden1 (by simpa using hheight) hsub1)
  rintro ⟨r, na, atb⟩ ⟨hc, hshape, hwf2, hok2, hu2, hcached⟩
  have heffect : RootEffect self { self1 with upper_arena := na, buffers := atb } :=
    ⟨hr1, hu2, hwf2, hok2, hcached, _, hsim, hhs, hshape, hsize⟩
  rw [hview.cachedRef_eq] at hc
  rcases hcan with rfl | hcan
  · simp only [cachedRef, Option.some.injEq] at hc
    have h33 : r.bytes.length = 33 := by rw [← hc]; simp [model.keccakFixed, model.ofBytes_length, ByteArray.size]
    simp only [uncurry_apply_pair, alloy_trie.nodes.rlp.RlpNode.as_hash, h33, _root_.dite_true, bind_ok,
      core.option.Option.expect, Result.ofOption, spec_ok]
    refine ⟨heffect, _, by rw [abstract.root_eq_rootHash (Or.inl rfl) hprep hperm]; rfl, ?_⟩
    simp only [Array.make, ← hc, List.tail_cons, model.keccakFixed, toBytes_empty_rlp]
    rfl
  · have hne : t ≠ .empty := by rintro rfl; cases hcan
    have hnode := ref_of_cachedRef hne hc
    rw [abstract.ref_eq_of_canonical hcan] at hnode
    obtain ⟨enc, hEnc, href⟩ : ∃ enc, t.enc = .ok enc ∧ model.toBytes r.bytes = abstract.refOf enc := by
      cases he : t.enc with
      | error err => rw [he] at hnode; simp [Functor.map, Except.map] at hnode
      | ok enc =>
        rw [he] at hnode
        simp only [Functor.map, Except.map, Except.ok.injEq] at hnode
        exact ⟨_, rfl, hnode.symm⟩
    have hroot : EthLib.Execution.Trie.root abstract.keccak trie = .ok (abstract.keccak enc) := by
      rw [abstract.root_eq_rootHash (Or.inr hcan) hprep hperm, abstract.ATrie.rootHash, hEnc]; rfl
    have hsize := abstract.root_enc_size hcan hkeys hEnc
    have href' : r.bytes = model.ofBytes (⟨#[0xa0]⟩ ++ ⟨(abstract.keccak enc).toArray⟩) := by
      rw [← ofBytes_toBytes r.bytes, href]; unfold abstract.refOf; simp [show ¬ enc.size < 32 by omega]
    have h33 : r.bytes.length = 33 := by
      rw [href', model.ofBytes_length]; simp [ByteArray.size]
    simp only [uncurry_apply_pair, alloy_trie.nodes.rlp.RlpNode.as_hash, h33, _root_.dite_true, bind_ok,
      core.option.Option.expect, Result.ofOption, spec_ok]
    refine ⟨heffect, _, hroot, ?_⟩
    have htail : r.bytes.tail = model.ofBytes ⟨(abstract.keccak enc).toArray⟩ := by
      rw [href', ofBytes_append]; rfl
    rw [Array.make_val, htail, toBytes_ofBytes]

/-- **A sparse view has the Ethereum root of its completion.** At each hidden edge, require
the stored bytes to be the node reference of the nonempty subtree they replace. The completed
trie, not the sparse view, supplies the entries and the 64-nibble bound. -/
theorem root_spec_sparse (self : arena.ArenaParallelSparseTrie) (e : traits.TrieNodeEpoch) (view t : ATrie)
    (hview : Hides view t) (trie : Trie)
    (obj : List (List Nibble × ByteArray))
    (hwf : Wf self.upper_arena) (hpre : UpperNodesOK self.upper_arena) (hok : CacheOK self.upper_arena)
    (hupd : self.buffers.updates = none) (hden : Denotes self.upper_arena self.root view)
    (hsub : ∀ s, nodesView self.upper_arena self.root.val ≠ some (.Subtrie s))
    (hnosub : ∀ n, nodesView self.upper_arena self.root.val = some n → branchIdxOf n self.root = none →
      ∀ i s, nodesView self.upper_arena i ≠ some (.Subtrie s))
    (hcan : t = .empty ∨ abstract.Canonical t) (hkeys : abstract.KeysLen 64 t)
    (hprep : prepareData abstract.keccak trie.data trie.secured = .ok obj) (hperm : obj.Perm t.entries) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root self e ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak trie = .ok h ∧ model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  exact spec_mono (root_spec_effect self e view t hview trie obj hwf hpre hok hupd hden hsub hnosub hcan
    hkeys hprep hperm) (fun _ h => h.2)

/-- The paths may already be hashes. Only their length matters to the final as_hash(). -/
theorem root_spec_of_keys (self : arena.ArenaParallelSparseTrie) (e : traits.TrieNodeEpoch) (t : ATrie) (trie : Trie)
    (obj : List (List Nibble × ByteArray))
    (hwf : Wf self.upper_arena) (hpre : UpperNodesOK self.upper_arena) (hok : CacheOK self.upper_arena)
    (hupd : self.buffers.updates = none) (hden : Denotes self.upper_arena self.root t)
    (hsub : ∀ s, nodesView self.upper_arena self.root.val ≠ some (.Subtrie s))
    (hnosub : ∀ n, nodesView self.upper_arena self.root.val = some n → branchIdxOf n self.root = none →
      ∀ i s, nodesView self.upper_arena i ≠ some (.Subtrie s))
    (hcan : t = .empty ∨ abstract.Canonical t) (hkeys : abstract.KeysLen 64 t)
    (hprep : prepareData abstract.keccak trie.data trie.secured = .ok obj) (hperm : obj.Perm t.entries) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root self e ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak trie = .ok h ∧ model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  exact root_spec_sparse self e t t (.refl t) trie obj hwf hpre hok hupd hden hsub hnosub hcan hkeys hprep hperm

/-- **root() returns the Ethereum state root.**

On an arena trie whose upper arena is well formed (UpperNodesOK, its subtries ready to hash) with
right cached references and no trie updates collected, whose root denotes a trie holding exactly
the entries of a secured EthLib trie, root() returns EthLib's root of that trie and does not panic.

The closure of the parallel map is extracted. Its agreement with the serial
loop on ready subtries is proved in hash_parallel_eq_loop. -/
theorem root_spec (self : arena.ArenaParallelSparseTrie) (e : traits.TrieNodeEpoch) (t : ATrie) (trie : Trie)
    (obj : List (List Nibble × ByteArray))
    (hwf : Wf self.upper_arena) (hpre : UpperNodesOK self.upper_arena) (hok : CacheOK self.upper_arena)
    (hupd : self.buffers.updates = none) (hden : Denotes self.upper_arena self.root t)
    (hsub : ∀ s, nodesView self.upper_arena self.root.val ≠ some (.Subtrie s))
    (hnosub : ∀ n, nodesView self.upper_arena self.root.val = some n → branchIdxOf n self.root = none →
      ∀ i s, nodesView self.upper_arena i ≠ some (.Subtrie s))
    (hcan : t = .empty ∨ abstract.Canonical t) (hsec : trie.secured = true)
    (hprep : prepareData abstract.keccak trie.data trie.secured = .ok obj) (hperm : obj.Perm t.entries) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root self e ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak trie = .ok h ∧ model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  have hkeys : abstract.KeysLen 64 t := fun x hx =>
    abstract.keys_of_secured (hsec ▸ hprep) x (hperm.mem_iff.mpr hx)
  exact root_spec_of_keys self e t trie obj hwf hpre hok hupd hden hsub hnosub hcan hkeys hprep hperm

end reth_trie_sparse.spec
