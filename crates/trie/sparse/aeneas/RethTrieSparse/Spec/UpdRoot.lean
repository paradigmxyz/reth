import RethTrieSparse.Spec.UpdLoop
import RethTrieSparse.Spec.Root

/-! # From a batch of leaf updates to the Ethereum root

Updates use paths that are already hashed. Apply them directly to a list of key/value pairs,
pack the paths to bytes, and ask EthLib for the root without hashing the keys a second time. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

open EthLib.Base EthLib.Execution.Trie

abbrev Entries := List (List Nibble × ByteArray)

/-- Independent list model. A write first drops the old binding. -/
def applyEntry (base : Nat) (xs : Entries) (x : UEntry) : Entries :=
  match x.2.2 with
  | .Touched => xs
  | .Changed v =>
    let k := x.2.1.nibbles.drop base
    let rest := xs.filter (fun p => p.1 ≠ k)
    if v.val = [] then rest else (k, model.toBytes v.val) :: rest

theorem applyEntry_nodup {xs : Entries} (base : Nat) (x : UEntry) (h : xs.Nodup) :
    (applyEntry base xs x).Nodup := by
  unfold applyEntry
  split
  · exact h
  · dsimp only
    split
    · exact h.filter _
    · exact List.nodup_cons.mpr ⟨by simp, h.filter _⟩

theorem applyEntry_step {base : Nat} {xs : Entries} {x : UEntry} {t tm : ATrie}
    (hu : UpdOf x.2.2 (x.2.1.nibbles.drop base) t tm)
    (he : ∀ z, z ∈ xs ↔ z ∈ t.entries) : ∀ z, z ∈ applyEntry base xs x ↔ z ∈ tm.entries := by
  obtain ⟨key, fp, upd⟩ := x
  rintro ⟨p, w⟩
  cases upd with
  | Touched =>
    change tm = t at hu; subst tm; exact he _
  | Changed v =>
    by_cases hv : v.val = []
    · simp only [UpdOf, hv, ite_true, abstract.del_iff] at hu
      rw [hu p w]
      simp only [applyEntry, hv, ite_true, List.mem_filter, decide_eq_true_eq, he, ne_eq]
      tauto
    · simp only [UpdOf, hv, ite_false] at hu
      rw [hu p w]
      simp only [applyEntry, hv, ite_false, List.mem_cons, Prod.mk.injEq, List.mem_filter, decide_eq_true_eq,
        he, ne_eq]
      tauto

theorem entries_nodup {t : ATrie} (h : t = .empty ∨ Canonical t) : t.entries.Nodup := by
  rcases h with rfl | h
  · simp [ATrie.entries]
  · exact List.Nodup.of_map Prod.fst h.nodup_keys

theorem UpdsOf.perm {base : Nat} {us : List UEntry} {t t' : ATrie}
    (h : UpdsOf base us t t')
    (hc : t = .empty ∨ Canonical t) (hc' : t' = .empty ∨ Canonical t') :
    (us.foldl (applyEntry base) t.entries).Perm t'.entries := by
  suffices ∀ xs : Entries, xs.Nodup → (∀ z, z ∈ xs ↔ z ∈ t.entries) →
      (us.foldl (applyEntry base) xs).Perm t'.entries from
    this _ (entries_nodup hc) (fun _ => .rfl)
  clear hc
  induction us generalizing t with
  | nil =>
    intro xs hxs he
    change t' = t at h; subst t'
    exact (List.perm_ext_iff_of_nodup hxs (entries_nodup hc')).mpr he
  | cons x us ih =>
    intro xs hxs he
    obtain ⟨tm, hu, hus⟩ := h
    exact ih hus _ (applyEntry_nodup base x hxs) (applyEntry_step hu he)

theorem values_full {t : ATrie} (h : Canonical t) : ∀ x ∈ t.entries, x.2.size ≠ 0 := by
  induction h with
  | leaf h => intro x hx; simp [ATrie.entries] at hx; subst x; exact h
  | ext _ _ _ ih =>
    rintro ⟨p, w⟩ hx
    obtain ⟨q, -, hq⟩ := (abstract.mem_ext_iff _ _ _ _).mp hx
    exact ih (q, w) hq
  | branch hl _ _ ih =>
    rintro ⟨p, w⟩ hx
    obtain ⟨n, c, q, hn, -, hq⟩ := (abstract.mem_branch_iff hl _ _).mp hx
    have hne : c ≠ .empty := by rintro rfl; simp [ATrie.entries] at hq
    exact ih _ (List.mem_of_getElem? hn) hne (q, w) hq

def pathBytes (k : List Nibble) : ByteArray :=
  if h : k.length % 2 = 0 then ⟨⟨packNibbles k h⟩⟩ else .empty

/-- EthLib input for pre-hashed paths: no extra Keccak on the keys. -/
def pathTrie (xs : Entries) : Trie :=
  ⟨false, xs.map fun x => (pathBytes x.1, x.2)⟩

theorem prepare_paths {t : ATrie} (hc : t = .empty ∨ Canonical t) (hk : KeysLen t 64)
    {xs : Entries} (hp : xs.Perm t.entries) :
    prepareData abstract.keccak (pathTrie xs).data (pathTrie xs).secured = .ok xs := by
  have full : ∀ x ∈ xs, x.2.size ≠ 0 := by
    intro x hx
    have hm := hp.mem_iff.mp hx
    rcases hc with rfl | h
    · simp [ATrie.entries] at hm
    · exact values_full h x hm
  rw [prepareData_eq_keyPath _ _ (by
    intro y hy
    obtain ⟨x, hx, rfl⟩ := List.mem_map.mp hy
    exact full x hx)]
  simp only [pathTrie, List.map_map, Except.ok.injEq]
  refine List.map_congr_left (g := id) ?_ |>.trans (List.map_id _)
  rintro ⟨k, v⟩ hm
  have h64 := hk k v (hp.mem_iff.mp hm)
  have he : k.length % 2 = 0 := by omega
  simp [Function.comp, keyPath_eq, pathBytes, he, bytesToNibbleList_packNibbles]

theorem SeekOK.noSub {a : Arena} (h : SeekOK a) : ∀ i s, nodesView a i ≠ some (.Subtrie s) :=
  fun _ s hs => (h _ _ hs).2.1 s rfl

theorem AInv.upper {a : Arena} {root base L t sparse} (h : AInv a root base L t sparse) (hs : SmallLeaves a) :
    UpperNodesOK a := by
  intro i n hn
  obtain ⟨ht, hsub, hext, hbr⟩ := h.seekok i n hn
  refine ⟨fun s v k he => hs i s v k (he ▸ hn), fun k c s he => (hext k c s he).1,
    fun s he => absurd he (hsub s), ht, fun B hb => ⟨(hbr B hb).1, ?_⟩⟩
  intro c hc hlt m hm st he
  have hr := h.emp _ st (he ▸ hm)
  exact h.free i (.inr ⟨B, c, hb ▸ hn, hc, hlt, hr⟩)

theorem AInv.subReady {S : Subtrie} {t : ATrie} {sparse : Bool}
    (h : AInv S.arena S.root S.path.nibbles.length 64 t sparse)
    (hs : SmallLeaves S.arena) (hc : CacheOK S.arena) (hu : S.buffers.updates = none) (hne : t ≠ .empty) :
    SubReady S := by
  have hcan := h.canon.resolve_left hne
  have ht := height_le_of_keys hcan (n := 64 - S.path.nibbles.length) (by rintro ⟨k, v⟩; exact h.keys k v)
  obtain ⟨rn, hn⟩ := h.root_occ
  obtain ⟨f, u, hu', hv⟩ := h.den.unpack
  have hh := hv.hides.height_le
  refine ⟨nodesOK_of_hashed (h.upper hs) (UpperSim.refl _) (fun _ _ _ h0 _ => absurd h0 (h.seekok.noSub _ _)),
    h.wf, hc, hu, ⟨u, ⟨f, hu'⟩, by have := S.path.length_le; omega⟩, rn, hn, (h.seekok _ _ hn).2.1, ?_⟩
  intro st he
  exact hne (hv.hides.empty_iff.mp (subtreeAt_emptyRoot (he ▸ hn) hu'))

/-- After updating a subtrie, every cached reference is right, and a nonempty result can be
hashed by the subtrie pass. The empty result is a valid standalone root. -/
theorem update_leaves_ready (S : Subtrie) {t : ATrie} (hA : AInv S.arena S.root S.path.nibbles.length 64 t)
    (hs : SmallLeaves S.arena) (hc : CacheOK S.arena) (hu : S.buffers.updates = none) (us : Slice UEntry)
    (hok : ∀ x ∈ us.val, UpdOK S.path.nibbles.length 64 S.path.nibbles x) (hv : ∀ x ∈ us.val, ValueFits x.2.2)
    (hcap : S.arena.nodes.val.length + 3 * us.val.length ≤ TAG) :
    arena.ArenaSparseSubtrie.update_leaves S us ⦃ S' =>
      S'.path = S.path ∧ S'.required_proofs = S.required_proofs ∧ S'.buffers.updates = none ∧
      UpperNodesOK S'.arena ∧ CacheOK S'.arena ∧ ∃ t', AInv S'.arena S'.root S.path.nibbles.length 64 t' ∧
        UpdsOf S.path.nibbles.length us.val t t' ∧ (t' ≠ .empty → SubReady S') ⦄ := by
  apply spec_mono (update_leaves_spec S hA S.path.length_le us hok (fun _ _ _ _ _ => hu) hcap)
  rintro S' ⟨hp, hr, hb, hcache, -, t', ha, hm⟩
  obtain ⟨hs', hc'⟩ := hcache hs hc hv
  have hu' := hb.trans hu
  refine ⟨hp, hr, hu', ha.upper hs', hc', t', ha, hm, ?_⟩
  exact AInv.subReady (S := S') (t := t') (sparse := false) (by rw [hp]; exact ha) hs' hc' hu'

/-- **Updating an arena, then reading its root gives EthLib's root of the updated entries.**
The subtrie is rooted at the empty path; use its returned arena, index and buffers as the
upper trie. No subtries can occur here, so this needs no hypothesis about parallel hashing. -/
theorem update_leaves_root (S : Subtrie) (hpath : S.path.nibbles = []) {t : ATrie}
    (hA : AInv S.arena S.root 0 64 t) (hs : SmallLeaves S.arena) (hc : CacheOK S.arena)
    (hu : S.buffers.updates = none) (us : Slice UEntry) (hok : ∀ x ∈ us.val, UpdOK 0 64 [] x)
    (hv : ∀ x ∈ us.val, ValueFits x.2.2) (hcap : S.arena.nodes.val.length + 3 * us.val.length ≤ TAG)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : traits.TrieNodeEpoch) :
    (do
      let S' ← arena.ArenaSparseSubtrie.update_leaves S us
      arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
        ⟨S'.arena, S'.root, S'.buffers, thresholds⟩ epoch) ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie (us.val.foldl (applyEntry 0) t.entries)) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  apply spec_bind (update_leaves_ready S (t := t) (by rw [hpath]; exact hA) hs hc hu us
    (by rw [hpath]; exact hok) hv hcap)
  rintro S' ⟨-, -, hu', hupper, hc', t', ha, hm, -⟩
  rw [hpath, List.length_nil] at ha hm
  have hp := hm.perm hA.canon ha.canon
  exact root_spec_of_keys _ epoch t' _ _ ha.wf hupper hc' hu' ha.den (ha.seekok.noSub _)
    (fun _ _ _ => ha.seekok.noSub) ha.canon (by rintro ⟨k, v⟩; exact ha.keys k v)
    (prepare_paths ha.canon ha.keys hp) hp (.inl ha.seekok.noSub)

end reth_trie_sparse.spec
