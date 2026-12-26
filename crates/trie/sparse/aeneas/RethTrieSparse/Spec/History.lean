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

abbrev Readout := List Ticket × LeafKey

/-- The driver records exactly the new suffix of the returned request queue.
The next batch sees the actual arena and buffers **after** root, not a rebuild.
This is a release-mode single-arena composition: the embedded-subtrie debug
guard rejects a nonempty batch starting at EmptyRoot. -/
noncomputable def batchReads (thresholds : arena.ArenaParallelismThresholds) :
    Subtrie → List Batch → Result (List Readout)
  | _, [] => ok []
  | S, (us, epoch) :: bs => do
    let T ← arena.ArenaSparseSubtrie.update_leaves S us
    let (hash, U) ← arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
      ⟨T.arena, T.root, T.buffers, thresholds⟩ epoch
    let S' := arena.ArenaSparseSubtrie.mk U.upper_arena U.root T.path U.buffers T.required_proofs
      T.num_leaves T.num_dirty_leaves
    let rest ← batchReads thresholds S' bs
    ok ((T.required_proofs.val.drop S.required_proofs.val.length, hash) :: rest)

noncomputable def batchRoots (thresholds : arena.ArenaParallelismThresholds) (S : Subtrie)
    (bs : List Batch) : Result (List LeafKey) := do
  let out ← batchReads thresholds S bs
  ok (out.map Prod.snd)

/-- Each root commits to all nondeferred edits so far, not just the latest batch.
The predicate on requests is fixed for the entire history. -/
def Readouts (valid : List UEntry → List Ticket → Prop) :
    Entries → List Batch → List Readout → Prop
  | _, [], out => out = []
  | xs, (us, _) :: bs, out =>
    ∃ rs root rest h, out = (rs, root) :: rest ∧ valid us.val rs ∧
      let ys := (accepted us.val rs).foldl (applyEntry 0) xs
      EthLib.Execution.Trie.root abstract.keccak (pathTrie ys) = .ok h ∧
      model.toBytes root.val = ⟨h.toArray⟩ ∧ Readouts valid ys bs rest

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

theorem Readouts.complete {valid xs bs out} (h : Readouts valid xs bs out)
    (all : ∀ us rs, valid us rs → rs = []) :
    (∀ o ∈ out, o.1 = []) ∧ BatchResults xs bs (out.map Prod.snd) := by
  induction bs generalizing xs out with
  | nil => simp [Readouts] at h; simp [h, BatchResults]
  | cons b bs ih =>
    obtain ⟨us, epoch⟩ := b
    rw [Readouts] at h
    obtain ⟨rs, root, rest, hash, rfl, hv, he, hb, htail⟩ := h
    have hn := all _ _ hv
    subst rs; rw [accepted_all] at he htail
    obtain ⟨hn, hr⟩ := ih htail
    refine ⟨?_, ?_⟩
    · intro o ho; rcases List.mem_cons.mp ho with rfl | hmem
      · rfl
      · exact hn _ hmem
    · rw [BatchResults]; exact ⟨root, _, hash, rfl, he, hb, hr⟩

theorem Requests.before {a i b j base us rs} (h : Requests b j base us rs)
    (hp : Protects a i b j) : Requests a i base us rs := by
  refine ⟨h.ordered, ?_⟩
  intro r hr
  obtain ⟨x, hx, hw⟩ := h.addresses r hr
  exact ⟨x, hx, hw.before hp⟩

theorem Requests.length_le {a i base us rs} (h : Requests a i base us rs) : rs.length ≤ us.length := by
  have hn : (rs.map (fun r => r.1.val)).Nodup :=
    List.pairwise_map.mpr (h.ordered.imp fun hlt => ne_of_lt hlt)
  have hs : rs.map (fun r => r.1.val) ⊆ List.range us.length := by
    intro j hj
    obtain ⟨r, hr, rfl⟩ := List.mem_map.mp hj
    exact List.mem_range.mpr (h.bound r hr)
  simpa using hn.length_le_of_subset hs

theorem RootEffect.protects {s s'} (h : RootEffect s s') :
    Protects s.upper_arena s.root s'.upper_arena s'.root := by
  obtain ⟨_, sim, -, shape, -⟩ := h.stages
  rintro v ⟨f, hv⟩
  rw [shape.subtreeAt_eq, sim.subtreeAt_eq, h.index] at hv
  exact ⟨v, ⟨f, hv⟩, .refl _⟩

/-- The initial arena suffices to check *all* later proof requests. No edit
or intervening root read can introduce a new hidden edge. -/
theorem batch_reads_spec (thresholds : arena.ArenaParallelismThresholds) (bs : List Batch)
    (hfit : BatchesFit bs) (S : Subtrie) (hp : S.path.nibbles = []) (hu : S.buffers.updates = none)
    {t : ATrie} {sparse : Bool} (ha : AInv S.arena S.root 0 64 t sparse) (hs : SmallLeaves S.arena)
    (hc : CacheOK S.arena) (cap : S.arena.nodes.val.length + 3 * batchSize bs ≤ TAG)
    (room : sparse = true → S.required_proofs.val.length + batchSize bs ≤ U32.max)
    {xs : Entries} (hx : xs.Perm t.entries) (valid : List UEntry → List Ticket → Prop)
    (hvalid : ∀ us rs, Requests S.arena S.root [] us rs → valid us rs) :
    batchReads thresholds S bs ⦃ out => Readouts valid xs bs out ⦄ := by
  induction bs generalizing S t xs with
  | nil => simp [batchReads, Readouts]
  | cons b bs ih =>
    obtain ⟨us, epoch⟩ := b
    have hb := hfit (us, epoch) List.mem_cons_self
    have htail : BatchesFit bs := fun x h => hfit x (List.mem_cons_of_mem _ h)
    rw [batchSize] at cap room
    rw [batchReads]
    apply spec_bind (update_leaves_view S (t := t) (sparse := sparse) (by rw [hp]; exact ha)
      S.path.length_le us (by rw [hp]; exact fun x h => ⟨rfl, (hb x h).1⟩) (fun _ _ _ _ _ => hu)
      (by omega) (by intro he; have := room he; omega))
    rintro T ⟨hp', hu', hcache, hl, hkeep, rs, t', hr, hreq, ha', hm⟩
    obtain ⟨hs', hc'⟩ := hcache hs hc (fun x h => (hb x h).2)
    rw [hp, List.length_nil] at ha' hm
    rw [hp] at hreq
    have hperm := (fold_updates_perm _ hx).trans (hm.perm ha.canon ha'.canon)
    obtain ⟨f, u, ht, hview⟩ := ha'.den.unpack
    apply spec_bind (root_spec_effect ⟨T.arena, T.root, T.buffers, thresholds⟩ epoch u t' hview.hides _ _
      ha'.wf (ha'.upper hs') hc' (hu'.trans hu) ⟨f, ht⟩ (ha'.seekok.noSub _)
      (fun _ _ _ => ha'.seekok.noSub) ha'.canon (by rintro ⟨k, v⟩; exact ha'.keys k v)
      (prepare_paths ha'.canon ha'.keys hperm) hperm)
    rintro ⟨hash, U⟩ ⟨heffect, h, he, hbytes⟩
    dsimp only at heffect hbytes ⊢
    obtain ⟨ha'', hs'', hlen⟩ := heffect.single ha' hs'
    dsimp only at hlen
    have hroom : sparse = true → T.required_proofs.val.length + batchSize bs ≤ U32.max := by
      intro he
      have := room he
      have := hreq.length_le
      rw [hr, List.length_append]
      omega
    have hsafe := hkeep.trans heffect.protects
    simp only [uncurry_apply_pair]
    apply spec_bind (ih htail (arena.ArenaSparseSubtrie.mk U.upper_arena U.root T.path U.buffers T.required_proofs
      T.num_leaves T.num_dirty_leaves) (by simp [hp', hp]) heffect.mode ha'' hs'' heffect.cache
      (by simp only [arena.ArenaSparseSubtrie.arena._simpLemma_]; omega) hroom hperm
      (fun _ _ req => hvalid _ _ (req.before hsafe)))
    intro rest hh
    rw [spec_ok, hr, List.drop_left, Readouts]
    exact ⟨rs, hash, rest, h, rfl, hvalid _ _ hreq, he, hbytes, hh⟩

theorem batch_roots_spec (thresholds : arena.ArenaParallelismThresholds) (bs : List Batch)
    (hfit : BatchesFit bs) (S : Subtrie) (hp : S.path.nibbles = []) (hu : S.buffers.updates = none)
    {t : ATrie} (ha : AInv S.arena S.root 0 64 t) (hs : SmallLeaves S.arena) (hc : CacheOK S.arena)
    (cap : S.arena.nodes.val.length + 3 * batchSize bs ≤ TAG) {xs : Entries} (hx : xs.Perm t.entries) :
    batchRoots thresholds S bs ⦃ rs => BatchResults xs bs rs ⦄ := by
  unfold batchRoots
  apply spec_bind (batch_reads_spec thresholds bs hfit S hp hu ha hs hc cap (by simp) hx
    (Requests S.arena S.root []) (fun _ _ h => h))
  intro out h
  rw [spec_ok]
  refine (h.complete ?_).2
  intro us rs hr
  refine hr.none ?_
  rintro _ _ _ ⟨_, ⟨_, ht⟩, hblock⟩
  obtain ⟨_, ht'⟩ := ha.den
  rw [subtreeAt_det ht ht'] at hblock
  exact hblock.not_full ha.canon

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
