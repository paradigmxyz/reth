import RethTrieSparse.Spec.SweepPack

/-! # Reindexing the dense children of every branch -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
namespace sweep

/-- A known-length in-place pass: the prefix satisfies R, the suffix is unchanged. -/
structure Pass {α : Type} (R : α → α → Prop) (xs ys : List α) (i : Nat) : Prop where
  le : i ≤ xs.length
  len : ys.length = xs.length
  get : ∀ (j : Nat) x, xs[j]? = some x → ∃ y, ys[j]? = some y ∧ (if j < i then R x y else x = y)

theorem Pass.start {α : Type} (R : α → α → Prop) (xs : List α) : Pass R xs xs 0 :=
  ⟨Nat.zero_le _, rfl, fun _ _ hx => ⟨_, hx, by simp⟩⟩

theorem Pass.current {α : Type} {R : α → α → Prop} {xs ys i x} (h : Pass R xs ys i)
    (hx : xs[i]? = some x) : ys[i]? = some x := by
  obtain ⟨y, hy, he⟩ := h.get _ _ hx
  rw [ite_eq_right (Nat.lt_irrefl _)] at he; exact he.symm ▸ hy

theorem Pass.step {α : Type} {R : α → α → Prop} {xs ys i x y} (h : Pass R xs ys i)
    (hx : xs[i]? = some x) (hr : R x y) : Pass R xs (ys.set i y) (i + 1) := by
  have hi := (List.getElem?_eq_some_iff.mp hx).1
  refine ⟨hi, by rw [List.length_set, h.len], ?_⟩
  intro j z hz
  by_cases he : i = j
  · subst j; rw [hx] at hz; cases hz
    exact ⟨_, List.getElem?_set_self (by rwa [h.len]), by rw [ite_eq_left (by omega)]; exact hr⟩
  · rw [List.getElem?_set_ne he]
    simp only [show j < i + 1 ↔ j < i by omega]
    exact h.get _ _ hz

theorem Pass.noop {α : Type} {R : α → α → Prop} {xs ys i x} (h : Pass R xs ys i)
    (hx : xs[i]? = some x) (hr : R x x) : Pass R xs ys (i + 1) := by
  have hs := h.step hx hr
  obtain ⟨hi, he⟩ := List.getElem?_eq_some_iff.mp (h.current hx)
  rwa [← he, List.set_getElem_self hi] at hs

theorem Pass.complete {α : Type} {R : α → α → Prop} {xs ys} (h : Pass R xs ys xs.length)
    {i : Nat} {x} (hx : xs[i]? = some x) : ∃ y, ys[i]? = some y ∧ R x y := by
  obtain ⟨y, hy, hh⟩ := h.get _ _ hx
  rw [ite_eq_left (List.getElem?_eq_some_iff.mp hx).1] at hh
  exact ⟨y, hy, hh⟩

def Recode (f : Nat → Nat) (x y : Child) : Prop :=
  if TAG ≤ x.val then y.val = f (x.val - TAG) + TAG else y = x

inductive Rewritten (f : Nat → Nat) : Node → Node → Prop where
  | other {n} (notBranch : ∀ B, n ≠ .Branch B) : Rewritten f n n
  | branch {B D : BranchData} (state : D.state = B.state) (mask : D.state_mask = B.state_mask)
      (masks : D.branch_masks = B.branch_masks)
      (pass : Pass (Recode f) (childrenOf B) (childrenOf D) (childrenOf B).length) :
      Rewritten f (.Branch B) (.Branch D)

def Tracked (a : Arena) (ws : List U64) : Prop :=
  ∀ i d c, RefAt a i d c → TAG ≤ c.val → Marked ws (c.val - TAG)

theorem before_rank (w : U64) (k : U32) (hk : k.val < 64) :
    rank (w &&& (U64.wrapping_shl 1#u64 k).wrapping_sub 1#u64).val 64 = rank w.val k.val := by
  have hs : ((U64.wrapping_shl 1#u64 k).wrapping_sub 1#u64).val = 2 ^ k.val - 1 := by
    have ht : (1#u64 : U64).val ≤ (U64.wrapping_shl 1#u64 k).val := by
      rw [shl_one64 _ hk]; exact Nat.one_le_two_pow
    rw [show ((U64.wrapping_shl 1#u64 k).wrapping_sub 1#u64).val =
      (U64.wrapping_shl 1#u64 k).val - (1#u64 : U64).val from sub_val _ _ ht, shl_one64 _ hk]; rfl
  have he : ∀ w' : U64, (w &&& w').val = w.val &&& w'.val := by simp
  rw [he, hs]
  rw [← rank_gap hk.le (m := w.val &&& (2 ^ k.val - 1)) (by
    intro j hj _; simp [Nat.not_lt.mpr hj])]
  unfold rank
  congr 1
  apply List.filter_congr
  intro j hj
  simp [List.mem_range.mp hj]

theorem mutable_child (xs : ChildVec) (d : Usize) (c : Child) (h : xs.items.val[d.val]? = some c) :
    ∃ back : Child → ChildVec,
      smallvec.SmallVec.Insts.CoreOpsIndexIndexMut.index_mut (Array.Insts.SmallvecArray Child 16#usize)
        (core.slice.index.SliceIndexUsizeSlice Child) xs d = ok (c, back) ∧
      ∀ y, (back y).items.val = xs.items.val.set d.val y := by
  change ∃ back, (do
    let (x, f) ← xs.items.index_mut_usize d
    ok (x, (fun y => (⟨f y⟩ : ChildVec)))) = ok (c, back) ∧ _
  rw [slice_mut_hit _ _ h, bind_ok]
  exact ⟨_, rfl, fun _ => by simp⟩


theorem packed_handle (ws : Slice U64) (os : alloc.vec.Vec U32) (ho : Offsets ws.val os ws.val.length)
    (slot : U32) (ht : slot.val < TAG) (hm : Marked ws.val slot.val) :
    ∃ word bit w off low z,
      UScalar.cast .Usize slot / UScalar.cast .Usize core.num.U64.BITS = ok word ∧
      slot % core.num.U64.BITS = ok bit ∧ Slice.index_usize ws word = ok w ∧
      alloc.vec.Vec.index (core.slice.index.SliceIndexUsizeSlice U32) os word = ok off ∧
      core.num.U64.count_ones (w &&& (U64.wrapping_shl 1#u64 bit).wrapping_sub 1#u64) = ok low ∧
      arena.node_arena.BranchChild.blinded (U32.wrapping_add off low) = ok z ∧
      z.val = position ws.val slot.val + TAG := by
  have hb : (UScalar.cast .Usize core.num.U64.BITS).val = 64 := by rw [cast_u32_usize]; rfl
  obtain ⟨word, hword, hi⟩ := usz_floor (UScalar.cast .Usize slot) _ (by rw [hb]; decide)
  rw [hb, cast_u32_usize] at hi
  obtain ⟨bit, hbit, hk⟩ := spec_to_ok (UScalar.rem_spec slot (y := core.num.U64.BITS) (by decide))
  change bit.val = slot.val % 64 at hk
  have hlt : bit.val < 64 := by omega
  have hpos := pos_le hm
  obtain ⟨w, hw, -⟩ := hm
  have hw' := hw
  rw [← hi] at hw'
  obtain ⟨hidx, hx⟩ := List.getElem?_eq_some_iff.mp hw'
  obtain ⟨off, hoff, hv⟩ := ho.get _ hidx
  obtain ⟨low, hlo, hlow⟩ := count (w &&& (U64.wrapping_shl 1#u64 bit).wrapping_sub 1#u64)
  rw [before_rank w bit hlt, hk] at hlow
  have hsum : (U32.wrapping_add off low).val = position ws.val slot.val := by
    have he : off.val + low.val = position ws.val slot.val := by
      rw [position, hw, Option.getD_some, hv, hi, hlow]
    rw [U32.wrapping_add_val_eq, he, u32_size, Nat.mod_eq_of_lt (by omega)]
  obtain ⟨z, hz, hzv⟩ := blinded_spec (U32.wrapping_add off low) (by omega)
  exact ⟨word, bit, w, off, low, z, hword, hbit, by rw [slice_index_ok _ _ hidx, hx],
    vec_read _ hoff, hlo, hz, by rw [hzv, hsum]⟩

theorem read_child {xs : ChildVec} {c : Child} {d : Usize} (h : xs.items.val[d.val]? = some c) :
    smallvec.SmallVec.Insts.CoreOpsIndexIndex.index (Array.Insts.SmallvecArray Child 16#usize)
      (core.slice.index.SliceIndexUsizeSlice Child) xs d = ok c := by
  obtain ⟨hi, he⟩ := List.getElem?_eq_some_iff.mp h
  change Slice.index_usize xs.items d = ok c
  rw [slice_index_ok _ _ hi, he]

theorem rewrite_children (ws : Slice U64) (os : alloc.vec.Vec U32) (ho : Offsets ws.val os ws.val.length)
    (B : BranchData) (ht : ∀ (d : Nat) (c : Child), (childrenOf B)[d]? = some c →
      TAG ≤ c.val → Marked ws.val (c.val - TAG)) :
    arena.node_arena.NodeArena.compact_blinded_loop1_loop0 ws os B 0#usize ⦃ y =>
      Rewritten (position ws.val) (.Branch B) (.Branch ⟨y.1, y.2.1, y.2.2.1, y.2.2.2⟩) ⦄ := by
  unfold arena.node_arena.NodeArena.compact_blinded_loop1_loop0
  apply loop.spec_decr_nat (fun x => (childrenOf B).length - x.2.val)
    (fun x => x.1.state = B.state ∧ x.1.state_mask = B.state_mask ∧ x.1.branch_masks = B.branch_masks ∧
      Pass (Recode (position ws.val)) (childrenOf B) (childrenOf x.1) x.2.val)
  · rintro ⟨D, d⟩ ⟨hs, hm, hms, hpass⟩
    dsimp only at hs hm hms hpass ⊢
    unfold arena.node_arena.NodeArena.compact_blinded_loop1_loop0.body
    rw [smallvec.SmallVec.len, bind_ok]
    have hlen : D.children.items.val.length = (childrenOf B).length := hpass.len
    by_cases hd : d.val < (childrenOf B).length
    · rw [ite_eq_left (by rw [UScalar.lt_equiv, Slice.len_val]; change d.val < D.children.items.val.length; rwa [hlen])]
      have hd' : d.val < D.children.items.val.length := hlen.symm ▸ hd
      obtain ⟨d', hinc, hval⟩ := usize_add_one d (by have := D.children.items.property; have := usize_max_lt_size; omega)
      have hx := List.getElem?_eq_getElem hd
      generalize (childrenOf B)[d.val] = c at hx
      have hget : D.children.items.val[d.val]? = some c := hpass.current hx
      obtain ⟨o, he, hone, hnone⟩ := blinded_slot_spec c
      rw [read_child hget, bind_ok, he, bind_ok]
      cases o with
      | none =>
        simp only [bind_ok, hinc, spec_ok, hval]
        have hrec : Recode (position ws.val) c c := by rw [Recode, ite_eq_right (Nat.not_le.mpr (hnone.mp rfl))]
        exact ⟨⟨hs, hm, hms, hpass.noop hx hrec⟩, by omega⟩
      | some slot =>
        obtain ⟨htag, hslot⟩ := (hone slot).mp rfl
        have hmark : Marked ws.val slot.val := by rw [hslot]; exact ht _ _ hx htag
        obtain ⟨word, bit, w, off, low, z, hdiv, hrem, hw, hoff, hcount, hz, hzv⟩ :=
          packed_handle ws os ho slot (by have := u32_lt c; omega) hmark
        obtain ⟨back, hwrite, hnew⟩ := mutable_child D.children d c hget
        have hrec : Recode (position ws.val) c z := by rw [Recode, ite_eq_left htag, hzv, hslot]
        simp only [arena.node_arena.WORD_BITS, lift, bind_ok, hdiv, hrem, hw, hoff, hcount, hz, hwrite,
          uncurry_apply_pair, spec_ok]
        have hv : (d.wrapping_add 1#usize).val = d.val + 1 := by
          have := show d.wrapping_add 1#usize = d' from by simpa only [lift, ok.injEq] using hinc
          rwa [this]
        simp only [hv]
        refine ⟨⟨hs, hm, hms, ?_⟩, by omega⟩
        change Pass _ _ (back z).items.val _
        rw [hnew]
        exact hpass.step hx hrec
    · rw [ite_eq_right (by rw [UScalar.lt_equiv, Slice.len_val]; change ¬ d.val < D.children.items.val.length; rwa [hlen]),
        spec_ok]
      have heq : d.val = (childrenOf B).length := by have := hpass.le; omega
      rw [heq] at hpass
      exact .branch hs hm hms hpass
  · exact ⟨rfl, rfl, rfl, .start _ _⟩


theorem rewrite_nodes (a : Arena) (hw : Wf a) (ws : Slice U64) (ht : Tracked a ws.val)
    (os : alloc.vec.Vec U32) (ho : Offsets ws.val os ws.val.length) :
    arena.node_arena.NodeArena.compact_blinded_loop1 a.nodes ws os 0#usize ⦃ v =>
      Pass (Rewritten (position ws.val)) a.nodes.val v.val a.nodes.val.length ⦄ := by
  unfold arena.node_arena.NodeArena.compact_blinded_loop1
  apply loop.spec_decr_nat (fun x => a.nodes.val.length - x.2.val)
    (fun x => Pass (Rewritten (position ws.val)) a.nodes.val x.1.val x.2.val)
  · rintro ⟨v, i⟩ h
    dsimp only at h ⊢
    unfold arena.node_arena.NodeArena.compact_blinded_loop1.body
    dsimp only
    have hlen := h.len
    by_cases hi : i.val < a.nodes.val.length
    · have hv : i.val < v.val.length := by rwa [hlen]
      rw [ite_eq_left (by rw [UScalar.lt_equiv]; exact hv), index_mut_usize_eq v i hv, bind_ok]
      simp only [uncurry_apply_pair]
      have hi' := inc i (lt_of_lt_of_le hi hw.nodes_le)
      have hget := List.getElem?_eq_getElem hi
      generalize a.nodes.val[i.val] = n at hget
      have he := h.current hget
      rw [List.getElem?_eq_getElem hv] at he
      rw [Option.some.inj he]
      have step : ∀ n', Rewritten (position ws.val) n n' →
          Pass (Rewritten (position ws.val)) a.nodes.val (v.set i n').val (i.val + 1) ∧
          a.nodes.val.length - (i.val + 1) < a.nodes.val.length - i.val :=
        fun n' hrel => ⟨by rw [alloc.vec.Vec.set_val_eq]; exact h.step hget hrel, by omega⟩
      cases n with
      | Branch B =>
        have hn : nodesView a i.val = some (.Branch B) := nodesView_some.mpr ⟨hget, rfl⟩
        apply spec_bind (rewrite_children ws os ho B (fun d c hc => ht _ d c ⟨_, hn, _, rfl, hc⟩))
        rintro ⟨s, cs, mask, masks⟩ hbr
        simp only [uncurry_apply_pair, lift, bind_ok, spec_ok, hi']
        exact step _ hbr
      | _ =>
        simp only [lift, bind_ok, spec_ok, hi']
        exact step _ (.other (by simp))
    · have hle := h.le
      rw [ite_eq_right (by rw [UScalar.lt_equiv]; change ¬ i.val < v.val.length; rwa [hlen]), spec_ok]
      rw [show i.val = a.nodes.val.length by omega] at h
      exact h
  · exact .start _ _

end sweep
end reth_trie_sparse.spec
