import RethTrieSparse.Spec.UpdRoot

/-! # Local certificates for a partially revealed arena -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- A ghost assignment of a completed trie to every occupied slot. It is immaterial
what it assigns to free slots. There is no assumption about the root hash. -/
abbrev Image := Nat → ATrie

def MatchesRef (r : RlpNode) (t : ATrie) : Prop :=
  t ≠ .empty ∧ t.ref = .ok (model.toBytes r.bytes)

theorem MatchesRef.hides {r t} (h : MatchesRef r t) : Hides (blindedTree r) t :=
  .stub h.1 h.2

theorem MatchesRef.cached {r t} (h : MatchesRef r t) : cachedRef t = some r.bytes := by
  rw [← h.hides.cachedRef_eq]
  exact congrArg some (ofBytes_toBytes r.bytes)

abbrev Child := arena.node_arena.BranchChild

/-- A dense child is either a live handle with the right bytes or an occupied node
with the right image. In either case a set bit represents a nonempty child. -/
def Target (a : Arena) (σ : Image) (c : Child) (t : ATrie) : Prop :=
  if TAG ≤ c.val then ∃ r, blindedView a (c.val - TAG) = some r ∧ MatchesRef r t
  else (∃ n, nodesView a c.val = some n) ∧ σ c.val = t ∧ t ≠ .empty

structure Slots (B : BranchData) (ts : List ATrie) (R : Nat → Child → ATrie → Prop) : Prop where
  len : ts.length = 16
  dense : (childrenOf B).length = (setBits (maskOf B)).length
  atBit : ∀ i, i < 16 → (maskOf B).testBit i = true →
    ∃ c t, (childrenOf B)[rank (maskOf B) i]? = some c ∧ ts[i]? = some t ∧ R (rank (maskOf B) i) c t
  absent : ∀ i, i < 16 → (maskOf B).testBit i = false → ts[i]? = some .empty

abbrev BranchImage (a : Arena) (σ : Image) (B : BranchData) (ts : List ATrie) :=
  Slots B ts (fun _ => Target a σ)

theorem Slots.child {B ts R} (h : Slots B ts R) {d : Nat} {c : Child}
    (hc : (childrenOf B)[d]? = some c) : ∃ t, R d c t := by
  have hd := (List.getElem?_eq_some_iff.mp hc).1
  rw [h.dense] at hd
  obtain ⟨z, t, hz, -, ht⟩ := h.atBit _ (setBits_get_lt hd) (testBit_setBits_get hd)
  rw [rank_setBits_get hd, hc] at hz
  rw [rank_setBits_get hd, ← Option.some.inj hz] at ht
  exact ⟨_, ht⟩

inductive NodeImage (a : Arena) (σ : Image) : Node → ATrie → Prop where
  | empty (s) : NodeImage a σ (.EmptyRoot s) .empty
  | leaf (s) (v : alloc.vec.Vec U8) (k : nybbles.nibbles.Nibbles)
      (small : v.val.length < 2 ^ 30) :
      NodeImage a σ (.Leaf s v k) (.leaf k.nibbles (model.toBytes v.val))
  | blinded (s) (k : nybbles.nibbles.Nibbles) (r : RlpNode) {t}
      (key : k.nibbles ≠ []) (ref : MatchesRef r t) :
      NodeImage a σ (.Extension k (.Blinded r) s) (.ext k.nibbles t)
  | ext (s) (k : nybbles.nibbles.Nibbles) (j : arena.node_arena.Index)
      (key : k.nibbles ≠ []) (occ : ∃ B, nodesView a j.val = some (.Branch B)) :
      NodeImage a σ (.Extension k (.Revealed j) s) (.ext k.nibbles (σ j.val))
  | branch {B ts} (slots : BranchImage a σ B ts) : NodeImage a σ (.Branch B) (.branch ts)

def StateFits (n : Node) (t : ATrie) : Prop :=
  ∀ r ep, stateOf n = some (.Cached r ep) → cachedRef t = some r.bytes

def Realizes (a : Arena) (σ : Image) : Prop :=
  ∀ i n, nodesView a i = some n → NodeImage a σ n (σ i) ∧ StateFits n (σ i)

theorem Realizes.seek {a σ} (h : Realizes a σ) : SeekOK a := by
  intro i n hn
  have h0 := (h i n hn).1
  generalize σ i = t at h0
  cases h0 with
  | empty | leaf => simp
  | blinded _ _ _ hk _ => simp [hk]
  | ext _ _ _ hk ho => simpa [hk] using ho
  | @branch B ts hb =>
    refine ⟨by simp, by simp, by simp, ?_⟩
    intro B' heq; cases heq
    refine ⟨hb.dense, ?_⟩
    intro c hc hl
    obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hc
    obtain ⟨_, ht⟩ := hb.child hd
    rw [Target, ite_eq_right (Nat.not_le.mpr hl)] at ht
    exact ht.1

theorem Realizes.upper {a σ} (h : Realizes a σ) : UpperNodesOK a := by
  intro i n hn
  obtain ⟨ht, hs, he, hb⟩ := h.seek i n hn
  refine ⟨?_, fun _ _ _ hh => (he _ _ _ hh).1, fun _ hh => absurd hh (hs _), ht, ?_⟩
  · rintro s v k rfl
    have hi := (h _ _ hn).1
    generalize σ i = t at hi
    cases hi; assumption
  · rintro B rfl
    refine ⟨(hb B rfl).1, ?_⟩
    rintro c hc hl _ hm s rfl
    have hi := (h _ _ hn).1
    have hj := (h _ _ hm).1
    generalize σ i = u at hi
    generalize heq : σ c.val = t at hj
    cases hj
    cases hi with
    | branch hh =>
      obtain ⟨_, hd⟩ := List.mem_iff_getElem?.mp hc
      obtain ⟨_, hx⟩ := hh.child hd
      rw [Target, ite_eq_right (Nat.not_le.mpr hl)] at hx
      exact hx.2.2 (hx.2.1.symm.trans heq)


theorem branch_view {a σ B ts f} (h : BranchImage a σ B ts)
    (hf : height (.branch ts) < f + 1)
    (ih : ∀ (i : arena.node_arena.Index) n, nodesView a i.val = some n → height (σ i.val) < f →
      ∃ v, subtreeAt f a i = some v ∧ Hides v (σ i.val)) :
    ∃ v, branchTree f a B = some v ∧ Hides v (.branch ts) := by
  have hall : ∀ i : Fin 16, ∃ v, slotTree f a B i.val = some v ∧
      ∀ t, ts[i.val]? = some t → Hides v t := by
    intro i
    rw [slotTree]
    cases hb : (maskOf B).testBit i.val with
    | false =>
      simp only [Bool.false_eq_true, ↓reduceIte]
      exact ⟨.empty, rfl, fun t ht => by rw [h.absent _ i.isLt hb] at ht; cases ht; exact .refl _⟩
    | true =>
      obtain ⟨c, t, hc, ht, htar⟩ := h.atBit _ i.isLt hb
      simp only [hc, ↓reduceIte]
      unfold Target at htar
      split
      · rename_i hbl
        rw [ite_eq_left hbl] at htar
        obtain ⟨r, hr, href⟩ := htar
        rw [hr]
        exact ⟨_, rfl, fun d hd => by rw [ht] at hd; cases hd; exact href.hides⟩
      · rename_i hlt
        simp only [hlt, ↓reduceIte] at htar
        obtain ⟨⟨n, hn⟩, heq, -⟩ := htar
        have hh := height_le_heightList (List.mem_of_getElem? ht)
        rw [height] at hf
        obtain ⟨v, hv, hv'⟩ := ih c n hn (by rw [heq]; omega)
        exact ⟨v, hv, fun d hd => by rw [ht] at hd; cases hd; exact heq ▸ hv'⟩
  choose V hV hH using hall
  refine ⟨.branch (List.ofFn V), ?_, .branch (by simp [h.len]) ?_⟩
  · rw [branchTree, slotsTree_of_get (ts := List.ofFn V) (by simp) (by
      intro i hi
      simpa only [Nat.zero_add, List.getElem?_ofFn, hi, ↓reduceDIte] using hV ⟨i, hi⟩)]
    rfl
  · intro i v t hv ht
    have hi : i < 16 := by simpa [h.len] using (List.getElem?_eq_some_iff.mp ht).1
    simp only [List.getElem?_ofFn, hi, ↓reduceDIte, Option.some.injEq] at hv
    subst v
    exact hH ⟨i, hi⟩ _ ht

/-- The local conditions suffice to run the recursive interpretation without running
out of fuel. Each recursive step consumes at least one nibble of the completed image. -/
theorem Realizes.view {a σ} (h : Realizes a σ) (f : Nat) (i : arena.node_arena.Index) (n : Node)
    (hn : nodesView a i.val = some n) (hf : height (σ i.val) < f) :
    ∃ v, subtreeAt f a i = some v ∧ Hides v (σ i.val) := by
  induction f generalizing i n with
  | zero => omega
  | succ f ih =>
    have hi := (h _ _ hn).1
    rw [subtreeAt, hn]
    generalize σ i.val = t at hi hf ⊢
    cases hi with
    | empty | leaf => exact ⟨_, rfl, .refl _⟩
    | blinded _ _ _ _ hr => exact ⟨_, rfl, .ext hr.hides⟩
    | branch hb => exact branch_view hb hf ih
    | ext s k j hk ho =>
      obtain ⟨B, hb⟩ := ho
      have hj := (h _ _ hb).1
      generalize σ j.val = t at hj hf ⊢
      cases hj with
      | branch hB =>
        rw [height] at hf
        have hk' := List.length_pos_iff.mpr hk
        obtain ⟨v, hv, hh⟩ := branch_view hB (f := f) (by omega) ih
        exact ⟨_, by simp [hb, hv], .ext hh⟩

theorem Realizes.denotes {a σ} (h : Realizes a σ) {i : arena.node_arena.Index}
    {n} (hn : nodesView a i.val = some n) : ∃ v, Denotes a i v ∧ Hides v (σ i.val) := by
  obtain ⟨v, hd, hv⟩ := h.view (height (σ i.val) + 1) i _ hn (by omega)
  exact ⟨v, ⟨_, hd⟩, hv⟩

theorem Realizes.cache {a σ} (h : Realizes a σ) : CacheOK a := by
  intro f i t n r ep ht hn hs
  obtain ⟨v, ⟨_, hv⟩, hh⟩ := h.denotes (i := i) hn
  rw [subtreeAt_det ht hv, hh.cachedRef_eq]
  exact (h _ _ hn).2 _ _ hs

/-- An occupied slot with a canonical, full-key image may be used as an upper root. -/
theorem root_of_image (S : Subtrie) {σ} (hw : Wf S.arena) (hi : Realizes S.arena σ)
    (ho : ∃ n, nodesView S.arena S.root.val = some n) (hu : S.buffers.updates = none) {t : ATrie}
    (he : σ S.root.val = t) (hc : t = .empty ∨ Canonical t) (hk : KeysLen t 64)
    (thresholds : arena.ArenaParallelismThresholds) (epoch : traits.TrieNodeEpoch) :
    arena.ArenaParallelSparseTrie.Insts.Reth_trie_sparseTraitsSparseTrie.root
      ⟨S.arena, S.root, S.buffers, thresholds⟩ epoch ⦃ r =>
      ∃ h, EthLib.Execution.Trie.root abstract.keccak (pathTrie t.entries) = .ok h ∧
        model.toBytes r.1.val = ⟨h.toArray⟩ ⦄ := by
  obtain ⟨_, hn⟩ := ho
  obtain ⟨v, hv, hh⟩ := hi.denotes (i := S.root) hn
  rw [he] at hh
  exact root_spec_sparse _ epoch v t hh _ _ hw hi.upper hi.cache hu hv (hi.seek.noSub _)
    (fun _ _ _ => hi.seek.noSub) hc (by rintro ⟨k, v⟩; exact hk k v)
    (prepare_paths hc hk (.refl _)) (.refl _) (.inl hi.seek.noSub)

end reth_trie_sparse.spec
