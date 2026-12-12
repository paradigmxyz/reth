import RethTrieSparse.Spec.Marks
import RethTrieSparse.Spec.SweepBits

/-! # The live range and counts of a mark bitmap -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
namespace sweep

def Covers (ws : List U64) (n : Nat) : Prop := ∀ s, Marked ws s → s < n

theorem vec_read {T} {v : alloc.vec.Vec T} (i : Usize) {x} (h : v.val[i.val]? = some x) :
    alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice T) v i = ok x := by
  simp [alloc.vec.Vec.index_usize, h]

theorem dec (i : Usize) (hi : 0 < i.val) : (i.wrapping_sub 1#usize).val = i.val - 1 := by
  rw [usize_sub _ _ (by change 1 ≤ i.val; omega)]; simp

theorem inc (i : Usize) (hi : i.val < TAG) : (i.wrapping_add 1#usize).val = i.val + 1 := by
  have hs := usize_size_ge
  rw [usize_add _ _ (by change i.val + 1 < UScalar.size .Usize; omega)]; simp

theorem cast32 (i : Usize) (hi : i.val < 2 ^ 32) : (UScalar.cast .U32 i).val = i.val := by
  rw [UScalar.cast_val_eq]; exact Nat.mod_eq_of_lt hi

/-- How many set bits precede word i. -/
def offset (ws : List U64) (i : Nat) : Nat :=
  ((ws.take i).map (fun w => rank w.val 64)).sum

theorem off_next {ws : List U64} {i : Nat} {w} (hi : ws[i]? = some w) :
    offset ws (i + 1) = offset ws i + rank w.val 64 := by
  simp [offset, List.take_add_one, hi]

theorem off_le {ws : List U64} {i : Nat} (hl : i ≤ ws.length) : offset ws i ≤ i * 64 := by
  induction i with
  | zero => simp [offset]
  | succ i ih =>
    have hi : i < ws.length := hl
    rw [off_next (List.getElem?_eq_getElem hi)]
    have := rank_le ws[i].val 64
    specialize ih hi.le; omega

theorem off_mono {ws : List U64} {i j : Nat} (hi : i ≤ j) (hj : j ≤ ws.length) :
    offset ws i ≤ offset ws j := by
  induction j with
  | zero => rw [show i = 0 by omega]
  | succ j ih =>
    rw [off_next (List.getElem?_eq_getElem (show j < ws.length from hj))]
    by_cases he : i = j + 1
    · subst i; rw [off_next (List.getElem?_eq_getElem (show j < ws.length from hj))]
    · exact (ih (by omega) (by omega)).trans (Nat.le_add_right _ _)

theorem live_count (ws : Slice U64) (hlen : ws.val.length * 64 ≤ TAG) :
    arena.node_arena.NodeArena.sweep_blinded_loop1 ws 0#usize 0#usize ⦃ n =>
      n.val = offset ws.val ws.val.length ⦄ := by
  unfold arena.node_arena.NodeArena.sweep_blinded_loop1
  apply loop.spec_decr_nat (fun x => ws.val.length - x.2.val)
    (fun x => x.2.val ≤ ws.val.length ∧ x.1.val = offset ws.val x.2.val)
  · rintro ⟨total, idx⟩ ⟨hi, hv⟩
    dsimp only at hi hv ⊢
    unfold arena.node_arena.NodeArena.sweep_blinded_loop1.body
    dsimp only
    by_cases hlt : idx.val < ws.val.length
    · obtain ⟨n, he, hn⟩ := count ws.val[idx.val]
      rw [ite_eq_left (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), slice_index_ok _ _ hlt,
        bind_ok, he, bind_ok]
      have hsum : total.val + (UScalar.cast .Usize n).val = offset ws.val (idx.val + 1) := by
        rw [cast_u32_usize, hn, hv, off_next (List.getElem?_eq_getElem hlt)]
      have hv' : total.val + (UScalar.cast .Usize n).val < UScalar.size .Usize := by
        rw [hsum]
        have := off_le (ws := ws.val) (i := idx.val + 1) hlt; have := usize_size_ge; omega
      simp only [lift, bind_ok, spec_ok, usize_add _ _ hv', inc idx (by omega), hsum]
      exact ⟨⟨hlt, trivial⟩, by omega⟩
    · rw [ite_eq_right (by rw [UScalar.lt_equiv, Slice.len_val]; exact hlt), spec_ok]
      dsimp only
      rw [hv, show idx.val = ws.val.length by omega]
  · exact ⟨Nat.zero_le _, by simp [offset]⟩

def Trimmed (ws : List U64) (i : Nat) : Prop :=
  i ≤ ws.length ∧ Covers ws (i * 64) ∧
  (0 < i → ∃ w, ws[i - 1]? = some w ∧ w ≠ 0#u64)

theorem trim_words (ws : alloc.vec.Vec U64) :
    arena.node_arena.NodeArena.sweep_blinded_loop0 ws ws.len ⦃ i => Trimmed ws.val i.val ⦄ := by
  unfold arena.node_arena.NodeArena.sweep_blinded_loop0
  apply loop.spec_decr_nat (fun x => x.val) (fun x => x.val ≤ ws.val.length ∧ Covers ws.val (x.val * 64))
  · rintro i ⟨hi, hcover⟩
    unfold arena.node_arena.NodeArena.sweep_blinded_loop0.body
    by_cases hp : 0 < i.val
    · let j := i.wrapping_sub 1#usize
      have hj : j.val = i.val - 1 := dec _ hp
      have hlt : j.val < ws.val.length := by omega
      have hget := List.getElem?_eq_getElem hlt
      rw [ite_eq_left (by simpa using hp)]
      simp only [lift, bind_ok, vec_read (i.wrapping_sub 1#usize) hget]
      by_cases hz : ws.val[j.val] = 0#u64
      · rw [ite_eq_left hz]
        simp only [spec_ok]
        refine ⟨⟨hlt.le, ?_⟩, show j.val < i.val by omega⟩
        intro s hs
        have h0 := hcover s hs
        change s < j.val * 64
        by_contra hh
        obtain ⟨w, hw, hb⟩ := hs
        rw [show s / 64 = j.val by omega, hget, hz] at hw
        cases hw; simp at hb
      · rw [ite_eq_right hz, spec_ok]
        exact ⟨hi, hcover, fun _ => ⟨_, by rw [← hj]; exact hget, hz⟩⟩
    · rw [ite_eq_right (by simpa using hp), spec_ok]
      exact ⟨hi, hcover, fun h => absurd h hp⟩
  · refine ⟨le_rfl, ?_⟩
    rintro s ⟨w, hw, _⟩
    have := (List.getElem?_eq_some_iff.mp hw).1
    change s < ws.val.length * 64; omega


theorem marked_at {ws : List U64} {i : Nat} {w : U64} (hw : ws[i]? = some w) {k : Nat} (hk : k < 64) :
    Marked ws (i * 64 + k) ↔ w.val.testBit k = true := by
  rw [Marked, show (i * 64 + k) / 64 = i by omega, show (i * 64 + k) % 64 = k by omega, hw]
  simp only [Option.some.injEq, exists_eq_left']

theorem Trimmed.take {ws : List U64} {i} (h : Trimmed ws i) (s : Nat) :
    Marked (ws.take i) s ↔ Marked ws s := by
  constructor
  · rintro ⟨w, hw, hb⟩
    rw [List.getElem?_take] at hw
    split at hw
    · exact ⟨_, hw, hb⟩
    · contradiction
  · intro hs
    have := h.2.1 s hs
    obtain ⟨w, hw, hb⟩ := hs
    exact ⟨w, by rw [List.getElem?_take_of_lt (by omega), hw], hb⟩

/-- The untrimmed table bounds every marked slot. The last nonzero word
determines the new end, which is exactly one after the last mark. -/
structure Limit (ws : List U64) (words n stop : Nat) : Prop where
  le : stop ≤ n
  span : stop ≤ words * 64 ∧ words * 64 < stop + 64
  covers : Covers ws stop
  last : stop = 0 ∨ Marked ws (stop - 1)

theorem last_mark (ws : alloc.vec.Vec U64) (i : Usize) (n : Nat)
    (hlen : ws.val.length * 64 ≤ TAG) (h : Trimmed ws.val i.val) (hc : Covers ws.val n) :
    ∃ stop, (if i = 0#usize then ok 0#usize else do
      let bits ← arena.node_arena.WORD_BITS
      let high ← lift (Usize.wrapping_mul i bits)
      let idx ← lift (Usize.wrapping_sub i 1#usize)
      let word ← alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice U64) ws idx
      let lz ← lift (core.num.U64.leading_zeros word)
      let count ← lift (UScalar.cast .Usize lz)
      ok (Usize.wrapping_sub high count)) = ok stop ∧ Limit ws.val i.val n stop.val := by
  by_cases hz : i = 0#usize
  · subst i
    have hv : (0#usize : Usize).val = 0 := by simp
    refine ⟨0#usize, by simp, ?_⟩
    rw [hv]
    exact ⟨Nat.zero_le _, by simp, by simpa using h.2.1, .inl rfl⟩
  rw [ite_eq_right hz]
  have hpos : 0 < i.val := by
    by_contra hp
    exact hz (UScalar.eq_of_val_eq (by simp; omega))
  obtain ⟨w, hw, hn⟩ := h.2.2 hpos
  obtain ⟨k, hk, hl, hb, hu⟩ := leading hn
  obtain ⟨bits, hbits, hv⟩ := word_bits
  have hi := h.1
  have hrd := vec_read (i.wrapping_sub 1#usize) (v := ws) (x := w) (by rw [dec _ hpos]; exact hw)
  have hmul : (i.wrapping_mul bits).val = i.val * 64 := by
    rw [usize_mul _ _ (by rw [hv]; have := usize_size_ge; omega), hv]
  let stop := (i.wrapping_mul bits).wrapping_sub (UScalar.cast .Usize (core.num.U64.leading_zeros w))
  have hstop : stop.val = (i.val - 1) * 64 + k + 1 := by
    unfold stop
    rw [usize_sub _ _ (by rw [hmul, cast_u32_usize, hl]; omega), hmul, cast_u32_usize, hl]
    omega
  refine ⟨stop, by simp only [hbits, bind_ok, lift, hrd]; rfl, ?_⟩
  have hlast := (marked_at hw hk).mpr hb
  refine ⟨by have := hc _ hlast; omega, by omega, ?_, .inr (by rw [hstop, Nat.add_sub_cancel]; exact hlast)⟩
  intro s hs
  have h0 := h.2.1 s hs
  by_contra hbad
  obtain ⟨_, hw', hb'⟩ := hs
  rw [show s / 64 = i.val - 1 by omega, hw] at hw'; cases hw'
  rw [hu _ (by omega)] at hb'
  contradiction

theorem word_slice (ws : alloc.vec.Vec U64) (i : Usize) (h : i.val ≤ ws.val.length) :
    ∃ ys, alloc.vec.Vec.index (core.slice.index.SliceIndexRangeToUsizeSlice U64) ws ⟨i⟩ = ok ys ∧
      ys.val = ws.val.take i.val ∧ ys.val.length = i.val := by
  have hle : i.val ≤ ws.slice.length := h
  simp only [alloc.vec.Vec.index, core.slice.index.SliceIndexRangeToUsizeSlice.index, hle, ↓reduceIte]
  exact ⟨_, rfl, by simp [List.slice, alloc.vec.Vec.val], by simp [List.slice, hle]⟩

theorem shrink {T} (v : alloc.vec.Vec T) : arena.node_arena.shrink_excess_capacity v = ok v := by
  -- Capacity is not stored in the model. The result holds for any capacity read.
  have anyCapacity : ∀ cap : Usize, (do
      let q ← cap / 4#usize
      if v.len ≤ q then do
        let n ← lift (Usize.wrapping_mul v.len 2#usize)
        alloc.vec.Vec.shrink_to alloc.alloc.Global v n
      else ok v) = ok v := by
    intro cap
    obtain ⟨d, hd, _⟩ := usz_floor cap 4#usize (by simp)
    simp only [hd, bind_ok, lift, alloc.vec.Vec.shrink_to, ite_self]
  simp only [arena.node_arena.shrink_excess_capacity, alloc.vec.Vec.capacity, bind_ok]
  exact anyCapacity _

end sweep
end reth_trie_sparse.spec
