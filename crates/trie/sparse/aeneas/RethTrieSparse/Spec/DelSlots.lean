import RethTrieSparse.Spec.UpdState

/-! # Removing one dense child

Clearing a bit is the inverse of setting it. Use this fact at the dense index, at the
sixteen abstract slots, and to count how many nonempty children survive. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

/-- A deletion keeps the length invariant, including when it removes the final key. -/
theorem keysLen_del {t t' : ATrie} {k : List (Fin 16)} {n : Nat} (h : KeysLen t n)
    (hd : Del t t' k) : KeysLen t' n :=
  fun p w hp => h p w (((abstract.del_iff.mp hd) p w).mp hp).2

theorem del_leaf (k : List (Fin 16)) (v : ByteArray) : Del (.leaf k v) .empty k := by
  rw [abstract.del_iff]
  intro p w
  simp [ATrie.entries]
  tauto

theorem del_miss {t : ATrie} {k : List (Fin 16)} (h : ∀ w, (k, w) ∉ t.entries) : Del t t k := by
  rw [abstract.del_iff]
  exact fun _ w => ⟨fun hm => ⟨by rintro rfl; exact h w hm, hm⟩, And.right⟩

theorem Del.wrap {t t' : ATrie} {k : List (Fin 16)} (h : Del t t' k) (K : List (Fin 16)) :
    Del (abstract.wrap K t) (abstract.wrap K t') (K ++ k) := by
  by_cases hK : K = []
  · subst K; exact h
  · simp only [abstract.wrap, hK, ite_false]
    exact abstract.upd_ext h _

theorem Del.congr {t t' u : ATrie} {k : List (Fin 16)} (h : Del t t' k)
    (he : ∀ p w, (p, w) ∈ u.entries ↔ (p, w) ∈ t'.entries) : Del t u k :=
  fun p w => (he p w).trans (h p w)

/-! ## Clearing a mask bit and erasing its dense element -/

theorem unset_bit_spec (m : alloy_trie.mask.TrieMask) (x : Fin 16) (hx : m.bits.val.testBit x.val = true) :
    ∃ m', alloy_trie.mask.TrieMask.unset_bit m (model.nibbleU8 x) = ok m' ∧
      m'.bits.val.testBit x.val = false ∧ m.bits.val = m'.bits.val ||| 2 ^ x.val := by
  have hv : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  simp only [alloy_trie.mask.TrieMask.unset_bit, hv, x.isLt, _root_.dite_true]
  have hbit : ∀ i, (m.bits.bv &&& ~~~(BitVec.ofNat 16 (2 ^ x.val))).toNat.testBit i =
      (m.bits.val.testBit i && decide (i ≠ x.val)) := by
    intro i
    simp only [UScalar.val, BitVec.testBit_toNat, BitVec.getLsbD_and, BitVec.getLsbD_not,
      BitVec.getLsbD_ofNat, Nat.testBit_two_pow]
    by_cases hi : i < 16
    · by_cases he : i = x.val
      · simp [he, x.isLt]
      · simp [hi, he, Ne.symm he]
    · simp [BitVec.getLsbD_of_ge m.bits.bv i (by omega)]
  refine ⟨_, rfl, ?_, ?_⟩
  · exact (hbit x.val).trans (by simp)
  · apply Nat.eq_of_testBit_eq
    intro i
    rw [testBit_or_pow, show (⟨m.bits.bv &&& ~~~(BitVec.ofNat 16 (2 ^ x.val))⟩ : Std.U16).val =
      (m.bits.bv &&& ~~~(BitVec.ofNat 16 (2 ^ x.val))).toNat from rfl, hbit]
    by_cases he : i = x.val <;> simp [he, hx]

structure Erased (B B' : BranchData) (x : Fin 16) : Prop where
  cleared : (maskOf B').testBit x.val = false
  mask : maskOf B = maskOf B' ||| 2 ^ x.val
  children : childrenOf B' = (childrenOf B).eraseIdx (rank (maskOf B) x.val)
  dirty : B'.state = .Dirty

theorem remove_child_spec (B : BranchData) (x : Fin 16) (hx : (maskOf B).testBit x.val = true)
    (hl : (childrenOf B).length = popcount16 (maskOf B)) :
    ∃ B', arena.nodes.ArenaSparseNodeBranch.remove_child B (model.nibbleU8 x) = ok B' ∧ Erased B B' x := by
  have hv : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  obtain ⟨m', hm, hh, hback⟩ := unset_bit_spec B.state_mask x hx
  obtain ⟨r, hr, hnew⟩ := branch_child_idx_new_spec B.state_mask (model.nibbleU8 x) (by rw [hv]; exact x.isLt)
  rw [hv] at hr hnew
  have hbit : B.state_mask.bits.val.testBit x.val = true := hx
  have hlt : (UScalar.cast .Usize r).val < B.children.items.val.length := by
    rw [u8_cast_usize_val, hr]
    change rank (maskOf B) x.val < (childrenOf B).length
    rw [hl, ← setBits_length]; exact rank_lt_of_testBit x.isLt hx
  unfold arena.nodes.ArenaSparseNodeBranch.remove_child
  simp only [hnew, hbit, ite_true, bind_ok, core.option.Option.expect, Result.ofOption,
    arena.branch_child_idx.BranchChildIdx.get, smallvec.SmallVec.remove, dite_eq_left hlt, uncurry_apply_pair,
    arena.nodes.ArenaSparseNodeBranch.unset_child_bit, hm]
  refine ⟨_, rfl, hh, hback, ?_, rfl⟩
  simp [childrenOf, maskOf, hr]

theorem Erased.count {B B' : BranchData} {x} (h : Erased B B' x) :
    popcount16 (maskOf B) = popcount16 (maskOf B') + 1 := by
  rw [h.mask, popcount16_or_pow x.isLt h.cleared]

theorem Erased.length {B B' : BranchData} {x} (h : Erased B B' x)
    (hl : (childrenOf B).length = popcount16 (maskOf B)) :
    (childrenOf B').length = popcount16 (maskOf B') := by
  have hr : rank (maskOf B) x.val < (childrenOf B).length := by
    rw [hl, ← setBits_length]
    apply rank_lt_of_testBit x.isLt
    rw [h.mask, testBit_or_pow]; simp
  rw [h.children, List.length_eraseIdx_of_lt hr, hl, h.count]; omega

theorem Erased.child {B B' : BranchData} {x} (h : Erased B B' x) {i : Nat}
    (hi : (maskOf B').testBit i = true) :
    (childrenOf B')[rank (maskOf B') i]? = (childrenOf B)[rank (maskOf B) i]? := by
  have hne : i ≠ x.val := by rintro rfl; rw [h.cleared] at hi; cases hi
  rw [h.children, List.getElem?_eraseIdx, h.mask, rank_or_pow h.cleared, rank_or_pow h.cleared]
  rcases Nat.lt_or_gt_of_ne hne with hl | hl
  · simp [rank_lt_rank hl hi, Nat.not_lt.mpr hl.le]
  · simp [hl, Nat.not_lt_of_le (rank_le_rank (m := maskOf B') hl.le)]

theorem Erased.nodup {B B' : BranchData} {x} (h : Erased B B' x) (hu : IdxNodup (childrenOf B)) :
    IdxNodup (childrenOf B') := by
  rw [idxNodup_iff] at hu ⊢
  rw [h.children]; exact hu.sublist ((List.eraseIdx_sublist _ _).filter _)

theorem Erased.mem {B B' : BranchData} {x} (h : Erased B B' x) {c} (hc : c ∈ childrenOf B') :
    c ∈ childrenOf B := by
  rw [h.children] at hc; exact (List.eraseIdx_sublist _ _).subset hc

theorem Erased.absent {B B' : BranchData} {x} (h : Erased B B' x) (hu : IdxNodup (childrenOf B))
    {c : Idx} (hc : (childrenOf B)[rank (maskOf B) x.val]? = some c) (ht : c.val < TAG) :
    c ∉ childrenOf B' := by
  intro hm
  obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hm
  rw [h.children, List.getElem?_eraseIdx] at hi
  split at hi <;> have := hu _ _ c hi hc ht <;> omega

/-! ## Which children remain? -/

/-- The mask describes nonempty children, not just revealed children. This
also makes sense for the unary branch before compression. -/
structure LiveSlots (a : Arena) (B : BranchData) (f : Nat) (ts : List ATrie) : Prop where
  slots : slotsTree f a B 16 0 = some ts
  len : (childrenOf B).length = popcount16 (maskOf B)
  live : ∀ c ∈ childrenOf B, c.val < TAG → ∃ t, subtreeAt f a c = some t ∧ t ≠ .empty

theorem liveSlots_of {a : Arena} (hok : SeekOK a) (hne : ∀ w s, nodesView a w ≠ some (.EmptyRoot s))
    {f : Nat} {j : Idx} {B : BranchData} {ts : List ATrie}
    (hB : nodesView a j.val = some (.Branch B)) (hts : slotsTree f a B 16 0 = some ts) :
    LiveSlots a B f ts := by
  obtain ⟨hl, hocc⟩ := (hok _ _ hB).2.2.2 B rfl
  refine ⟨hts, hl, ?_⟩
  intro c hm hT
  obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
  have hdlt := (List.getElem?_eq_some_iff.mp hd).1
  rw [hl, ← setBits_length] at hdlt
  obtain ⟨c', hc', hslot⟩ := slot_of_dense hts hdlt
  rw [hd] at hc'; cases hc'
  have hl16 := (slotsTree_get hts).1
  have hi := setBits_get_lt hdlt
  rw [List.getElem?_eq_getElem (by omega), ite_eq_right (Nat.not_le_of_gt hT)] at hslot
  obtain ⟨n, hnc⟩ := hocc c hm hT
  exact ⟨_, hslot.symm, subtreeAt_ne_empty hnc (fun s he => hne _ _ (he ▸ hnc))
    (hok _ _ hnc).2.1 hslot.symm⟩

theorem slot_absent {a : Arena} {B : BranchData} {f : Nat} {ts : List ATrie}
    (hts : slotsTree f a B 16 0 = some ts) {i : Nat} (hi : i < 16) (hb : (maskOf B).testBit i = false) :
    ts[i]? = some .empty := by
  have h := (slotsTree_get hts).2 i hi
  simpa [slotTree, hb] using h.symm

theorem LiveSlots.at_bit {a : Arena} {B : BranchData} {f ts} (h : LiveSlots a B f ts)
    {x : Fin 16} (hb : (maskOf B).testBit x.val = true) :
    ∃ c t, (childrenOf B)[rank (maskOf B) x.val]? = some c ∧ ts[x.val]? = some t ∧ t ≠ .empty ∧
      (c.val < TAG → subtreeAt f a c = some t) ∧ (TAG ≤ c.val → ∃ r, t = .blinded r) := by
  obtain ⟨c, hc, hs⟩ := slot_of_dense h.slots (rank_lt_of_testBit x.isLt hb)
  rw [setBits_getElem_rank x.isLt hb] at hs
  by_cases ht : c.val < TAG
  · obtain ⟨t, hsub, hne⟩ := h.live c (List.mem_of_getElem? hc) ht
    exact ⟨_, _, hc, slot_child h.slots hb hc ht hsub, hne, fun _ => hsub, fun he => by omega⟩
  · have hl := (slotsTree_get h.slots).1
    rw [ite_eq_left (by omega), List.getElem?_eq_getElem (by omega)] at hs
    obtain ⟨r, -, he⟩ := Option.map_eq_some_iff.mp hs.symm
    exact ⟨_, blindedTree r, hc, by rw [he]; exact List.getElem?_eq_getElem _, by simp [blindedTree],
      fun he => by omega, fun _ => ⟨_, rfl⟩⟩

def CanonicalSlots (ds : List ATrie) : Prop := ∀ d ∈ ds, d ≠ .empty → Canonical d

theorem LiveSlots.count {a : Arena} {B : BranchData} {f ts ds} (h : LiveSlots a B f ts)
    (hv : Hides (.branch ts) (.branch ds)) (hc : CanonicalSlots ds) :
    (ds.filter (· matches .leaf .. | .ext .. | .branch ..)).length = popcount16 (maskOf B) := by
  let live := fun t : ATrie => t matches .leaf .. | .ext .. | .branch ..
  let get := fun i : Nat => ds[i]?.getD .empty
  obtain ⟨_, he, hl, hrel⟩ := Hides.branch_iff.mp hv; cases he
  have hl16 := hl.symm.trans (slotsTree_get h.slots).1
  have hg : (List.range 16).map get = ds := by
    apply List.ext_getElem
    · simp [hl16]
    · intro i _ hi
      rw [List.getElem_map, List.getElem_range]; simp [get, List.getElem?_eq_getElem hi]
  have he : (List.range 16).filter (live ∘ get) = setBits (maskOf B) := by
    refine List.filter_congr (fun i hi => ?_)
    have hi16 := List.mem_range.mp hi
    have hd := List.getElem?_eq_getElem (by omega : i < ds.length)
    simp only [Function.comp_apply, get, hd, Option.getD_some]
    cases hb : (maskOf B).testBit i with
    | false =>
      have he := (hrel _ _ _ (slot_absent h.slots hi16 hb) hd).empty_iff.mp rfl
      rw [he]
    | true =>
      obtain ⟨_, t, -, hslot, hne, -⟩ := h.at_bit (x := ⟨i, hi16⟩) hb
      exact (hc _ (List.getElem_mem _) (mt (hrel _ _ _ hslot hd).empty_iff.mpr hne)).isNode
  change (ds.filter live).length = _
  rw [← hg, List.filter_map, he, List.length_map, setBits_length]

theorem LiveSlots.canonical {a : Arena} {B : BranchData} {f ts ds} (h : LiveSlots a B f ts)
    (h2 : 2 ≤ popcount16 (maskOf B)) (hv : Hides (.branch ts) (.branch ds)) (hc : CanonicalSlots ds) :
    Canonical (.branch ds) := by
  obtain ⟨_, he, hl, -⟩ := Hides.branch_iff.mp hv; cases he
  exact .branch (hl.symm.trans (slotsTree_get h.slots).1) (le_trans h2 (le_of_eq (h.count hv hc).symm)) hc

theorem LiveSlots.erase {a b : Arena} {B B' : BranchData} {f ts} {x : Fin 16}
    (h : LiveSlots a B f ts) (he : Erased B B' x) (hb : BlindedLe a b)
    (ha : ∀ c ∈ childrenOf B', c.val < TAG → AgreeFrom a b c.val) :
    LiveSlots b B' f (ts.set x.val .empty) := by
  have hl := (slotsTree_get h.slots).1
  refine ⟨slotsTree_of_get (by simp [hl]) ?_, he.length h.len, ?_⟩
  · intro i hi
    rw [Nat.zero_add]
    by_cases hix : i = x.val
    · subst i
      rw [List.getElem?_set_self (by omega)]
      simp [slotTree, he.cleared]
    rw [List.getElem?_set_ne (Ne.symm hix)]
    have hbit : (maskOf B).testBit i = (maskOf B').testBit i := by
      rw [he.mask, testBit_or_pow]; simp [hix]
    cases hi' : (maskOf B').testBit i with
    | false => simp [slotTree, hi', slot_absent h.slots hi (hbit.trans hi')]
    | true =>
      obtain ⟨c, t, hc, hslot, -, hsub, -⟩ := h.at_bit (x := ⟨i, hi⟩) (hbit.trans hi')
      have hc' : (childrenOf B')[rank (maskOf B') i]? = some c := (he.child hi').trans hc
      change ts[i]? = some t at hslot
      have horig := (slotsTree_get h.slots).2 i hi
      change (childrenOf B)[rank (maskOf B) i]? = some c at hc
      by_cases ht : c.val < TAG
      · have hsub' := subtreeAt_frame hb (hsub ht) (ha c (List.mem_of_getElem? hc') ht)
        simp [slotTree, hi', hc', Nat.not_le_of_gt ht, hsub', hslot]
      · have hT := Nat.le_of_not_gt ht
        simp [slotTree, hbit.trans hi', hc, hT, hslot] at horig
        obtain ⟨r, hr, heq⟩ := horig
        simp [slotTree, hi', hc', hT, hslot, hb _ _ hr, heq]
  · intro c hc ht
    obtain ⟨t, hsub, hne⟩ := h.live _ (he.mem hc) ht
    exact ⟨t, subtreeAt_frame hb hsub (ha c hc ht), hne⟩

theorem BranchAt.full {a : Arena} {i j : Idx} {n : Node} {B : BranchData} {f t u}
    (h : BranchAt a i j n B) (hok : SeekOK a) (hne : ∀ w s, nodesView a w ≠ some (.EmptyRoot s))
    (ht : subtreeAt (f + 1) a i = some u) (hv : Hides u t) (hc : Canonical t) :
    ∃ ts, LiveSlots a B f ts ∧ u = abstract.wrap (shortKeyOf n) (.branch ts) ∧
      2 ≤ popcount16 (maskOf B) := by
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht h.node h.idx
  rw [h.branch] at hB0; cases hB0
  have hf := liveSlots_of hok hne h.branch hts
  have he := subtreeAt_det ht (h.denote hok hts)
  refine ⟨ts, hf, he, ?_⟩
  rw [he] at hv
  obtain ⟨ds, -, hd, hcd⟩ := hv.unwrap hc
  cases hcd with
  | branch _ h2 hall => exact le_trans h2 (le_of_eq (hf.count hd hall))

theorem BranchAt.child {a : Arena} {i j : Idx} {n : Node} {B : BranchData} (h : BranchAt a i j n B)
    {c : Idx} (hm : c ∈ childrenOf B) (ht : c.val < TAG) : ChildOf a j.val c.val :=
  .inr ⟨_, _, h.branch, hm, ht, rfl⟩

theorem BranchAt.reach {a : Arena} {i j : Idx} {n : Node} {B : BranchData} (h : BranchAt a i j n B) :
    Reach a i.val j.val := by
  rcases branchIdx_step h.node h.idx with he | hc
  · rw [he]; exact .refl
  · exact .single hc

theorem BranchAt.chain_edge {a : Arena} {i j : Idx} {n : Node} {B : BranchData} (h : BranchAt a i j n B)
    {c : Idx} (hm : c ∈ childrenOf B) (ht : c.val < TAG) :
    Relation.TransGen (ChildOf a) i.val c.val :=
  .tail' h.reach (h.child hm ht)

/-- A remaining sibling can be promoted when its node and backing branch are revealed. -/
def CanPromote (a : Arena) (c : Idx) : Prop :=
  c.val < TAG ∧ ∀ k r s, nodesView a c.val ≠ some (.Extension k (.Blinded r) s)

/-- A unary branch is represented only transiently while a deletion is in progress. -/
structure Sole (a : Arena) (B : BranchData) (f : Nat) (ts : List ATrie)
    (x : Fin 16) (c : Idx) (t : ATrie) : Prop where
  bits : setBits (maskOf B) = [x.val]
  children : childrenOf B = [c]
  tag : c.val < TAG
  sub : subtreeAt f a c = some t
  live : t ≠ .empty
  ready : CanPromote a c
  slots : slotsTree f a B 16 0 = some ts
  slot : ts[x.val]? = some t

theorem LiveSlots.one {a : Arena} {B : BranchData} {f : Nat} {ts : List ATrie}
    (h : LiveSlots a B f ts) (h1 : popcount16 (maskOf B) = 1)
    (hp : ∀ c ∈ childrenOf B, CanPromote a c) : ∃ x c t, Sole a B f ts x c t := by
  obtain ⟨i, hi⟩ := List.length_eq_one_iff.mp ((setBits_length _).trans h1)
  obtain ⟨c, hc⟩ := List.length_eq_one_iff.mp (h.len.trans h1)
  have hi0 : 0 < (setBits (maskOf B)).length := by simp [hi]
  have hi' : (setBits (maskOf B))[0] = i := by simp [hi]
  have hi16 := setBits_get_lt hi0
  have hr := rank_setBits_get hi0
  have hb := testBit_setBits_get hi0
  rw [hi'] at hi16 hr hb
  obtain ⟨c', t, hc', hslot, hne, hs, -⟩ := h.at_bit (x := ⟨i, hi16⟩) hb
  change (childrenOf B)[rank (maskOf B) i]? = some c' at hc'
  rw [hc, hr] at hc'; simp only [List.getElem?_cons_zero, Option.some.injEq] at hc'; subst c'
  have hy := hp c (by simp [hc])
  exact ⟨⟨i, hi16⟩, c, t, hi, hc, hy.1, hs hy.1, hne, hy, h.slots, hslot⟩

/-- Prefixing a nibble (and any extension above it) merges short keys rather than creating
a noncanonical pair of consecutive extensions. -/
def prependKey (k : List (Fin 16)) : ATrie → ATrie
  | .leaf l v => .leaf (k ++ l) v
  | .ext l t => .ext (k ++ l) t
  | t => .ext k t

theorem prepend_canon {k : List (Fin 16)} (hk : k ≠ []) {t : ATrie} (ht : Canonical t) :
    Canonical (prependKey k t) := by
  cases ht with
  | leaf h => exact .leaf h
  | ext _ hb hc => exact .ext (by simp [hk]) hb hc
  | branch h h2 hcs => exact .ext hk rfl (.branch h h2 hcs)

theorem prepend_mem {t : ATrie} (k p : List (Fin 16)) (w : ByteArray) :
    (p, w) ∈ (prependKey k t).entries ↔ ∃ r, p = k ++ r ∧ (r, w) ∈ t.entries := by
  cases t with
  | leaf => simp [prependKey, ATrie.entries]
  | ext =>
    rw [prependKey, abstract.mem_ext_iff]
    simp only [abstract.mem_ext_iff]
    constructor
    · rintro ⟨r, rfl, hr⟩; exact ⟨_, List.append_assoc .., r, rfl, hr⟩
    · rintro ⟨_, rfl, r, rfl, hr⟩; exact ⟨r, (List.append_assoc ..).symm, hr⟩
  | _ => exact abstract.mem_ext_iff _ _ _ _

end reth_trie_sparse.spec
