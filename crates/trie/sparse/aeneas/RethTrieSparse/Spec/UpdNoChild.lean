import RethTrieSparse.Spec.UpdCache

/-! # Leaf updates on the arena: a new child in an empty branch slot

upsert_nochild_root: when seek stops at a branch whose slot for the next nibble is empty,
upsert_leaf inserts a leaf there and the root denotes the update of its trie at the key. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

/-! ## Setting a mask bit -/

theorem testBit_or_pow (m x n : Nat) : (m ||| 2 ^ x).testBit n = (m.testBit n || decide (n = x)) := by
  rw [Nat.testBit_or, Nat.testBit_two_pow]
  by_cases h : n = x
  · subst h; simp
  · simp only [h, show ¬ x = n from fun e => h e.symm, decide_false]

theorem rank_or_pow {m x : Nat} (hx : m.testBit x = false) :
    ∀ n, rank (m ||| 2 ^ x) n = rank m n + (if x < n then 1 else 0)
  | 0 => by simp [rank]
  | n + 1 => by
    rw [rank_succ, rank_succ, rank_or_pow hx n, testBit_or_pow]
    by_cases h : n = x
    · subst h; simp [hx]
    · by_cases h2 : x < n
      · simp [h, h2, show x < n + 1 by omega]; omega
      · simp [h, h2, show ¬ x < n + 1 by omega]

theorem popcount16_or_pow {m x : Nat} (hx16 : x < 16) (hx : m.testBit x = false) :
    popcount16 (m ||| 2 ^ x) = popcount16 m + 1 := by
  have := rank_or_pow hx 16
  rw [if_pos hx16] at this
  rw [← setBits_length, ← setBits_length]
  exact this

theorem setBitIf_val (m : alloy_trie.mask.TrieMask) (x : Nat) (h : x < 16) :
    (setBitIf m x h true).bits.val = m.bits.val ||| 2 ^ x := by
  have hb : m.bits.val ||| 2 ^ x < 2 ^ 16 :=
    Nat.or_lt_two_pow (by have := m.bits.hBounds; simpa [U16.numBits] using this) (Nat.pow_lt_pow_right (by omega) h)
  unfold setBitIf
  simp only [ite_true, u16OfNat, UScalar.val, BitVec.toNat_ofNat]
  exact Nat.mod_eq_of_lt hb

/-- ArenaSparseNodeBranch::set_child on an empty slot: the mask gains the bit and the child is
inserted at its rank. -/
theorem set_child_spec (B : BranchData) (x : Fin 16) (hx : (maskOf B).testBit x.val = false)
    (hlen : (childrenOf B).length = popcount16 (maskOf B)) (c : arena.node_arena.BranchChild) :
    ∃ B', arena.nodes.ArenaSparseNodeBranch.set_child B (model.nibbleU8 x) c = ok B' ∧
      maskOf B' = maskOf B ||| 2 ^ x.val ∧
      childrenOf B' = (childrenOf B).insertIdx (rank (maskOf B) x.val) c ∧
      B'.state = .Dirty ∧ B'.branch_masks = B.branch_masks := by
  have hxv : (model.nibbleU8 x).val = x.val := by
    simp [model.nibbleU8, u8OfNat, UScalar.val]; omega
  obtain ⟨r, hr, hrv⟩ := count_below_spec B.state_mask (model.nibbleU8 x) (by rw [hxv]; exact x.isLt)
  have hrle : r.val ≤ (childrenOf B).length := by
    rw [hrv, hxv, hlen, ← setBits_length]
    exact rank_le_rank (m := maskOf B) (show x.val ≤ 16 by omega)
  have h16 := popcount16_le (maskOf B)
  unfold arena.nodes.ArenaSparseNodeBranch.set_child
  simp only [arena.branch_child_idx.BranchChildIdx.insertion_point, hr, bind_ok,
    alloy_trie.mask.TrieMask.set_bit, hxv, x.isLt, dif_pos, arena.branch_child_idx.BranchChildIdx.get,
    smallvec.SmallVec.insert, u8_cast_usize_val]
  rw [dif_pos ⟨by simpa [childrenOf] using hrle, by simp [childrenOf] at hlen ⊢; scalar_tac⟩]
  simp only [bind_ok]
  refine ⟨_, rfl, setBitIf_val _ _ x.isLt, ?_, rfl, rfl⟩
  simp [childrenOf, hrv, hxv, maskOf]

/-! ## Slots after inserting a child -/

theorem children_insert_rank {m x i : Nat} (hx : m.testBit x = false) (hi : m.testBit i = true) (hne : i ≠ x)
    (l : List arena.node_arena.BranchChild) (c : arena.node_arena.BranchChild) :
    (l.insertIdx (rank m x) c)[rank (m ||| 2 ^ x) i]? = l[rank m i]? := by
  rw [rank_or_pow hx, List.getElem?_insertIdx]
  by_cases hlt : i < x
  · have h1 := rank_lt_rank (m := m) hlt hi
    simp [show ¬ x < i by omega, h1]
  · have hxi : x < i := by omega
    have h1 : rank m x ≤ rank m i := rank_le_rank (by omega)
    simp only [hxi, ite_true]
    rw [if_neg (by omega), if_neg (by omega)]
    simp

theorem slots_insert {a a' : Arena} (hb : BlindedLe a a') {f f' : Nat} {B B' : BranchData} {x : Fin 16}
    (hx : (maskOf B).testBit x.val = false) (hm : maskOf B' = maskOf B ||| 2 ^ x.val)
    {c : arena.node_arena.BranchChild} (hch : childrenOf B' = (childrenOf B).insertIdx (rank (maskOf B) x.val) c)
    (hlen : (childrenOf B).length = popcount16 (maskOf B)) (hcT : c.val < TAG)
    {ts : List ATrie} (hts : slotsTree f a B 16 0 = some ts) {tc' : ATrie} (htc' : subtreeAt f' a' c = some tc')
    (hag : ∀ c2 ∈ childrenOf B, c2.val < TAG → AgreeFrom a a' c2.val) :
    slotsTree (max f f') a' B' 16 0 = some (ts.set x.val tc') ∧ ts[x.val]? = some .empty := by
  obtain ⟨hl, hget⟩ := slotsTree_get hts
  have hxe : ts[x.val]? = some .empty := by
    have := hget x.val x.isLt
    simp only [Nat.zero_add] at this
    rw [← this]; unfold slotTree; rw [if_neg (by simp [hx])]
  refine ⟨?_, hxe⟩
  apply slotsTree_of_get (by simp [hl])
  intro i hi
  simp only [Nat.zero_add]
  by_cases hix : i = x.val
  · subst hix
    rw [List.getElem?_set_self (by omega)]
    unfold slotTree
    rw [hm, testBit_or_pow, if_pos (by simp), hch, rank_or_pow hx, if_neg (by omega), Nat.add_zero,
      List.getElem?_insertIdx_self, if_pos (by rw [hlen, ← setBits_length]; exact rank_le_rank (by omega))]
    simp only
    rw [if_neg (show ¬ TAG ≤ c.val by omega)]
    exact subtreeAt_mono (Nat.le_max_right _ _) htc'
  · rw [List.getElem?_set_ne (Ne.symm hix)]
    have hg := hget i hi
    simp only [Nat.zero_add] at hg
    rw [← hg]
    unfold slotTree
    rw [hm, testBit_or_pow]
    by_cases hbit : (maskOf B).testBit i = true
    · simp only [hbit, Bool.true_or, ite_true]
      rw [hch, children_insert_rank hx hbit hix]
      cases hc2 : (childrenOf B)[rank (maskOf B) i]? with
      | none => rfl
      | some c2 =>
        simp only
        by_cases hT : TAG ≤ c2.val
        · simp only [hT, ite_true]
          cases hv : blindedView a (c2.val - TAG) with
          | none =>
            exfalso
            have : slotTree f a B i = none := by unfold slotTree; simp [hbit, hc2, hT, hv]
            rw [hg] at this
            rw [List.getElem?_eq_getElem (by omega)] at this
            simp at this
          | some r => rw [hb _ _ hv]
        · simp only [hT, ite_false]
          have hs : slotTree f a B i = subtreeAt f a c2 := by unfold slotTree; simp [hbit, hc2, hT]
          rw [hg] at hs
          rw [List.getElem?_eq_getElem (by omega)] at hs
          have h1 := subtreeAt_frame hb hs.symm (hag c2 (List.mem_of_getElem? hc2) (by omega))
          rw [subtreeAt_mono (Nat.le_max_left _ _) h1]
          exact hs
    · have hbit' : (maskOf B).testBit i = false := by simpa using hbit
      simp [hbit', hix]

/-! ## Changes below the head or in fresh nodes -/

theorem occ_of_denotes {a : Arena} {f : Nat} {i : arena.node_arena.Index} {t : ATrie}
    (ht : subtreeAt f a i = some t) : ∃ n, nodesView a i.val = some n := by
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht
  cases h : nodesView a i.val with
  | none => rw [h] at ht; simp at ht
  | some n => exact ⟨n, rfl⟩

theorem reach_occ {a : Arena} (hok : SeekOK a) {f : Nat} {i : arena.node_arena.Index} {t : ATrie}
    (ht : subtreeAt f a i = some t) {w : Nat} (hw : Reach a i.val w) : ∃ n, nodesView a w = some n := by
  rcases Relation.reflTransGen_iff_eq_or_transGen.mp hw with rfl | h
  · exact occ_of_denotes ht
  · obtain ⟨f', yi, t', rfl, ht', -⟩ := transGen_pot hok h rfl ht
    exact occ_of_denotes ht'

theorem sibAgree_of' {a a' : Arena} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    {P : List (Fin 16)} {x y : Entry} (hl : SLink a P x y) {f : Nat} {t : ATrie}
    (ht : subtreeAt f a x.index = some t)
    (hchg : ∀ z, nodesView a' z ≠ nodesView a z → Reach a y.index.val z ∨ nodesView a z = none) :
    SibAgree a a' P x y := by
  intro nod j B hn hj hB z hz hzb c2 hc2 hc2T hne w hw
  by_contra hw'
  obtain ⟨nod0, j0, B0, hn0, hj0, hB0, hcy, -⟩ := hl.childOf
  rw [hn] at hn0; cases hn0; rw [hj] at hj0; cases hj0; rw [hB] at hB0; cases hB0
  obtain ⟨g, tj, htj⟩ := branchIdx_denotes ht hn hj hB
  have hc2c : ChildOf a j.val c2.val := Or.inr ⟨B, c2, hB, List.mem_of_getElem? hc2, hc2T, rfl⟩
  rcases hchg w hw' with hr | hnone
  · exact disjoint_siblings hU hcy hc2c (fun h => hne (UScalar.eq_of_val_eq h).symm) (no_cycle hok g htj) w hw hr
  · obtain ⟨f2, ci, t2, hci, ht2, -⟩ := child_pot hok hc2c rfl htj
    have hci' : ci = c2 := UScalar.eq_of_val_eq hci
    subst hci'
    obtain ⟨n, hn2⟩ := reach_occ hok ht2 hw
    rw [hn2] at hnone; cases hnone

theorem shapeKept_of {a a' : Arena} (hok : SeekOK a) {P : List (Fin 16)} {x y : Entry} (hl : SLink a P x y)
    {e : Entry} (hye : Reach a y.index.val e.index.val) {f : Nat} {t : ATrie} (ht : subtreeAt f a x.index = some t)
    (hchg : ∀ z, nodesView a' z ≠ nodesView a z → Reach a e.index.val z ∨ nodesView a z = none) :
    ShapeKept a a' x := by
  intro nod j B hn hj hB
  obtain ⟨nod0, j0, B0, hn0, hj0, hB0, hcy, hxj⟩ := hl.childOf
  rw [hn] at hn0; cases hn0; rw [hj] at hj0; cases hj0; rw [hB] at hB0; cases hB0
  obtain ⟨g, tj, htj⟩ := branchIdx_denotes ht hn hj hB
  have h1 : nodesView a' x.index.val = nodesView a x.index.val := by
    by_contra hc
    rcases hchg _ hc with hr | hnone
    · apply no_cycle hok f ht
      exact Relation.TransGen.trans_left (Relation.TransGen.trans_left
        (Relation.TransGen.tail' hxj hcy) hye) hr
    · rw [hn] at hnone; cases hnone
  have h2 : nodesView a' j.val = nodesView a j.val := by
    by_contra hc
    rcases hchg _ hc with hr | hnone
    · apply no_cycle hok g htj
      exact Relation.TransGen.trans_left (Relation.TransGen.head' hcy hye) hr
    · rw [hB] at hnone; cases hnone
  exact ⟨nod, B, by rw [h1, hn], rfl, by rw [h2, hB], rfl, rfl⟩

/-- Along the stack, when every changed node lies below the head or was free, every entry keeps
its shape and every sibling its subtree. -/
theorem keptAlong_of_below {a a' : Arena} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    {P : List (Fin 16)} {e : Entry}
    (hchg : ∀ z, nodesView a' z ≠ nodesView a z → Reach a e.index.val z ∨ nodesView a z = none) :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [e]) → ∀ f t, subtreeAt f a r.index = some t →
      KeptAlong a a' P (r :: l ++ [e]) := by
  intro l
  induction l with
  | nil =>
    intro r hc f t ht
    exact ⟨shapeKept_of hok hc.1 .refl ht hchg, sibAgree_of' hok hU hnd hc.1 ht hchg, trivial⟩
  | cons y l ih =>
    intro r hc f t ht
    obtain ⟨f', ty, hty⟩ := hc.1.child_denotes ht
    have hye := SChain.reach_last l y hc.2
    refine ⟨shapeKept_of hok hc.1 hye ht hchg, sibAgree_of' hok hU hnd hc.1 ht (fun z hz => by
      rcases hchg z hz with h | h
      · exact Or.inl (hye.trans h)
      · exact Or.inr h), ih y hc.2 f' ty hty⟩

theorem commonPrefix_self : ∀ l : List (Fin 16), model.commonPrefix l l = l.length
  | [] => by simp [model.commonPrefix]
  | x :: xs => by simp [model.commonPrefix, commonPrefix_self xs]

theorem extension_key_len_spec (n : Node) :
    arena.nodes.ArenaSparseNode.extension_key_len n = ok ⟨BitVec.ofNat _ (shortKeyOf n).length⟩ := by
  cases n <;> simp [arena.nodes.ArenaSparseNode.extension_key_len, nybbles.nibbles.Nibbles.len, shortKeyOf] <;> rfl

theorem slice_from_spec (fp : nybbles.nibbles.Nibbles) (K : Usize) (n : Nat) (hK : K.val = n)
    (hn : n ≤ fp.nibbles.length) :
    nybbles.nibbles.Nibbles.slice (core.ops.range.RangeFrom.Insts.CoreOpsRangeRangeBounds Std.Usize) fp
      { start := K } = ok ⟨fp.nibbles.drop n, by have := fp.length_le; simp; omega⟩ := by
  subst hK
  simp [nybbles.nibbles.Nibbles.slice, core.ops.range.RangeFrom.Insts.CoreOpsRangeRangeBounds,
    core.ops.range.RangeFrom.Insts.CoreOpsRangeRangeBounds.start_bound,
    core.ops.range.RangeFrom.Insts.CoreOpsRangeRangeBounds.end_bound, hn]

theorem branch_data_mut_spec2 (a : Arena) (i j : arena.node_arena.Index) (nod : Node) (B : BranchData)
    (hn : nodesView a i.val = some nod) (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B)) :
    ∃ back, arena.branch_data_mut a i = ok (B, back) ∧ ∀ B', Wf a →
      Wf (back B') ∧ nodesView (back B') = Function.update (nodesView a) j.val (some (.Branch B')) ∧
      blindedView (back B') = blindedView a := by
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a j _ hB
  refine ⟨fun B' => back (.Branch B'), ?_, fun B' hwf => hbackp (.Branch B') rfl hwf⟩
  simp [arena.branch_data_mut, branch_idx_spec a i nod hn, hj, core.option.Option.expect, Result.ofOption, hback,
      arena.nodes.ArenaSparseNode.branch_mut]

theorem branch_data_mut_len (a : Arena) (i j : arena.node_arena.Index) (nod : Node) (B : BranchData)
    (hn : nodesView a i.val = some nod) (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B))
    (back : BranchData → Arena) (h : arena.branch_data_mut a i = ok (B, back)) (B' : BranchData) :
    (back B').nodes.val.length = a.nodes.val.length := by
  obtain ⟨back0, hback, -⟩ := index_mut_spec a j _ hB
  have heq : arena.branch_data_mut a i = ok (B, fun B' => back0 (.Branch B')) := by
    simp [arena.branch_data_mut, branch_idx_spec a i nod hn, hj, core.option.Option.expect, Result.ofOption, hback,
      arena.nodes.ArenaSparseNode.branch_mut]
  rw [heq] at h; simp only [ok.injEq, Prod.mk.injEq, true_and] at h; subst h
  exact index_mut_len a j _ hB _ back0 hback _

theorem SLink.kept {a a' : Arena} {P : List (Fin 16)} {x y : Entry} (hl : SLink a P x y)
    (hk : ShapeKept a a' x) : SLink a' P x y := by
  obtain ⟨nod, j, B, xn, hn, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  obtain ⟨nod', B', hn', he, hB', hchB, hmB⟩ := hk nod j B hn hj hB
  refine ⟨nod', j, B', xn, hn', by rw [erase_branchIdxOf he]; exact hj, hB', by rw [erase_shortKeyOf he]; exact hpre,
    by rw [erase_shortKeyOf he]; exact hx, by rw [hmB]; exact htb, by rw [hchB, hmB]; exact hch, hlt,
    by rw [erase_shortKeyOf he]; exact hpl⟩

theorem SChain.kept {a a' : Arena} {P : List (Fin 16)} :
    ∀ l : List Entry, SChain a P l → KeptAlong a a' P l → SChain a' P l
  | [], _, _ => trivial
  | [_], _, _ => trivial
  | _ :: y :: rest, hc, hk => ⟨SLink.kept hc.1 hk.1, SChain.kept (y :: rest) hc.2 hk.2.2⟩

theorem node_insert {a a' : Arena} (hb : BlindedLe a a') {i j : arena.node_arena.Index} {nod : Node}
    {B B' : BranchData} (hn : nodesView a i.val = some nod)
    (hn' : ∀ k ch s, nod = .Extension k ch s → ∃ s', nodesView a' i.val = some (.Extension k ch s'))
    (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B))
    (hB' : nodesView a' j.val = some (.Branch B')) {x : Fin 16} (hx : (maskOf B).testBit x.val = false)
    (hm : maskOf B' = maskOf B ||| 2 ^ x.val) {c : arena.node_arena.BranchChild}
    (hch : childrenOf B' = (childrenOf B).insertIdx (rank (maskOf B) x.val) c)
    (hlen : (childrenOf B).length = popcount16 (maskOf B)) (hcT : c.val < TAG)
    {f : Nat} {t : ATrie} (ht : subtreeAt (f + 1) a i = some t) {f' : Nat} {tc' : ATrie}
    (htc' : subtreeAt f' a' c = some tc')
    (hag : ∀ c2 ∈ childrenOf B, c2.val < TAG → AgreeFrom a a' c2.val)
    {k : List (Fin 16)} {v : ByteArray} (hu : Upd .empty tc' k v) :
    ∃ g t', subtreeAt g a' i = some t' ∧ Upd t t' (shortKeyOf nod ++ x :: k) v ∧
      (Canonical tc' → Put t t' (shortKeyOf nod ++ x :: k) v) := by
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k0, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
    rw [hn] at hB; cases hB
    unfold subtreeAt at ht; rw [hn] at ht
    simp only [branchTree, Option.map_eq_some_iff] at ht
    obtain ⟨ts, hts, rfl⟩ := ht
    have hl := (slotsTree_get hts).1
    obtain ⟨hs, hx'⟩ := slots_insert hb hx hm hch hlen hcT hts htc' hag
    refine ⟨max f f' + 1, .branch (ts.set x.val tc'), ?_, ?_, ?_⟩
    · unfold subtreeAt; rw [hB']; simp [branchTree, hs]
    · simpa [shortKeyOf, Upd] using abstract.upd_branch hl hx' hu
    · intro hc'; exact (Patch.on_visible (fun _ h => by cases h; rfl) hc' hu).set hx'
  · cases ch with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j0 =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      obtain ⟨s', hn2⟩ := hn' _ _ _ rfl
      unfold subtreeAt at ht; rw [hn] at ht; simp only [hB] at ht
      simp only [branchTree, Option.map_map, Option.map_eq_some_iff] at ht
      obtain ⟨ts, hts, rfl⟩ := ht
      have hl := (slotsTree_get hts).1
      obtain ⟨hs, hx'⟩ := slots_insert hb hx hm hch hlen hcT hts htc' hag
      refine ⟨max f f' + 1, .ext k0.nibbles (.branch (ts.set x.val tc')), ?_, ?_, ?_⟩
      · unfold subtreeAt; rw [hn2]; simp [hB', branchTree, hs]
      · simpa [shortKeyOf, Upd] using abstract.upd_ext (abstract.upd_branch hl hx' hu) k0.nibbles
      · intro hc'; exact ((Patch.on_visible (fun _ h => by cases h; rfl) hc' hu).set hx').ext _

theorem seekOK_nochild {a a3 : Arena} (hok : SeekOK a) {ei j z : arena.node_arena.Index} {nod : Node}
    {B B3 : BranchData} {ls : State} {lv : alloc.vec.Vec U8} {lk : nybbles.nibbles.Nibbles}
    (hview : nodesView a3 = Function.update (Function.update (Function.update (nodesView a) z.val
      (some (.Leaf ls lv lk))) ei.val (some (withState nod .Dirty))) j.val (some (.Branch B3)))
    (hzn : nodesView a z.val = none) (hn : nodesView a ei.val = some nod)
    (hkind : (∃ b, nod = .Branch b) ∨ (∃ k c s, nod = .Extension k c s))
    (hB : nodesView a j.val = some (.Branch B))
    (hlen : (childrenOf B3).length = popcount16 (maskOf B3))
    (hch : ∀ c ∈ childrenOf B3, c ∈ childrenOf B ∨ c = z) : SeekOK a3 := by
  have hze : z.val ≠ ei.val := by intro h; rw [h, hn] at hzn; cases hzn
  have hzj : z.val ≠ j.val := by intro h; rw [h, hB] at hzn; cases hzn
  have hocc : ∀ w m, nodesView a w = some m → ∃ m', nodesView a3 w = some m' := by
    intro w m hw
    rw [hview]
    by_cases h1 : w = j.val
    · subst h1; simp
    · rw [Function.update_of_ne h1]
      by_cases h2 : w = ei.val
      · subst h2; simp
      · rw [Function.update_of_ne h2, Function.update_of_ne (show w ≠ z.val by intro h; rw [h, hzn] at hw; cases hw)]
        exact ⟨m, hw⟩
  have hbr : ∀ w B0, nodesView a w = some (.Branch B0) → ∃ B1, nodesView a3 w = some (.Branch B1) := by
    intro w B0 hw
    rw [hview]
    by_cases h1 : w = j.val
    · subst h1; simp
    · rw [Function.update_of_ne h1]
      by_cases h2 : w = ei.val
      · subst h2; rw [hn] at hw; cases hw; simp [withState]
      · rw [Function.update_of_ne h2, Function.update_of_ne (show w ≠ z.val by intro h; rw [h, hzn] at hw; cases hw)]
        exact ⟨B0, hw⟩
  intro i n hi
  rw [hview] at hi
  by_cases h1 : i = j.val
  · subst h1; simp only [Function.update_self, Option.some.injEq] at hi; subst hi
    refine ⟨by simp, by simp, by simp, fun B' hB' => ?_⟩
    cases hB'
    refine ⟨hlen, fun c hc hcT => ?_⟩
    rcases hch c hc with hc | rfl
    · obtain ⟨m, hm⟩ := ((hok _ _ hB).2.2.2 B rfl).2 c hc hcT
      exact hocc _ _ hm
    · rw [hview, Function.update_of_ne hzj, Function.update_of_ne hze]; simp
  rw [Function.update_of_ne h1] at hi
  by_cases h2 : i = ei.val
  · subst h2; simp only [Function.update_self, Option.some.injEq] at hi; subst hi
    have hb := hok _ _ hn
    rcases hkind with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩
    · refine ⟨by simp [withState], by simp [withState], by simp [withState], fun B' hB' => ?_⟩
      simp only [withState, arena.nodes.ArenaSparseNode.Branch.injEq] at hB'; subst hB'
      obtain ⟨hl, hc⟩ := hb.2.2.2 b rfl
      refine ⟨hl, fun c hc' hcT => ?_⟩
      obtain ⟨m, hm⟩ := hc c hc' hcT
      exact hocc _ _ hm
    · refine ⟨by simp [withState], by simp [withState], fun k' c' s' he => ?_, by simp [withState]⟩
      simp only [withState, arena.nodes.ArenaSparseNode.Extension.injEq] at he
      obtain ⟨rfl, rfl, -⟩ := he
      obtain ⟨hk, hrev⟩ := hb.2.2.1 _ _ s rfl
      refine ⟨hk, fun j' hj' => ?_⟩
      obtain ⟨B0, hB0⟩ := hrev j' hj'
      exact hbr _ _ hB0
  rw [Function.update_of_ne h2] at hi
  by_cases h3 : i = z.val
  · subst h3; simp only [Function.update_self, Option.some.injEq] at hi; subst hi
    exact ⟨by simp, by simp, by simp, by simp⟩
  rw [Function.update_of_ne h3] at hi
  obtain ⟨g1, g2, g3, g4⟩ := hok i n hi
  refine ⟨g1, g2, fun k c s he => ⟨(g3 k c s he).1, fun j' hj' => ?_⟩, fun B' hB' => ⟨(g4 B' hB').1, fun c hc hcT => ?_⟩⟩
  · obtain ⟨B0, hB0⟩ := (g3 k c s he).2 j' hj'
    exact hbr _ _ hB0
  · obtain ⟨m, hm⟩ := (g4 B' hB').2 c hc hcT
    exact hocc _ _ hm

theorem agree_children {a a3 : Arena} (hok : SeekOK a) {ei j z : arena.node_arena.Index} {nod : Node}
    {B : BranchData} (hn : nodesView a ei.val = some nod) (hj : branchIdxOf nod ei = some j)
    (hB : nodesView a j.val = some (.Branch B)) {g : Nat} {tj : ATrie} (htj : subtreeAt g a j = some tj)
    (hzn : nodesView a z.val = none)
    (hother : ∀ w, w ≠ j.val → w ≠ ei.val → w ≠ z.val → nodesView a3 w = nodesView a w) :
    ∀ c2 ∈ childrenOf B, c2.val < TAG → AgreeFrom a a3 c2.val := by
  intro c2 hc2 hc2T w hw
  have hc2c : ChildOf a j.val c2.val := Or.inr ⟨B, c2, hB, hc2, hc2T, rfl⟩
  by_cases h1 : w = j.val
  · subst h1; exact absurd (Relation.TransGen.head' hc2c hw) (no_cycle hok g htj)
  by_cases h2 : w = ei.val
  · subst h2
    rcases branchIdx_step hn hj with h | h
    · exact absurd h h1
    · exact absurd (Relation.TransGen.head' hc2c (hw.tail h)) (no_cycle hok g htj)
  by_cases h3 : w = z.val
  · subst h3
    obtain ⟨f2, ci, t2, hci, ht2, -⟩ := child_pot hok hc2c rfl htj
    have hci' : ci = c2 := UScalar.eq_of_val_eq hci
    subst hci'
    obtain ⟨n, hn2⟩ := reach_occ hok ht2 hw
    rw [hn2] at hzn; cases hzn
  exact hother w h1 h2 h3

theorem upsert_nochild_root (a : Arena) (hwf : Wf a) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor) (fp : nybbles.nibbles.Nibbles)
    (hinv : SInv a root base fp.nibbles c.stack.val) (hpath : c.path = fp) (e : Entry)
    (hl : c.stack.val.getLast? = some e) (nib : U8) (hout : SeekOut a fp.nibbles (.NoChild nib) e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    (hcap : a.free.val ≠ [] ∨ a.nodes.val.length < TAG) (hroot' : ∀ p, ¬ ChildOf a p root.val)
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value (.NoChild nib) ⦃ r =>
      r.2.2.2 = root ∧ Wf r.2.1 ∧ SeekOK r.2.1 ∧ UniqParent r.2.1 ∧ ChildNodup r.2.1 ∧ (∀ p, ¬ ChildOf r.2.1 p r.2.2.2.val) ∧
        (SInv r.2.1 root base fp.nibbles r.2.2.1.stack.val ∧ r.2.2.1.path = fp) ∧
        r.2.1.nodes.val.length ≤ a.nodes.val.length + 1 ∧
        (∀ w s, nodesView r.2.1 w = some (.EmptyRoot s) → ∃ s', nodesView a w = some (.EmptyRoot s')) ∧
        (CacheInv a c.stack.val → value.val.length < 2 ^ 30 → CacheInv r.2.1 r.2.2.1.stack.val) ∧
        ∃ g t', subtreeAt g r.2.1 root = some t' ∧ Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧
        Put t t' (fp.nibbles.drop base) (model.toBytes value.val) ⦄ := by
  obtain ⟨nod, j, B, x, hn, hj, hB, hpre, hx, rfl, htb⟩ := hout
  have hlt : e.path_len.val + (shortKeyOf nod).length < fp.nibbles.length := (List.getElem?_eq_some_iff.mp hx).1
  have h64 := fp.length_le
  unfold arena.ArenaParallelSparseTrie.upsert_leaf
  simp only [cursor_head_spec c e hl, core.option.Option.expect, Result.ofOption, bind_ok,
    arena.cursor.ArenaCursor.head_logical_branch_path_len, head_entry_spec c e hl, lift, u8_cast_usize_val,
    index_spec a e.index nod hn, extension_key_len_spec]
  have hK : ((Usize.wrapping_add (UScalar.cast UScalarTy.Usize e.path_len)
      (⟨BitVec.ofNat _ (shortKeyOf nod).length⟩ : Usize)).wrapping_add 1#usize).val =
      e.path_len.val + (shortKeyOf nod).length + 1 := by
    have hs : (⟨BitVec.ofNat _ (shortKeyOf nod).length⟩ : Usize).val = (shortKeyOf nod).length :=
      usize_ofNat_val _ (by omega)
    have hpl := e.path_len.hBounds
    simp only [Usize.wrapping_add_val_eq, u8_cast_usize_val, hs]
    have hsz : 2 ^ 32 ≤ 2 ^ UScalarTy.Usize.numBits := by
      rcases System.Platform.numBits_eq with h' | h' <;> simp [UScalarTy.numBits, h']
    have hplv : e.path_len.val < 256 := by scalar_tac
    have hsz' : 2 ^ 32 ≤ UScalar.size UScalarTy.Usize := by rw [UScalar.size_def]; exact hsz
    rw [Nat.mod_eq_of_lt (show e.path_len.val + (shortKeyOf nod).length < UScalar.size UScalarTy.Usize by omega)]
    have h1 : (1#usize : Usize).val = 1 := by simp
    rw [h1, Nat.mod_eq_of_lt (by omega)]
  rw [slice_from_spec fp _ _ hK (by omega), bind_ok]
  apply spec_bind (alloc.slice.Slice.to_vec_spec _ value (fun x _ => rfl))
  intro v2 hv2
  obtain ⟨z, a1, hins, hwf1, hzT, hzfree, hview1, hbl1⟩ := insert_spec a (.Leaf .Dirty v2
    ⟨fp.nibbles.drop (e.path_len.val + (shortKeyOf nod).length + 1), by simp; omega⟩) hwf rfl hcap
  have hkind := branchIdxOf_kind hj
  have hze : z.val ≠ e.index.val := by intro h; rw [← h, hzfree] at hn; cases hn
  have hzj : z.val ≠ j.val := by intro h; rw [← h, hzfree] at hB; cases hB
  have hn1 : nodesView a1 e.index.val = some nod := by rw [hview1, Function.update_of_ne (Ne.symm hze)]; exact hn
  obtain ⟨st, back2, hsm, hback2⟩ := node_state_mut_spec a1 e.index nod hn1 hkind
  obtain ⟨hwf2, hview2, hss2⟩ := hback2 .Dirty hwf1
  have hj2 : branchIdxOf (withState nod .Dirty) e.index = some j := by
    rcases hkind with ⟨b, rfl⟩ | ⟨k, ch, s0, rfl⟩
    · simpa [withState, branchIdxOf] using hj
    · cases ch <;> simpa [withState, branchIdxOf] using hj
  obtain ⟨B2, hB2, hmB2, hcB2⟩ : ∃ B2, nodesView (back2 .Dirty) j.val = some (.Branch B2) ∧
      maskOf B2 = maskOf B ∧ childrenOf B2 = childrenOf B := by
    rw [hview2]
    by_cases hje : j.val = e.index.val
    · rw [hje, Function.update_self]
      rcases hkind with ⟨b, rfl⟩ | ⟨k, ch, s0, rfl⟩
      · rw [hje, hn] at hB; cases hB
        exact ⟨_, rfl, rfl, rfl⟩
      · rw [hje, hn] at hB; cases hB
    · rw [Function.update_of_ne hje, hview1, Function.update_of_ne (Ne.symm hzj)]
      exact ⟨B, hB, rfl, rfl⟩
  have hn2 : nodesView (back2 .Dirty) e.index.val = some (withState nod .Dirty) := by
    rw [hview2, Function.update_self]
  obtain ⟨back3, hbdm, hback3⟩ := branch_data_mut_spec2 _ e.index j _ B2 hn2 hj2 hB2
  have hlen : (childrenOf B2).length = popcount16 (maskOf B2) := by
    rw [hmB2, hcB2]; exact ((hok _ _ hB).2.2.2 B rfl).1
  have htb2 : (maskOf B2).testBit x.val = false := by rw [hmB2]; exact htb
  obtain ⟨B3, hsc, hm3, hc3, hdirty3, -⟩ := set_child_spec B2 x htb2 hlen z
  obtain ⟨hwf3, hview3, hbl3⟩ := hback3 B3 hwf2
  rw [hins, bind_ok]
  show spec (do
    let (_, node_state_mut_back) ← arena.node_state_mut a1 e.index
    let (branch, branch_data_mut_back) ←
      arena.branch_data_mut (node_state_mut_back arena.nodes.ArenaSparseNodeState.Dirty) e.index
    let bc ← arena.node_arena.BranchChild.revealed z
    let branch1 ← arena.nodes.ArenaSparseNodeBranch.set_child branch (model.nibbleU8 x) bc
    let (_, cursor1, arena4) ← arena.cursor.ArenaCursor.seek c (branch_data_mut_back branch1) fp
    ok (((arena.UpsertLeafResult.NewChild,
      ({ num_leaves_delta := 1#i64, num_dirty_leaves_delta := 1#i64 } : arena.SubtrieCounterDeltas)), arena4, cursor1, root) :
      (arena.UpsertLeafResult × arena.SubtrieCounterDeltas) × arena.node_arena.NodeArena × arena.cursor.ArenaCursor ×
        arena.node_arena.Index)) _
  rw [hsm, bind_ok]
  show spec (do
    let (branch, branch_data_mut_back) ← arena.branch_data_mut (back2 arena.nodes.ArenaSparseNodeState.Dirty) e.index
    let bc ← arena.node_arena.BranchChild.revealed z
    let branch1 ← arena.nodes.ArenaSparseNodeBranch.set_child branch (model.nibbleU8 x) bc
    let (_, cursor1, arena4) ← arena.cursor.ArenaCursor.seek c (branch_data_mut_back branch1) fp
    ok (((arena.UpsertLeafResult.NewChild,
      ({ num_leaves_delta := 1#i64, num_dirty_leaves_delta := 1#i64 } : arena.SubtrieCounterDeltas)), arena4, cursor1, root) :
      (arena.UpsertLeafResult × arena.SubtrieCounterDeltas) × arena.node_arena.NodeArena × arena.cursor.ArenaCursor ×
        arena.node_arena.Index)) _
  rw [hbdm, bind_ok]
  show spec (do
    let bc ← arena.node_arena.BranchChild.revealed z
    let branch1 ← arena.nodes.ArenaSparseNodeBranch.set_child B2 (model.nibbleU8 x) bc
    let (_, cursor1, arena4) ← arena.cursor.ArenaCursor.seek c (back3 branch1) fp
    ok (((arena.UpsertLeafResult.NewChild,
      ({ num_leaves_delta := 1#i64, num_dirty_leaves_delta := 1#i64 } : arena.SubtrieCounterDeltas)), arena4, cursor1, root) :
      (arena.UpsertLeafResult × arena.SubtrieCounterDeltas) × arena.node_arena.NodeArena × arena.cursor.ArenaCursor ×
        arena.node_arena.Index)) _
  rw [revealed_spec z hzT, bind_ok, hsc, bind_ok]
  have hej : e.index.val = j.val ∨ ChildOf a e.index.val j.val := branchIdx_step hn hj
  have hview : nodesView (back3 B3) = Function.update (Function.update (Function.update (nodesView a) z.val
      (some (.Leaf .Dirty v2 ⟨fp.nibbles.drop (e.path_len.val + (shortKeyOf nod).length + 1), by simp; omega⟩)))
      e.index.val (some (withState nod .Dirty))) j.val (some (.Branch B3)) := by
    rw [hview3, hview2, hview1]
  have hbA : blindedView (back3 B3) = blindedView a := by rw [hbl3, hss2.blindedView_eq, hbl1]
  have hb : BlindedLe a (back3 B3) := fun s r h => by rw [hbA]; exact h
  have hlenB := ((hok _ _ hB).2.2.2 B rfl).1
  have hrk : rank (maskOf B) x.val ≤ (childrenOf B).length := by
    rw [hlenB, ← setBits_length]; exact rank_le_rank (by omega)
  rw [hmB2] at hm3
  rw [hcB2, hmB2] at hc3
  have hlen3 : (childrenOf B3).length = popcount16 (maskOf B3) := by
    rw [hm3, hc3, List.length_insertIdx_of_le_length hrk, hlenB, popcount16_or_pow x.isLt htb]
  have hch3 : ∀ c ∈ childrenOf B3, c ∈ childrenOf B ∨ c = z := by
    intro c hc; rw [hc3, List.mem_insertIdx hrk] at hc; tauto
  have hok3 := seekOK_nochild hok hview hzfree hn hkind hB hlen3 hch3
  have hother : ∀ w, w ≠ j.val → w ≠ e.index.val → w ≠ z.val → nodesView (back3 B3) w = nodesView a w := by
    intro w h1 h2 h3; rw [hview, Function.update_of_ne h1, Function.update_of_ne h2, Function.update_of_ne h3]
  have hchg : ∀ w, nodesView (back3 B3) w ≠ nodesView a w → Reach a e.index.val w ∨ nodesView a w = none := by
    intro w hw
    by_cases h1 : w = j.val
    · subst h1; rcases hej with h | h
      · rw [h]; exact Or.inl .refl
      · exact Or.inl (.single h)
    by_cases h2 : w = e.index.val
    · subst h2; exact Or.inl .refl
    by_cases h3 : w = z.val
    · subst h3; exact Or.inr hzfree
    exact absurd (hother w h1 h2 h3) hw
  have hocc3 : ∀ w m, nodesView a w = some m → ∃ m', nodesView (back3 B3) w = some m' := by
    intro w m hw
    by_cases h1 : w = j.val
    · subst h1; rw [hview]; simp
    by_cases h2 : w = e.index.val
    · subst h2; rw [hview, Function.update_of_ne h1]; simp
    by_cases h3 : w = z.val
    · subst h3; rw [hzfree] at hw; cases hw
    exact ⟨m, by rw [hother w h1 h2 h3]; exact hw⟩
  have hhead : ∀ fe te, subtreeAt fe a e.index = some te → ∃ g te', subtreeAt g (back3 B3) e.index = some te' ∧
      Upd te te' (fp.nibbles.drop e.path_len.val) (model.toBytes value.val) ∧ Put te te' (fp.nibbles.drop e.path_len.val) (model.toBytes value.val) := by
    intro fe te hsub
    obtain ⟨F, rfl⟩ := subtreeAt_pos hsub
    obtain ⟨g, tj, htj⟩ := branchIdx_denotes hsub hn hj hB
    have hag := agree_children hok hn hj hB htj hzfree hother
    have hleaf : subtreeAt 1 (back3 B3) z = some (.leaf (fp.nibbles.drop (e.path_len.val + (shortKeyOf nod).length + 1))
        (model.toBytes value.val)) := by
      unfold subtreeAt; rw [hview, Function.update_of_ne hzj, Function.update_of_ne hze]; simp [hv2]; rfl
    have hB3' : nodesView (back3 B3) j.val = some (.Branch B3) := by rw [hview]; simp
    have hn' : ∀ k ch s, nod = .Extension k ch s → ∃ s', nodesView (back3 B3) e.index.val = some (.Extension k ch s') := by
      intro k ch s hks
      have hne : e.index.val ≠ j.val := by intro h; rw [h, hB, hks] at hn; cases hn
      exact ⟨.Dirty, by rw [hview, Function.update_of_ne hne]; simp [hks, withState]⟩
    obtain ⟨g', t', h1, h2, h3⟩ := node_insert hb hn hn' hj hB hB3' htb hm3 hc3 hlenB hzT hsub hleaf hag
      (abstract.upd_empty _ _)
    rw [drop_split hpre hx]
    refine ⟨g', t', h1, h2, h3 (.leaf ?_)⟩
    · intro h; apply hv
      simpa [ByteArray.size, model.toBytes] using h
  have hroot : (∃ g t', subtreeAt g (back3 B3) root = some t' ∧ Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧
      Put t t' (fp.nibbles.drop base) (model.toBytes value.val)) ∧ SChain (back3 B3) fp.nibbles c.stack.val := by
    obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
    obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
    cases es with
    | nil =>
      simp at hes; rw [hes] at h0; simp at h0; obtain ⟨rfl, -⟩ := h0
      rw [← h0i] at ht
      obtain ⟨g, te', h1, h2, h3⟩ := hhead f t ht
      refine ⟨⟨g, te', h0i ▸ h1, h0p ▸ h2, h0p ▸ h3⟩, ?_⟩
      rw [hes]; trivial
    | cons r l =>
      rw [hes] at h0; simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
      have hc : SChain a fp.nibbles (r :: l ++ [e]) := hes ▸ hinv.chain
      rw [← h0i] at ht
      have hka := keptAlong_of_below (a' := back3 B3) hok hU hnd hchg l r hc f t ht
      have hne : ∀ y ∈ l ++ [e], ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st) := by
        intro y hy; apply hnoE; rw [hes]; simpa using hy
      obtain ⟨g, tr', h1, h2, h3⟩ := lift_chain hb hok hnd hhead l r hc hka hne f t ht
      refine ⟨⟨g, tr', h0i ▸ h1, h0p ▸ h2, h0p ▸ h3⟩, ?_⟩
      rw [hes]; exact SChain.kept _ hc hka
  have hinv3 : SInv (back3 B3) root base c.path.nibbles c.stack.val := by
    rw [hpath]
    exact ⟨hroot.2, hinv.bottom, hinv.base_le, fun y hy => by
      obtain ⟨m, hm⟩ := hinv.occ y hy; exact hocc3 _ _ hm⟩
  have hbase : base ≤ model.commonPrefix c.path.nibbles fp.nibbles := by
    rw [hpath, commonPrefix_self]; exact hinv.base_le
  apply spec_bind (seek_spec _ hwf3 hok3 root base c fp hinv3 hbase)
  rintro ⟨res, c', a4⟩ ⟨hwf4, hok4, hss4, hinv4, hpath4, moves, -⟩
  show spec (ok _) _
  rw [spec_ok]
  obtain ⟨g, t', h1, h2, h3⟩ := hroot.1
  obtain ⟨hU3, hnd3, hcz⟩ := inv_nochild hok hU hnd hview hzfree hzT hn hj hB hrk hc3
  have hrz : root.val ≠ z.val := by
    intro h; apply subtreeAt_ne_none ht; rw [h]; exact hzfree
  refine ⟨rfl, hwf4, hok4, hss4.uniqParent hU3, hss4.childNodup hnd3, fun p hp => ?_, ⟨hinv4, hpath4⟩, ?_, fun w s hw => ?_, ?_, g, t', ?_, h2, h3⟩
  · rcases hcz p _ (hss4.childOf hp) with h | h
    · exact hroot' p h
    · exact hrz h
  · have hl3 := branch_data_mut_len _ e.index j _ B2 hn2 hj2 hB2 back3 hbdm B3
    have hl1 := insert_len a hwf _ z a1 hins
    rw [hss4.length, hl3, hss2.length]; omega
  · obtain ⟨s', hw'⟩ := hss4.empty hw
    rw [hview] at hw'
    have hns : ∀ s, withState nod .Dirty ≠ .EmptyRoot s := by
      intro s h; rcases hkind with ⟨b, rfl⟩ | ⟨k, ch, s0, rfl⟩ <;> simp [withState] at h
    exact ⟨s', empty_of_update (fun _ h => by cases h) (empty_of_update hns
      (empty_of_update (fun _ h => by cases h) hw'))⟩
  · intro hI hvlen
    refine (moves.cache hU3 ?_).2
    have hv2len : v2.val.length < 2 ^ 30 := by rw [hv2] at hvlen; exact hvlen
    have hEdit : Edit a e.index.val (nodesView (back3 B3))
        (fun w => w = j.val ∨ w = z.val ∨ w = e.index.val) := by
      rw [hview, Function.update_comm hze]
      refine (((Edit.start (.mark hj)).write (fun p hp => absurd hzfree (child_occ hok hp))
        (.leaf hv2len _)).write ?_ (.branch hdirty3))
      intro p hp
      rcases hej with heq | hchild
      · exact .inl heq.symm
      · exact .inr (.inr (hU _ _ _ hp hchild))
    exact hEdit.in_place hI hinv.chain hl (by obtain ⟨_, hh⟩ := hocc3 _ _ hn; rw [hh]; simp) hbA
  rw [hss4.subtreeAt_eq]; exact h1

end reth_trie_sparse.spec
