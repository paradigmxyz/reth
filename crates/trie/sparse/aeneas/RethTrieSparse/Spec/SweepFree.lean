import RethTrieSparse.Spec.SweepRange

/-! # Rebuilding the free list when a sweep keeps its indices -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
namespace sweep

def freeSlots (a : Arena) := a.blinded_free.val.map (·.val)

/-- Slots still to push in the current word. -/
def Waiting (i : Nat) (w : U64) (s : Nat) : Prop :=
  s / 64 = i ∧ w.val.testBit (s % 64) = true

theorem wait_zero (i s : Nat) : ¬ Waiting i 0#u64 s := by simp [Waiting]

structure FreeScan (a : Arena) (ws : List U64) (i : Nat) (b : Arena) (rem : U64) : Prop where
  nodes : b.nodes = a.nodes
  free : b.free = a.free
  blind : b.blinded = a.blinded
  sorted : (freeSlots b).Pairwise (· > ·)
  below : ∀ s, Waiting i rem s → ∀ t ∈ freeSlots b, s < t
  exactSlots : ∀ s, s ∈ freeSlots b ∨ Waiting i rem s ↔ i * 64 ≤ s ∧ s < a.blinded.val.length ∧ ¬ Marked ws s

theorem FreeScan.count {a ws i b rem} (h : FreeScan a ws i b rem) (hw : Wf a) :
    b.blinded_free.val.length ≤ TAG := by
  have hl := nodup_length_le h.sorted.nodup TAG
    (fun s hs => lt_of_lt_of_le ((h.exactSlots s).mp (.inl hs)).2.1 hw.blinded_le)
  simpa [freeSlots] using hl

theorem clear_high {w : U64} {k : U32} (hk : k.val < 64) (hb : w.val.testBit k.val = true) (x : Nat) :
    (w ^^^ U64.wrapping_shl 1#u64 k).val.testBit x = true ↔ w.val.testBit x = true ∧ x ≠ k.val := by
  have he : (w ^^^ U64.wrapping_shl 1#u64 k).val = w.val ^^^ (U64.wrapping_shl 1#u64 k).val := by simp
  rw [he, shl_one64 k hk, Nat.testBit_xor, Nat.testBit_two_pow]
  by_cases hx : x = k.val
  · simp [hx, hb]
  · simp [hx, Ne.symm hx]

theorem wait_clear {i : Nat} {w : U64} {k : U32} (hk : k.val < 64) (hb : w.val.testBit k.val = true)
    (s : Nat) : Waiting i (w ^^^ U64.wrapping_shl 1#u64 k) s ↔ Waiting i w s ∧ s ≠ i * 64 + k.val := by
  rw [Waiting, Waiting, clear_high hk hb]
  constructor
  · rintro ⟨hi, ht, hne⟩; exact ⟨⟨hi, ht⟩, by omega⟩
  · rintro ⟨⟨hi, ht⟩, hne⟩; exact ⟨hi, ht, by omega⟩

theorem FreeScan.push {a ws i b w} (h : FreeScan a ws i b w) {k : U32} (hk : k.val < 64)
    (hb : w.val.testBit k.val = true) (hmax : ∀ j, k.val < j → w.val.testBit j = false)
    {v : alloc.vec.Vec U32} {x : U32} (hv : v.val = b.blinded_free.val ++ [x]) (hx : x.val = i * 64 + k.val) :
    FreeScan a ws i (arena.node_arena.NodeArena.mk b.nodes b.free b.blinded v)
      (w ^^^ U64.wrapping_shl 1#u64 k) := by
  have key : Waiting i w x.val :=
    ⟨by omega, by rw [show x.val % 64 = k.val by omega]; exact hb⟩
  have new : freeSlots (arena.node_arena.NodeArena.mk b.nodes b.free b.blinded v) =
      freeSlots b ++ [x.val] := by simp [freeSlots, hv]
  refine ⟨h.nodes, h.free, h.blind, ?_, ?_, ?_⟩
  · rw [new, List.pairwise_append]
    refine ⟨h.sorted, by simp, ?_⟩
    intro t ht u hu
    rw [List.mem_singleton] at hu; subst u
    exact h.below _ key _ ht
  · intro s hs t ht
    rw [wait_clear hk hb] at hs
    rw [new, List.mem_append, List.mem_singleton] at ht
    rcases ht with ht | rfl
    · exact h.below _ hs.1 _ ht
    · obtain ⟨⟨hi, ht⟩, hne⟩ := hs
      have hle : s % 64 ≤ k.val := by
        by_contra hl; rw [hmax _ (by omega)] at ht; contradiction
      omega
  · intro s
    rw [new, List.mem_append, List.mem_singleton, wait_clear hk hb, ← h.exactSlots s]
    by_cases he : s = x.val
    · subst s; simp [key]
    · rw [← hx]; simp [he]

theorem slot_val (i : Usize) (hi : i.val < TAG / 64) (k : U32) (hk : k.val < 64) :
    (((UScalar.cast .U32 i).wrapping_mul core.num.U64.BITS).wrapping_add k).val = i.val * 64 + k.val := by
  have h64 : core.num.U64.BITS.val = 64 := rfl
  rw [UScalar.wrapping_add_val_eq, UScalar.wrapping_mul_val_eq, u32_size, h64, cast32 _ (by omega)]
  omega

theorem free_word (a : Arena) (hw : Wf a) (ws : List U64) (idx : Usize) (hi : idx.val < TAG / 64)
    (b : Arena) (word : U64) (h : FreeScan a ws idx.val b word) :
    arena.node_arena.NodeArena.collect_unmarked_loop0_loop0 b idx word ⦃ b' =>
      FreeScan a ws idx.val b' 0#u64 ⦄ := by
  unfold arena.node_arena.NodeArena.collect_unmarked_loop0_loop0
  apply loop.spec_decr_nat (fun x => TAG - x.1.blinded_free.val.length)
    (fun x => FreeScan a ws idx.val x.1 x.2)
  · rintro ⟨v, w⟩ hs
    dsimp only at hs ⊢
    unfold arena.node_arena.NodeArena.collect_unmarked_loop0_loop0.body
    by_cases hz : w = 0#u64
    · subst w; simp only [bne_self_eq_false, Bool.false_eq_true, ↓reduceIte, spec_ok]; exact hs
    rw [ite_eq_left (by simpa using hz)]
    let k := (core.num.U64.BITS.wrapping_sub 1#u32).wrapping_sub (core.num.U64.leading_zeros w)
    obtain ⟨hk, hb, hmax⟩ := hi_bit hz
    let x := ((UScalar.cast .U32 idx).wrapping_mul core.num.U64.BITS).wrapping_add k
    have hx : x.val = idx.val * 64 + k.val := slot_val idx hi _ hk
    obtain ⟨u, hu, huv⟩ := push_ex v.blinded_free x (by
      have := hs.count hw; simp [U32.max, U32.numBits]; omega)
    have hs' := hs.push hk hb hmax huv hx
    have hdec : TAG - u.val.length < TAG - v.blinded_free.val.length := by
      have hl : u.val.length ≤ TAG := hs'.count hw
      rw [huv, List.length_append, List.length_singleton] at hl ⊢; omega
    simp only [lift, bind_ok]
    conv => lhs; arg 1; equals (ok u) => exact hu
    rw [bind_ok, spec_ok]
    exact ⟨hs', hdec⟩
  · exact h


theorem masked_word {ws : List U64} {i : Nat} {w mask : U64} {n : Nat} (hw : ws[i]? = some w)
    (hm : ∀ k, k < 64 → (mask.val.testBit k = true ↔ i * 64 + k < n)) (s : Nat) :
    Waiting i (~~~w &&& mask) s ↔ i * 64 ≤ s ∧ s < (i + 1) * 64 ∧ s < n ∧ ¬ Marked ws s := by
  have h : (~~~w &&& mask).val = (~~~w).val &&& mask.val := by simp
  have hk : s % 64 < 64 := by omega
  rw [Waiting, h, Nat.testBit_and, Bool.and_eq_true, inv_bit w hk, Bool.not_eq_true',
    hm _ hk]
  by_cases he : s / 64 = i
  · have heq : i * 64 + s % 64 = s := by omega
    have hv := marked_at hw hk
    rw [heq] at hv ⊢
    rw [hv]
    simp [he, show i * 64 ≤ s by omega, show s < (i + 1) * 64 by omega, and_comm]
  · by_cases hlt : i * 64 ≤ s
    · simp [he, show ¬ s < (i + 1) * 64 by omega]
    · simp [he, hlt]

theorem FreeScan.start_word {a b ws i} (h : FreeScan a ws (i + 1) b 0#u64)
    {w mask : U64} (hw : ws[i]? = some w)
    (hm : ∀ k, k < 64 → (mask.val.testBit k = true ↔ i * 64 + k < a.blinded.val.length)) :
    FreeScan a ws i b (~~~w &&& mask) := by
  have he := h.exactSlots
  simp only [wait_zero, or_false] at he
  refine ⟨h.nodes, h.free, h.blind, h.sorted, ?_, ?_⟩
  · intro s hs t ht
    exact lt_of_lt_of_le ((masked_word hw hm s).mp hs).2.1 ((he t).mp ht).1
  · intro s
    rw [masked_word hw hm, he]
    by_cases hle : (i + 1) * 64 ≤ s
    · simp [hle, Nat.not_lt.mpr hle, show i * 64 ≤ s by omega]
    · simp [hle, Nat.lt_of_not_le hle]

theorem covered (ws : Slice U64) (t : U32) (idx : Usize) {n : Nat}
    (hspan : n ≤ ws.val.length * 64 ∧ ws.val.length * 64 < n + 64)
    (hsize : ws.val.length * 64 ≤ TAG) (ht : t.val = n % 64) (hi : idx.val < ws.val.length) :
    ∃ mask : U64,
      (if idx.wrapping_add 1#usize = ws.len then
        if t != 0#u32 then do
          let shifted ← lift (U64.wrapping_shl 1#u64 t)
          ok (U64.wrapping_sub shifted 1#u64)
        else ok core.num.U64.MAX
       else ok core.num.U64.MAX) = ok mask ∧
      ∀ k, k < 64 → (mask.val.testBit k = true ↔ idx.val * 64 + k < n) := by
  have hadd := inc idx (by omega)
  split
  · rename_i heq
    have hl := congrArg UScalar.val heq
    rw [hadd, Slice.len_val] at hl
    change idx.val + 1 = ws.val.length at hl
    split
    · rename_i hne
      have hpos : t.val ≠ 0 := by
        intro hz
        have ht0 : t = 0#u32 := UScalar.eq_of_val_eq hz
        simp [ht0] at hne
      have hlt : t.val < 64 := by omega
      simp only [lift, bind_ok]
      refine ⟨_, rfl, ?_⟩
      intro k hk
      have hv : ((U64.wrapping_shl 1#u64 t).wrapping_sub 1#u64).val = 2 ^ t.val - 1 := by
        have h1 : (1#u64 : U64).val = 1 := rfl
        rw [U64.wrapping_sub_val_eq, shl_one64 _ hlt, h1]
        have hpow := Nat.pow_lt_pow_right (by omega : 1 < 2) hlt
        have h64 : UScalar.size .U64 = 2 ^ 64 := by rw [UScalar.size_def]; rfl
        have := Nat.one_le_two_pow (n := t.val)
        rw [h64, show 2 ^ t.val + (2 ^ 64 - 1) = 2 ^ t.val - 1 + 2 ^ 64 by omega, Nat.add_mod_right]
        exact Nat.mod_eq_of_lt (by omega)
      rw [hv, Nat.testBit_two_pow_sub_one, decide_eq_true_eq]
      omega
    · rename_i hz
      have ht0 : t = 0#u32 := UScalar.eq_of_val_eq (by simpa using hz)
      rw [ht0] at ht
      change 0 = n % 64 at ht
      exact ⟨_, rfl, fun k hk => iff_of_true (max_bit hk) (by omega)⟩
  · rename_i hne
    have hlt : idx.val + 1 < ws.val.length := by
      have h : idx.val + 1 ≠ ws.val.length := by simpa only [UScalar.eq_equiv, hadd, Slice.len_val] using hne
      omega
    exact ⟨_, rfl, fun k hk => iff_of_true (max_bit hk) (by omega)⟩


/-- The non-compacting path visits words backwards and pops the highest remaining
bit of the masked complement. Thus the free list is exactly the unmarked slots,
in strictly descending order, and the next reuse will take the lowest free slot. -/
theorem collect_unmarked_spec (a : Arena) (hw : Wf a) (empty : a.blinded_free.val = [])
    (ws : Slice U64) (stop : Usize) (hn : stop.val = a.blinded.val.length)
    (hspan : stop.val ≤ ws.val.length * 64 ∧ ws.val.length * 64 < stop.val + 64)
    (hsize : ws.val.length * 64 ≤ TAG) :
    arena.node_arena.NodeArena.collect_unmarked a ws stop ⦃ b =>
      FreeScan a ws.val 0 b 0#u64 ⦄ := by
  obtain ⟨n, he, hv⟩ := word_bits
  obtain ⟨r, hr, hrv⟩ := spec_to_ok (UScalar.rem_spec stop (y := n) (by omega))
  rw [hv] at hrv
  let tailBits := UScalar.cast .U32 r
  have htail : tailBits.val = a.blinded.val.length % 64 := by
    rw [cast32 _ (by omega), hrv, hn]
  rw [hn] at hspan
  simp only [arena.node_arena.NodeArena.collect_unmarked, he, bind_ok, hr, lift,
    arena.node_arena.NodeArena.collect_unmarked_loop0]
  apply loop.spec_decr_nat (fun x => x.2.val) (fun x => x.2.val ≤ ws.val.length ∧ FreeScan a ws.val x.2.val x.1 0#u64)
  · rintro ⟨b, i⟩ ⟨hi, hscan⟩
    dsimp only at hi hscan ⊢
    unfold arena.node_arena.NodeArena.collect_unmarked_loop0.body
    by_cases hp : 0 < i.val
    · let j := i.wrapping_sub 1#usize
      have hj : j.val = i.val - 1 := dec i hp
      have hlt : j.val < ws.val.length := by omega
      have hidx : i.val = j.val + 1 := by omega
      obtain ⟨mask, hmask, hbits⟩ := covered ws tailBits j hspan hsize htail hlt
      rw [hidx] at hscan
      have hstart := hscan.start_word (List.getElem?_eq_getElem hlt) hbits
      rw [ite_eq_left (by simpa using hp)]
      simp only [lift, bind_ok]
      simp only [lift, bind_ok] at hmask
      conv => lhs; arg 1; equals (ok mask) => exact hmask
      rw [bind_ok, slice_index_ok ws _ hlt, bind_ok]
      apply spec_bind (free_word a hw ws.val j (by omega) b _ hstart)
      intro z hdone
      rw [spec_ok]
      exact ⟨⟨hlt.le, hdone⟩, show j.val < i.val by omega⟩
    · rw [ite_eq_right (by simpa using hp), spec_ok]
      have heq : i.val = 0 := by omega
      rw [heq] at hscan
      exact hscan
  · refine ⟨le_rfl, rfl, rfl, rfl, by simp [freeSlots, empty], by simp [wait_zero], ?_⟩
    intro s
    change s ∈ freeSlots a ∨ Waiting _ _ _ ↔ ws.val.length * 64 ≤ s ∧ _
    simp only [freeSlots, empty, List.map_nil, List.not_mem_nil, wait_zero, or_self, false_iff]
    rintro ⟨h1, h2, _⟩; omega

theorem FreeScan.wf {a ws b} (h : FreeScan a ws 0 b 0#u64) (hw : Wf a) : Wf b := by
  refine ⟨by rw [h.nodes]; exact hw.nodes_le, by rw [h.blind]; exact hw.blinded_le,
    by rw [h.free]; exact hw.free_nodup, ?_, h.sorted.nodup, ?_⟩
  · intro i hi; rw [h.free] at hi; rw [h.nodes]; exact hw.free_slot _ hi
  · intro i hi
    rw [h.blind]
    exact ((h.exactSlots _).mp (.inl (List.mem_map_of_mem hi))).2.1

theorem FreeScan.live {a ws b} (h : FreeScan a ws 0 b 0#u64) {s : Nat} (hs : Marked ws s) :
    blindedView b s = a.blinded.val[s]? := by
  have hne : s ∉ freeSlots b := fun hm => ((h.exactSlots _).mp (.inl hm)).2.2 hs
  unfold freeSlots at hne
  rw [blindedView, ite_eq_right hne, h.blind]

end sweep
end reth_trie_sparse.spec
