import RethTrieSparse.Spec.UpdState

/-! # Removing one dense child

Clearing a bit is the inverse of setting it. Use this fact at the dense index, at the
sixteen abstract slots, and to count how many nonempty children survive. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical Del)

abbrev Idx := arena.node_arena.Index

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

/-! ## How many canonical children remain? -/

/-- All present slots are fully revealed canonical subtrees. Unlike a canonical branch,
this also makes sense for the temporary unary branch just before compression. -/
structure FullSlots (a : Arena) (B : BranchData) (f : Nat) (ts : List ATrie) : Prop where
  slots : slotsTree f a B 16 0 = some ts
  len : (childrenOf B).length = popcount16 (maskOf B)
  live : ∀ c ∈ childrenOf B, c.val < TAG ∧ ∃ t, subtreeAt f a c = some t ∧ Canonical t

theorem fullSlots_of {a : Arena} (hok : SeekOK a) (hne : ∀ w s, nodesView a w ≠ some (.EmptyRoot s))
    {f : Nat} {i j : Idx} {nod : Node} {B : BranchData} {ts : List ATrie} {t : ATrie}
    (ht : subtreeAt (f + 1) a i = some t) (hn : nodesView a i.val = some nod) (hj : branchIdxOf nod i = some j)
    (hB : nodesView a j.val = some (.Branch B)) (hts : slotsTree f a B 16 0 = some ts) (hc : Canonical t) :
    FullSlots a B f ts := by
  obtain ⟨hl, hocc⟩ := (hok _ _ hB).2.2.2 B rfl
  refine ⟨hts, hl, ?_⟩
  intro c hm
  obtain ⟨d, hd⟩ := List.mem_iff_getElem?.mp hm
  have hdlt := (List.getElem?_eq_some_iff.mp hd).1
  rw [hl, ← setBits_length] at hdlt
  obtain ⟨c', hc', hslot⟩ := slot_of_dense hts hdlt
  rw [hd] at hc'; cases hc'
  obtain ⟨hl16, -⟩ := slotsTree_get hts
  have hi := setBits_get_lt hdlt
  have hlt : (setBits (maskOf B))[d] < ts.length := by omega
  rw [List.getElem?_eq_getElem hlt] at hslot
  have hcan := canonical_slots ht hn hj hB hts hc _ (List.getElem_mem hlt)
  split at hslot
  · obtain ⟨r, -, hr⟩ := Option.map_eq_some_iff.mp hslot.symm
    have := hcan (by rw [← hr]; simp [blindedTree])
    rw [← hr] at this; cases this
  · have hT : c.val < TAG := by omega
    obtain ⟨n, hnc⟩ := hocc c hm hT
    exact ⟨hT, _, hslot.symm, hcan (subtreeAt_ne_empty hnc (fun s he => hne _ _ (he ▸ hnc))
      (hok _ _ hnc).2.1 hslot.symm)⟩

theorem slot_absent {a : Arena} {B : BranchData} {f : Nat} {ts : List ATrie}
    (hts : slotsTree f a B 16 0 = some ts) {i : Nat} (hi : i < 16) (hb : (maskOf B).testBit i = false) :
    ts[i]? = some .empty := by
  have h := (slotsTree_get hts).2 i hi
  simpa [slotTree, hb] using h.symm

theorem FullSlots.at_bit {a : Arena} {B : BranchData} {f : Nat} {ts : List ATrie}
    (h : FullSlots a B f ts) {x : Fin 16} (hb : (maskOf B).testBit x.val = true) :
    ∃ c t, (childrenOf B)[rank (maskOf B) x.val]? = some c ∧ c.val < TAG ∧
      subtreeAt f a c = some t ∧ ts[x.val]? = some t ∧ Canonical t := by
  obtain ⟨c, hc, -⟩ := slot_of_dense h.slots (rank_lt_of_testBit x.isLt hb)
  obtain ⟨ht, t, hsub, hcan⟩ := h.live c (List.mem_of_getElem? hc)
  exact ⟨c, t, hc, ht, hsub, slot_child h.slots hb hc ht hsub, hcan⟩

theorem FullSlots.count {a : Arena} {B : BranchData} {f : Nat} {ts : List ATrie}
    (h : FullSlots a B f ts) :
    (ts.filter (· matches .leaf .. | .ext .. | .branch ..)).length = popcount16 (maskOf B) := by
  let live := fun t : ATrie => t matches .leaf .. | .ext .. | .branch ..
  let get := fun i : Nat => ts[i]?.getD .empty
  have hl := (slotsTree_get h.slots).1
  have hg : (List.range 16).map get = ts := by
    apply List.ext_getElem
    · simp [hl]
    · intro i _ hi
      rw [List.getElem_map, List.getElem_range]; simp [get, List.getElem?_eq_getElem hi]
  have he : (List.range 16).filter (live ∘ get) = setBits (maskOf B) := by
    refine List.filter_congr (fun i hi => ?_)
    have hi16 := List.mem_range.mp hi
    cases hb : (maskOf B).testBit i with
    | false => simp [get, slot_absent h.slots hi16 hb, live]
    | true =>
      obtain ⟨c, t, -, -, -, hslot, hc⟩ := h.at_bit (x := ⟨i, hi16⟩) hb
      change ts[i]? = some t at hslot
      simp only [Function.comp_apply, get, hslot, Option.getD_some]
      exact hc.isNode
  change (ts.filter live).length = _
  rw [← hg, List.filter_map, he, List.length_map, setBits_length]

theorem FullSlots.canonical {a : Arena} {B : BranchData} {f : Nat} {ts : List ATrie}
    (h : FullSlots a B f ts) (h2 : 2 ≤ popcount16 (maskOf B)) : Canonical (.branch ts) := by
  have hl := (slotsTree_get h.slots).1
  refine .branch hl (le_trans h2 (le_of_eq h.count.symm)) ?_
  intro t ht hne
  obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp ht
  have hi16 : i < 16 := by have := (List.getElem?_eq_some_iff.mp hi).1; omega
  cases hb : (maskOf B).testBit i with
  | false =>
    rw [slot_absent h.slots hi16 hb] at hi; cases hi; exact absurd rfl hne
  | true =>
    obtain ⟨_, t', -, -, -, hslot, hc⟩ := h.at_bit (x := ⟨i, hi16⟩) hb
    change ts[i]? = some t' at hslot
    rw [hi] at hslot; cases hslot; exact hc

theorem FullSlots.erase {a b : Arena} {B B' : BranchData} {f : Nat} {ts : List ATrie} {x : Fin 16}
    (h : FullSlots a B f ts) (he : Erased B B' x) (hb : BlindedLe a b)
    (ha : ∀ c ∈ childrenOf B', AgreeFrom a b c.val) : FullSlots b B' f (ts.set x.val .empty) := by
  have hl := (slotsTree_get h.slots).1
  have live : ∀ c ∈ childrenOf B', c.val < TAG ∧ ∃ t, subtreeAt f b c = some t ∧ Canonical t := by
    intro c hc
    obtain ⟨ht, t, hsub, hcan⟩ := h.live _ (he.mem hc)
    exact ⟨ht, t, subtreeAt_frame hb hsub (ha c hc), hcan⟩
  refine ⟨slotsTree_of_get (by simp [hl]) ?_, he.length h.len, live⟩
  intro i hi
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
    obtain ⟨c, t, hc, ht, hsub, hslot, -⟩ := h.at_bit (x := ⟨i, hi⟩) (hbit.trans hi')
    have hc' : (childrenOf B')[rank (maskOf B') i]? = some c := (he.child hi').trans hc
    have hsub' := subtreeAt_frame hb hsub (ha c (List.mem_of_getElem? hc'))
    change ts[i]? = some t at hslot
    simp [slotTree, hi', hc', show ¬ TAG ≤ c.val by omega, hsub', hslot]

/-- The physical branch, and the logical node that may include its extension. -/
structure BranchAt (a : Arena) (i j : Idx) (n : Node) (B : BranchData) : Prop where
  node : nodesView a i.val = some n
  idx : branchIdxOf n i = some j
  branch : nodesView a j.val = some (.Branch B)

theorem BranchAt.cases' {a : Arena} {i j : Idx} {n : Node} {B : BranchData} (h : BranchAt a i j n B) :
    (n = .Branch B ∧ i = j) ∨ (∃ k s, n = .Extension k (.Revealed j) s ∧ i.val ≠ j.val) := by
  obtain ⟨hn, hj, hB⟩ := h
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst j
    rw [hn] at hB; cases hB; exact .inl ⟨rfl, rfl⟩
  · cases ch with
    | Blinded => cases hj
    | Revealed y =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst j
      exact .inr ⟨k, s, rfl, by intro he; rw [he, hB] at hn; cases hn⟩

theorem BranchAt.denote {a : Arena} {i j : Idx} {n : Node} {B : BranchData} {f ts}
    (h : BranchAt a i j n B) (hok : SeekOK a) (hts : slotsTree f a B 16 0 = some ts) :
    subtreeAt (f + 1) a i = some (abstract.wrap (shortKeyOf n) (.branch ts)) := by
  have hn := h.node
  have hB := h.branch
  rcases h.cases' with ⟨rfl, rfl⟩ | ⟨k, s, rfl, -⟩
  · simp [subtreeAt, hn, branchTree, hts, shortKeyOf, abstract.wrap]
  · have hne := ((hok _ _ hn).2.2.1 k _ s rfl).1
    simp [subtreeAt, hn, hB, branchTree, hts, shortKeyOf, abstract.wrap, hne]

theorem BranchAt.full {a : Arena} {i j : Idx} {n : Node} {B : BranchData} {f t}
    (h : BranchAt a i j n B) (hok : SeekOK a) (hne : ∀ w s, nodesView a w ≠ some (.EmptyRoot s))
    (ht : subtreeAt (f + 1) a i = some t) (hc : Canonical t) :
    ∃ ts, FullSlots a B f ts ∧ t = abstract.wrap (shortKeyOf n) (.branch ts) ∧
      2 ≤ popcount16 (maskOf B) := by
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht h.node h.idx
  rw [h.branch] at hB0; cases hB0
  have hf := fullSlots_of hok hne ht h.node h.idx h.branch hts hc
  have he := subtreeAt_det ht (h.denote hok hts)
  refine ⟨ts, hf, he, ?_⟩
  rw [he, abstract.wrap] at hc
  have hcb : Canonical (.branch ts) := by
    split at hc
    · exact hc
    · cases hc with | ext _ _ hb => exact hb
  cases hcb with
  | branch _ h2 _ => exact le_trans h2 (le_of_eq hf.count)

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

/-- A unary branch is represented only transiently while a deletion is in progress. -/
structure Sole (a : Arena) (B : BranchData) (f : Nat) (ts : List ATrie)
    (x : Fin 16) (c : Idx) (t : ATrie) : Prop where
  bits : setBits (maskOf B) = [x.val]
  children : childrenOf B = [c]
  tag : c.val < TAG
  sub : subtreeAt f a c = some t
  can : Canonical t
  slots : slotsTree f a B 16 0 = some ts
  slot : ts[x.val]? = some t

theorem FullSlots.one {a : Arena} {B : BranchData} {f : Nat} {ts : List ATrie}
    (h : FullSlots a B f ts) (h1 : popcount16 (maskOf B) = 1) : ∃ x c t, Sole a B f ts x c t := by
  obtain ⟨i, hi⟩ := List.length_eq_one_iff.mp ((setBits_length _).trans h1)
  obtain ⟨c, hc⟩ := List.length_eq_one_iff.mp (h.len.trans h1)
  have hi0 : 0 < (setBits (maskOf B)).length := by simp [hi]
  have hi' : (setBits (maskOf B))[0] = i := by simp [hi]
  have hi16 := setBits_get_lt hi0
  have hr := rank_setBits_get hi0
  have hb := testBit_setBits_get hi0
  rw [hi'] at hi16 hr hb
  obtain ⟨c', t, hc', ht, hs, hslot, ht'⟩ := h.at_bit (x := ⟨i, hi16⟩) hb
  change (childrenOf B)[rank (maskOf B) i]? = some c' at hc'
  rw [hc, hr] at hc'; simp only [List.getElem?_cons_zero, Option.some.injEq] at hc'; subst c'
  exact ⟨⟨i, hi16⟩, c, t, hi, hc, ht, hs, ht', h.slots, hslot⟩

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

theorem prepend_mem {t : ATrie} (ht : Canonical t) (k p : List (Fin 16)) (w : ByteArray) :
    (p, w) ∈ (prependKey k t).entries ↔ ∃ r, p = k ++ r ∧ (r, w) ∈ t.entries := by
  cases ht with
  | leaf h => simp [prependKey, ATrie.entries]
  | ext =>
    rw [prependKey, abstract.mem_ext_iff]
    simp only [abstract.mem_ext_iff]
    constructor
    · rintro ⟨r, rfl, hr⟩; exact ⟨_, List.append_assoc .., r, rfl, hr⟩
    · rintro ⟨_, rfl, r, rfl, hr⟩; exact ⟨r, (List.append_assoc ..).symm, hr⟩
  | branch => exact abstract.mem_ext_iff _ _ _ _

theorem Sole.mem {a : Arena} {B f ts x c t} (h : Sole a B f ts x c t) (K p : List (Fin 16)) (w : ByteArray) :
    (p, w) ∈ (prependKey (K ++ [x]) t).entries ↔
      (p, w) ∈ (abstract.wrap K (.branch ts)).entries := by
  rw [prepend_mem h.can, abstract.mem_wrap_iff]
  simp only [abstract.mem_branch_iff (slotsTree_get h.slots).1]
  constructor
  · rintro ⟨r, rfl, hr⟩
    exact ⟨x :: r, List.append_assoc .., x, t, r, h.slot, rfl, hr⟩
  · rintro ⟨_, rfl, y, t', r, hy, rfl, hr⟩
    have hyx : y = x := by
      by_contra hne
      have hf : (maskOf B).testBit y.val = false := by
        by_contra! hb
        have hm := mem_setBits.mpr ⟨y.isLt, Bool.eq_true_of_not_eq_false hb⟩
        rw [h.bits, List.mem_singleton] at hm; exact hne (Fin.ext hm)
      rw [slot_absent h.slots y.isLt hf] at hy
      cases hy; simp [ATrie.entries] at hr
    subst y; rw [h.slot] at hy; cases hy
    exact ⟨r, (List.append_assoc K [x] r).symm, hr⟩

end reth_trie_sparse.spec
