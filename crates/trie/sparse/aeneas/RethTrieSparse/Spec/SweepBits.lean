import RethTrieSparse.Spec.WalkLemmas

/-! # Arithmetic for scanning the blinded-slot bitmap -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
namespace sweep

theorem sub_val {ty : UScalarTy} (x y : UScalar ty) (hle : y.val ≤ x.val) :
    (UScalar.wrapping_sub x y).val = x.val - y.val := by
  rw [UScalar.wrapping_sub_val_eq]
  have hx : x.val < UScalar.size ty := by rw [UScalar.size_def]; exact x.hBounds
  rw [show x.val + (UScalar.size ty - y.val) = (x.val - y.val) + UScalar.size ty by omega,
    Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]

theorem add_val {ty : UScalarTy} (x y : UScalar ty) (hlt : x.val + y.val < UScalar.size ty) :
    (UScalar.wrapping_add x y).val = x.val + y.val := by
  rw [UScalar.wrapping_add_val_eq, Nat.mod_eq_of_lt hlt]

theorem usize_sub (x y : Usize) (hle : y.val ≤ x.val) : (x.wrapping_sub y).val = x.val - y.val :=
  sub_val _ _ hle

theorem usize_add (x y : Usize) (hlt : x.val + y.val < UScalar.size .Usize) :
    (x.wrapping_add y).val = x.val + y.val := add_val _ _ hlt

theorem usize_mul (x y : Usize) (hlt : x.val * y.val < UScalar.size .Usize) :
    (x.wrapping_mul y).val = x.val * y.val := by
  rw [Usize.wrapping_mul_val_eq, Nat.mod_eq_of_lt hlt]

theorem u32_size : UScalar.size .U32 = 4294967296 := by rw [UScalar.size_def]; decide

theorem u64_bound (w : U64) : w.val < 2 ^ 64 := w.hBounds

theorem u64_ne {w : U64} (h : w ≠ 0#u64) : w.val ≠ 0 :=
  fun he => h (UScalar.eq_of_val_eq he)

theorem u32_nat (n : Nat) (h : n < 2 ^ 32) : (⟨BitVec.ofNat 32 n⟩ : U32).val = n := by
  change (BitVec.ofNat 32 n).toNat = n
  rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt h]

/-- The leading-zero count gives the highest set bit of a nonzero word. -/
theorem leading {w : U64} (h : w ≠ 0#u64) :
    ∃ k, k < 64 ∧ (core.num.U64.leading_zeros w).val = 63 - k ∧ w.val.testBit k = true ∧
      ∀ j, k < j → w.val.testBit j = false := by
  have hn := u64_ne h
  have hlog : Nat.log 2 w.val < 64 := Nat.log_lt_of_lt_pow hn (u64_bound w)
  refine ⟨Nat.log 2 w.val, hlog, ?_, ?_, ?_⟩
  · have hv : w.bv ≠ 0 := by
      intro he; apply hn
      change w.bv.toNat = 0
      rw [he]; rfl
    have hz : BitVec.leadingZeros w.bv = 63 - Nat.log 2 w.val := by
      rw [BitVec.leadingZeros, ite_eq_right hv]
      change 64 - Nat.log 2 w.val - 1 = _
      omega
    unfold core.num.U64.leading_zeros
    rw [hz]
    exact u32_nat _ (by omega)
  · rw [← Nat.log2_eq_log_two]; exact Nat.testBit_log2 hn
  · intro j hj
    exact Nat.testBit_lt_two_pow (lt_of_lt_of_le (Nat.lt_pow_succ_log_self (by decide : 1 < 2) _)
      (Nat.pow_le_pow_right (by omega) hj))

theorem count (w : U64) :
    ∃ n, core.num.U64.count_ones w = ok n ∧ n.val = rank w.val 64 := by
  unfold core.num.U64.count_ones
  have hl : rank w.val 64 ≤ 64 := (List.length_filter_le _ _).trans (by simp)
  exact ⟨_, rfl, u32_nat (rank w.val 64) (by omega)⟩

theorem inv_bit (w : U64) {k : Nat} (h : k < 64) :
    (~~~w).val.testBit k = !(w.val.testBit k) := by
  change (~~~w.bv).toNat.testBit k = !(w.bv.toNat.testBit k)
  rw [BitVec.testBit_toNat, BitVec.getLsbD_not, BitVec.testBit_toNat]
  simp [h]

theorem max_bit {k : Nat} (h : k < 64) : core.num.U64.MAX.val.testBit k = true := by
  change (2 ^ 64 - 1 : Nat).testBit k = true
  rw [Nat.testBit_two_pow_sub_one, decide_eq_true_eq]; exact h

theorem hi_bit {w : U64} (h : w ≠ 0#u64) :
    let k := (core.num.U64.BITS.wrapping_sub 1#u32).wrapping_sub (core.num.U64.leading_zeros w)
    k.val < 64 ∧ w.val.testBit k.val = true ∧ ∀ j, k.val < j → w.val.testBit j = false := by
  obtain ⟨n, hn, he, hb, ht⟩ := leading h
  have hi : (core.num.U64.BITS.wrapping_sub 1#u32).val = 63 := by decide
  have heq : ((core.num.U64.BITS.wrapping_sub 1#u32).wrapping_sub
      (core.num.U64.leading_zeros w)).val = n := by
    rw [U32.wrapping_sub_val_eq, hi, he, u32_size]; omega
  dsimp only
  rw [heq]
  exact ⟨hn, hb, ht⟩

theorem low_exists {w : U64} (h : w ≠ 0#u64) :
    ∃ k, k < 64 ∧ w.val.testBit k = true ∧ ∀ j, j < k → w.val.testBit j = false := by
  obtain ⟨k, hk, -, hb, _⟩ := leading h
  have hex : ∃ n, n < 64 ∧ w.val.testBit n = true := ⟨k, hk, hb⟩
  obtain ⟨h1, h2⟩ := Nat.find_spec hex
  refine ⟨_, h1, h2, ?_⟩
  intro j hj; cases hh : w.val.testBit j with
  | false => rfl
  | true => exact absurd ⟨by omega, hh⟩ (Nat.find_min hex hj)

theorem trailing (w : U64) (h : w ≠ 0#u64) :
    ∃ k, core.num.U64.trailing_zeros w = ok k ∧ k.val < 64 ∧ w.val.testBit k.val = true ∧
      ∀ j, j < k.val → w.val.testBit j = false := by
  obtain ⟨n, hn, hb, hl⟩ := low_exists h
  unfold core.num.U64.trailing_zeros
  rw [find_range_eq hb hl 64 hn]
  simp only [Option.getD_some]
  exact ⟨_, rfl, by rw [u32_nat _ (by omega)]; exact ⟨hn, hb, hl⟩⟩


end sweep
end reth_trie_sparse.spec
