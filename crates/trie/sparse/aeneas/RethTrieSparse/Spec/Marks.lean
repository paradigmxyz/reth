import RethTrieSparse.Spec.Cut

/-! # The blinded side-table bitmap -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

abbrev Marks := arena.node_arena.BlindedMarks

/-- Bitmap indices refer to the side table, not the tag-packed child. -/
def Marked (ws : List U64) (n : Nat) : Prop :=
  ∃ w : U64, ws[n / 64]? = some w ∧ w.val.testBit (n % 64) = true

theorem marked_zero (k n : Nat) : ¬ Marked (List.replicate k 0#u64) n := by
  rintro ⟨w, hw, ht⟩
  rw [List.getElem?_replicate] at hw
  split at hw
  · cases hw; simp at ht
  · contradiction

theorem usz_floor (v : Usize) (n : Usize) (hn : n.val ≠ 0) :
    ∃ z, v / n = ok z ∧ z.val = v.val / n.val :=
  UScalar.div_spec _ hn

theorem word_bits :
    ∃ n, arena.node_arena.WORD_BITS = ok n ∧ n.val = 64 := by
  unfold arena.node_arena.WORD_BITS; refine ⟨_, rfl, ?_⟩; rw [cast_u32_usize]; rfl

/-- Adoption transfers all blinded slots and free indices, initializes an empty
bitmap, and does not change the indices the source node array uses. -/
theorem adopt_blinded_spec (dst src : Arena) (hd : Wf dst) (hs : Wf src) :
    ∃ m b a, arena.node_arena.NodeArena.adopt_blinded dst src = ok (m, b, a) ∧
      Wf b ∧ Wf a ∧ b.nodes = dst.nodes ∧ b.free = dst.free ∧
      a.nodes = src.nodes ∧ a.free = src.free ∧ b.blinded = src.blinded ∧ b.blinded_free = src.blinded_free ∧
      (∀ n, ¬ Marked m.words.val n) ∧ m.words.val.length * 64 ≤ TAG := by
  obtain ⟨n, hn, hv⟩ := word_bits
  obtain ⟨k, hk, _, hlen⟩ :=
    spec_to_ok (core.num.Usize.div_ceil.spec_bounds src.blinded.len n (by omega))
  rw [hv, alloc.vec.Vec.len_val] at hlen
  obtain ⟨v, he, heq, hvlen⟩ :=
    spec_to_ok (alloc.vec.from_elem_global_spec core.clone.CloneU64 0#u64 k rfl)
  unfold arena.node_arena.NodeArena.adopt_blinded
  simp only [core.mem.take,
    alloc.vec.Vec.Insts.CoreDefaultDefault.default, bind_ok, uncurry_apply_pair, hn, hk, he]
  refine ⟨_, _, _, rfl, ⟨hd.nodes_le, hs.blinded_le, hd.free_nodup, hd.free_slot, hs.blinded_free_nodup,
    hs.blinded_free_lt⟩, ⟨hs.nodes_le, by simp, hs.free_nodup, hs.free_slot, by simp, by simp⟩,
    rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · rw [heq]; exact marked_zero _
  · change v.val.length * 64 ≤ TAG
    change v.val.length = k.val at hvlen
    change k.val * 64 < src.blinded.val.length + 64 at hlen
    have := hs.blinded_le
    omega

theorem marked_resize {ws : List U64} {k} (h : ws.length ≤ k) (n : Nat) :
    Marked (ws.resize k 0#u64) n ↔ Marked ws n := by
  rw [List.resize, ite_eq_left (Nat.zero_le _), List.take_of_length_le h]
  unfold Marked
  by_cases hi : n / 64 < ws.length
  · rw [List.getElem?_append_left hi]
  · have hle := Nat.le_of_not_lt hi
    rw [List.getElem?_append_right hle, List.getElem?_eq_none hle, List.getElem?_replicate]
    split <;> simp

theorem shl_one64 (s : U32) (hs : s.val < 64) : (U64.wrapping_shl 1#u64 s).val = 2 ^ s.val := by
  have hp : 2 ^ s.val < 2 ^ 64 := Nat.pow_lt_pow_right (by omega) hs
  simp only [UScalar.val, U64.wrapping_shl, UScalar.wrapping_shl]
  simp [UScalarTy.numBits, Nat.mod_eq_of_lt hs, Nat.shiftLeft_eq]
  simpa using hp

theorem marked_set {ws : List U64} {i : Nat} {w w' : U64} (h : ws[i / 64]? = some w)
    (hw : w'.val = w.val ||| 2 ^ (i % 64)) (n : Nat) :
    Marked (ws.set (i / 64) w') n ↔ Marked ws n ∨ n = i := by
  unfold Marked
  by_cases he : i / 64 = n / 64
  · rw [← he, List.getElem?_set_self (List.getElem?_eq_some_iff.mp h).1, h]
    simp only [Option.some.injEq, exists_eq_left', hw, Nat.testBit_or, Nat.testBit_two_pow, Bool.or_eq_true, decide_eq_true_eq]
    apply or_congr_right
    omega
  · rw [List.getElem?_set_ne he, or_iff_left (by omega)]


/-- Prepare the word that will receive the bit, zero-extending the bitmap as needed. -/
theorem mark_resize (v : alloc.vec.Vec U64) (i : Usize) (hi : i.val < TAG / 64)
    (hlen : v.val.length * 64 ≤ TAG) :
    ∃ u, (if i >= v.len then do
        let k ← lift (Usize.wrapping_add i 1#usize)
        alloc.vec.Vec.resize core.clone.CloneU64 v k 0#u64
      else ok v) = ok u ∧ i.val < u.val.length ∧ u.val.length * 64 ≤ TAG ∧
        ∀ n, Marked u.val n ↔ Marked v.val n := by
  split
  · rename_i hgeq
    have hle : v.val.length ≤ i.val := by simpa using hgeq
    obtain ⟨k, hk, hv⟩ := usize_add_one i (by have := seek_usize_size_ge; omega)
    obtain ⟨u, he, hu⟩ := spec_to_ok (alloc.vec.Vec.resize_spec core.clone.CloneU64 v k 0#u64 rfl)
    refine ⟨u, by rw [hk, bind_ok, he], ?_, ?_, ?_⟩
    · rw [hu, List.resize_length]; omega
    · rw [hu, List.resize_length]; omega
    · rw [hu]; exact marked_resize (by omega)
  · rename_i hlt
    have : i.val < v.val.length := by simpa using hlt
    exact ⟨v, rfl, this, hlen, fun _ => Iff.rfl⟩

/-- Marking a blinded handle adds exactly its untagged slot to the set. -/
theorem mark_spec (m : Marks) (c : Child) (ht : TAG ≤ c.val) (hlen : m.words.val.length * 64 ≤ TAG) :
    ∃ m', arena.node_arena.BlindedMarks.mark m c = ok m' ∧ m'.words.val.length * 64 ≤ TAG ∧
      ∀ n, Marked m'.words.val n ↔ Marked m.words.val n ∨ n = c.val - TAG := by
  obtain ⟨o, ho, hs, hno⟩ := blinded_slot_spec c
  obtain ⟨slot, rfl⟩ : ∃ slot, o = some slot := by
    cases o with
    | none => exact absurd (hno.mp rfl) (Nat.not_lt.mpr ht)
    | some s => exact ⟨s, rfl⟩
  have hslot := ((hs slot).mp rfl).2
  have hlt : slot.val < TAG := by have := u32_lt c; omega
  obtain ⟨n, hn, h64⟩ := word_bits
  obtain ⟨x, hx, hxv⟩ := cast_usize_u32 slot
  obtain ⟨idx, hi, hiv⟩ := usz_floor x n (by omega)
  rw [h64, hxv] at hiv
  obtain ⟨v, hv, hvlt, hvlen, hbits⟩ := mark_resize m.words idx (by omega) hlen
  obtain ⟨bit, hb, hbv⟩ := spec_to_ok (UScalar.rem_spec slot (y := core.num.U64.BITS) (by decide))
  change bit.val = slot.val % 64 at hbv
  let old := v.val[idx.val]
  let word := old ||| U64.wrapping_shl 1#u64 bit
  have hw : word.val = old.val ||| 2 ^ (slot.val % 64) := by
    have hshift := shl_one64 bit (by omega)
    have he : word.val = old.val ||| (U64.wrapping_shl 1#u64 bit).val := by simp [word]
    rw [he, hshift, hbv]
  let u : Marks := ⟨v.set idx word⟩
  refine ⟨u, ?_, ?_, ?_⟩
  · unfold arena.node_arena.BlindedMarks.mark
    rw [ho, bind_ok, core.option.Option.expect, Result.ofOption, bind_ok, hx, bind_ok, hn, bind_ok,
      hi, bind_ok]
    dsimp only
    rw [hv, bind_ok, hb, bind_ok]
    simp only [lift, bind_ok, index_mut_usize_eq _ _ hvlt, uncurry_apply_pair]; rfl
  · simpa [u] using hvlen
  · intro q
    have hget : v.val[slot.val / 64]? = some old := by rw [← hiv]; exact List.getElem?_eq_getElem hvlt
    change Marked (v.set idx word).val q ↔ _
    rw [alloc.vec.Vec.set_val_eq, hiv, marked_set hget hw q, hbits, hslot]

end reth_trie_sparse.spec
