import RethTrieSparse.Spec.SweepRange

/-! # Packing live RLP references by their bitmap rank -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
namespace sweep

/-- The packed index is the population of earlier words plus the population of
the low bits of this word. Only evaluated at marked slots. -/
def position (ws : List U64) (s : Nat) :=
  offset ws (s / 64) + rank (ws[s / 64]?.getD 0#u64).val (s % 64)

theorem pos_word {ws : List U64} {i : Nat} {w} (hw : ws[i]? = some w) {k} (hk : k < 64) :
    position ws (i * 64 + k) = offset ws i + rank w.val k := by
  rw [position, show (i * 64 + k) / 64 = i by omega, show (i * 64 + k) % 64 = k by omega, hw]; rfl

theorem pos_le {ws s} (h : Marked ws s) : position ws s ≤ s := by
  obtain ⟨w, hw, _⟩ := h
  have := off_le (List.getElem?_eq_some_iff.mp hw).1.le
  rw [position, hw, Option.getD_some]
  have := rank_le w.val (s % 64); omega

theorem pos_lt_word {ws s i} (h : Marked ws s) (hi : i ≤ ws.length) (hlt : s / 64 < i) :
    position ws s < offset ws i := by
  obtain ⟨w, hw, hb⟩ := h
  have hle := off_mono hlt hi
  rw [off_next hw] at hle
  rw [position, hw, Option.getD_some]
  have := rank_lt_rank (show s % 64 < 64 by omega) hb
  omega

theorem pos_bound {ws s} (h : Marked ws s) : position ws s < offset ws ws.length := by
  have hlt : s / 64 < ws.length := by obtain ⟨_, hw, -⟩ := h; exact (List.getElem?_eq_some_iff.mp hw).1
  exact pos_lt_word h (le_refl _) hlt

theorem pos_strict {ws s t} (hs : Marked ws s) (ht : Marked ws t) (hlt : s < t) :
    position ws s < position ws t := by
  obtain ⟨w, hw, hb⟩ := ht
  by_cases he : s / 64 = t / 64
  · obtain ⟨v, hv, hbit⟩ := hs
    rw [he, hw] at hv; cases hv
    rw [position, position, he, hw, Option.getD_some]
    exact Nat.add_lt_add_left (rank_lt_rank (by omega) hbit) _
  · have hlt := pos_lt_word hs (List.getElem?_eq_some_iff.mp hw).1.le (by omega)
    exact hlt.trans_le (Nat.le_add_right _ _)

theorem pos_inj {ws s t} (hs : Marked ws s) (ht : Marked ws t) (he : position ws s = position ws t) : s = t := by
  rcases lt_trichotomy s t with h | h | h
  · exact absurd he (pos_strict hs ht h).ne
  · exact h
  · exact absurd he.symm (pos_strict ht hs h).ne

/-- Processed references are at their packed positions. Future references are
still at their source indices. Swaps never change either of these other entries. -/
structure Packed (a b : Arena) (ws : List U64) (next : Nat) : Prop where
  nodes : b.nodes = a.nodes
  free : b.free = a.free
  side : b.blinded_free = a.blinded_free
  len : b.blinded.val.length = a.blinded.val.length
  live : ∀ s, Marked ws s →
    b.blinded.val[if position ws s < next then position ws s else s]! = a.blinded.val[s]!

theorem Packed.start (a : Arena) (ws : List U64) : Packed a a ws 0 :=
  ⟨rfl, rfl, rfl, rfl, by simp⟩

theorem Packed.swap {a b ws} {next slot : Usize} (h : Packed a b ws next.val)
    (hs : Marked ws slot.val) (hn : next.val = position ws slot.val) (hc : Covers ws a.blinded.val.length) :
    ∃ v, core.slice.Slice.swap b.blinded.slice next slot = ok v ∧
      Packed a (arena.node_arena.NodeArena.mk b.nodes b.free ⟨v⟩ b.blinded_free) ws (next.val + 1) := by
  have hlt : slot.val < b.blinded.val.length := by rw [h.len]; exact hc _ hs
  have hle := hn.le.trans (pos_le hs)
  obtain ⟨v, hv, hl, hnew, _, hold⟩ := spec_to_ok
    (core.slice.Slice.swap_spec b.blinded.slice next slot (lt_of_le_of_lt hle hlt) hlt)
  refine ⟨v, hv, h.nodes, h.free, h.side, hl.trans h.len, ?_⟩
  intro s hm
  change v.val[if position ws s < next.val + 1 then position ws s else s]! = _
  have hh := h.live _ hm
  rcases lt_trichotomy (position ws s) next.val with hsmall | he | hbig
  · rw [ite_eq_left (by omega), hold _ (by omega) (by omega)]
    rwa [ite_eq_left hsmall] at hh
  · have heq := pos_inj hm hs (he.trans hn)
    subst s
    rw [ite_eq_left (by omega), he, hnew]
    rwa [ite_eq_right (by omega)] at hh
  · have hst : s ≠ slot.val := by rintro rfl; omega
    have := pos_le hm
    rw [ite_eq_right (by omega), hold _ (by omega) hst]
    rwa [ite_eq_right (by omega)] at hh

theorem rank_gap {m i k : Nat} (hle : i ≤ k) (h : ∀ j, i ≤ j → j < k → m.testBit j = false) :
    rank m i = rank m k := by
  conv => rhs; rw [rank, show k = i + (k - i) by omega, List.range_add, List.filter_append]
  have he : ((List.range (k - i)).map (fun n => i + n)).filter m.testBit = [] := by
    rw [List.filter_eq_nil_iff]
    intro j hj
    obtain ⟨n, hn, rfl⟩ := List.mem_map.mp hj
    rw [List.mem_range] at hn
    simp [h (i + n) (by omega) (by omega)]
  rw [he, List.append_nil]; rfl

/-- The inner loop's residual word has had its first set bits cleared. -/
def Remaining (w rem : U64) (base next : Nat) : Prop :=
  ∃ p, p ≤ 64 ∧ next = base + rank w.val p ∧
    ∀ j, j < 64 → (rem.val.testBit j = true ↔ p ≤ j ∧ w.val.testBit j = true)

theorem Remaining.start (w : U64) (base : Nat) : Remaining w w base base :=
  ⟨0, by omega, by simp [rank], by simp⟩

theorem Remaining.finish {w base next} (h : Remaining w 0#u64 base next) :
    next = base + rank w.val 64 := by
  obtain ⟨p, hp, he, hbits⟩ := h
  rw [he, rank_gap hp (m := w.val) (by
    intro j hj hlt
    have := hbits j hlt
    simpa [hj] using this)]

theorem Remaining.clear {w rem base next} (h : Remaining w rem base next) (hne : rem ≠ 0#u64)
    {k : Nat} (hk : k < 64) (hb : rem.val.testBit k = true) (hlow : ∀ j, j < k → rem.val.testBit j = false) :
    w.val.testBit k = true ∧ next = base + rank w.val k ∧
      Remaining w (rem &&& rem.wrapping_sub 1#u64) base (next + 1) := by
  obtain ⟨p, hp, he, hbits⟩ := h
  obtain ⟨hpk, hset⟩ := (hbits _ hk).mp hb
  have hg : rank w.val p = rank w.val k := by
    apply rank_gap hpk
    intro j hj hlt
    have := hbits j (by omega)
    rw [hlow j hlt] at this
    simpa [hj] using this
  rw [hg] at he
  refine ⟨hset, he, k + 1, hk, by rw [rank_succ, ite_eq_left hset, he, Nat.add_assoc], ?_⟩
  have hs : (rem.wrapping_sub 1#u64).val = rem.val - 1 :=
    sub_val _ _ (show 1 ≤ rem.val from Nat.one_le_iff_ne_zero.mpr (u64_ne hne))
  have hand : (rem &&& rem.wrapping_sub 1#u64).val = rem.val &&& (rem.wrapping_sub 1#u64).val := by simp
  intro j hj
  rw [hand, hs, testBit_and_pred hb hlow, Bool.and_eq_true, decide_eq_true_eq]
  by_cases hl : j < k
  · simp [hlow _ hl, show ¬ k + 1 ≤ j by omega]
  · rw [hbits j hj]; grind


theorem bit_slot (idx bits : Usize) (hv : bits.val = 64) (hi : idx.val < TAG / 64)
    (k : U32) (hk : k.val < 64) :
    ((idx.wrapping_mul bits).wrapping_add (UScalar.cast .Usize k)).val = idx.val * 64 + k.val := by
  have hsize := usize_size_ge
  have hmul : (idx.wrapping_mul bits).val = idx.val * 64 := by
    rw [usize_mul _ _ (by rw [hv]; omega), hv]
  rw [usize_add _ _ (by rw [hmul, cast_u32_usize]; omega), hmul, cast_u32_usize]

theorem pack_word (a : Arena) (ws : List U64) (hc : Covers ws a.blinded.val.length)
    (hlen : a.blinded.val.length ≤ TAG) (b : Arena) (idx next : Usize) (w : U64)
    (hi : idx.val < TAG / 64) (hw : ws[idx.val]? = some w) (hp : Packed a b ws next.val)
    (hn : next.val = offset ws idx.val) :
    arena.node_arena.NodeArena.compact_blinded_loop0_loop0 b next idx w ⦃ y =>
      Packed a y.1 ws y.2.val ∧ y.2.val = offset ws (idx.val + 1) ⦄ := by
  unfold arena.node_arena.NodeArena.compact_blinded_loop0_loop0
  apply loop.spec_decr_nat (fun x => TAG - x.2.1.val)
    (fun x => Packed a x.1 ws x.2.1.val ∧ Remaining w x.2.2 (offset ws idx.val) x.2.1.val)
  · rintro ⟨d, num, word⟩ ⟨hd, hrem⟩
    dsimp only at hd hrem ⊢
    unfold arena.node_arena.NodeArena.compact_blinded_loop0_loop0.body
    by_cases hz : word = 0#u64
    · subst word
      simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, spec_ok]
      exact ⟨hd, by rw [off_next hw]; exact hrem.finish⟩
    rw [ite_eq_left (by simpa using hz)]
    obtain ⟨bits, hbits, hv⟩ := word_bits
    obtain ⟨k, htr, hk, hb, hlow⟩ := trailing word hz
    obtain ⟨hbit, hnext, hrem'⟩ := hrem.clear hz hk hb hlow
    let slot := (idx.wrapping_mul bits).wrapping_add (UScalar.cast .Usize k)
    have hslot : slot.val = idx.val * 64 + k.val := bit_slot idx bits hv hi k hk
    have hmark : Marked ws slot.val := by rw [hslot]; exact (marked_at hw hk).mpr hbit
    have hpos : num.val = position ws slot.val := by rw [hslot, pos_word hw hk]; exact hnext
    have hlt := lt_of_le_of_lt (hpos.le.trans (pos_le hmark)) ((hc _ hmark).trans_le hlen)
    obtain ⟨v, he, hpack⟩ := hd.swap hmark hpos hc
    unfold slot at he
    simp only [hbits, bind_ok, lift, htr, alloc.vec.Vec.deref_mut, uncurry_apply_pair, he, spec_ok, inc _ hlt]
    exact ⟨⟨hpack, hrem'⟩, by omega⟩
  · exact ⟨hp, by rw [hn]; exact .start _ _⟩

structure Offsets (ws : List U64) (os : alloc.vec.Vec U32) (i : Nat) : Prop where
  len : os.val.length = i
  get : ∀ k, k < i → ∃ v : U32, os.val[k]? = some v ∧ v.val = offset ws k

theorem Offsets.push {ws os i v} (h : Offsets ws os i) {os' : alloc.vec.Vec U32}
    (hpush : os'.val = os.val ++ [v]) (hv : v.val = offset ws i) : Offsets ws os' (i + 1) := by
  refine ⟨by simp [hpush, h.len], ?_⟩
  intro k hk
  rw [hpush]
  by_cases he : k = i
  · subst k; exact ⟨v, by rw [← h.len]; simp, hv⟩
  · rw [List.getElem?_append_left (by rw [h.len]; omega)]
    exact h.get _ (by omega)

/-- One offset per bitmap word suffices; no array indexed by the old slot is needed. -/
theorem pack_spec (a : Arena) (hw : Wf a) (ws : Slice U64) (hc : Covers ws.val a.blinded.val.length)
    (hlen : ws.val.length * 64 ≤ TAG) (os : alloc.vec.Vec U32) (hempty : os.val = []) :
    arena.node_arena.NodeArena.compact_blinded_loop0 a ws os 0#usize 0#usize ⦃ y =>
      Packed a y.1 ws.val y.2.2.val ∧ Offsets ws.val y.2.1 ws.val.length ∧
        y.2.2.val = offset ws.val ws.val.length ⦄ := by
  unfold arena.node_arena.NodeArena.compact_blinded_loop0
  apply loop.spec_decr_nat (fun x => ws.val.length - x.2.2.2.val)
    (fun x => x.2.2.2.val ≤ ws.val.length ∧ Packed a x.1 ws.val x.2.2.1.val ∧
      Offsets ws.val x.2.1 x.2.2.2.val ∧ x.2.2.1.val = offset ws.val x.2.2.2.val)
  · rintro ⟨b, offsets, next, i⟩ ⟨hi, hp, ho, hn⟩
    dsimp only at hi hp ho hn ⊢
    unfold arena.node_arena.NodeArena.compact_blinded_loop0.body
    dsimp only
    by_cases hlt : i.val < ws.val.length
    · rw [ite_eq_left (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt)]
      have hi' : i.val < TAG / 64 := by omega
      have hc' : (UScalar.cast .U32 next).val = offset ws.val i.val := by
        rw [cast32 _ (by have := off_le hi; omega), hn]
      obtain ⟨u, he, hu⟩ := push_ex offsets (UScalar.cast .U32 next) (by
        rw [ho.len]; simp [U32.max, U32.numBits]; omega)
      have ho' := ho.push hu hc'
      simp only [lift, bind_ok, he, slice_index_ok ws _ hlt]
      apply spec_bind (pack_word a ws.val hc hw.blinded_le b i next _ hi' (List.getElem?_eq_getElem hlt) hp hn)
      rintro ⟨b', n⟩ ⟨hp', hn'⟩
      simp only [uncurry_apply_pair, spec_ok, inc i (by omega)]
      exact ⟨⟨hlt, hp', ho', hn'⟩, by omega⟩
    · rw [ite_eq_right (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), spec_ok]
      have hv : i.val = ws.val.length := by omega
      rw [hv] at ho hn
      exact ⟨hp, ho, hn⟩
  · exact ⟨Nat.zero_le _, .start _ _, ⟨by simp [hempty], by simp⟩, by simp [offset]⟩

end sweep
end reth_trie_sparse.spec
