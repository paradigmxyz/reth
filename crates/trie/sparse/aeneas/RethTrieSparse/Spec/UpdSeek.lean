import RethTrieSparse.Spec.UpdArena
import RethTrieSparse.Spec.WalkBody

/-! # Leaf updates on the arena: the cursor's seek

* count_below_spec, branch_child_idx_new_spec: a nibble's dense position among a branch's children.
* cursor_pop_spec: popping an entry; a dirty child marks its parent (and the parent's branch) dirty.
* SLink, SChain: each stack entry is the child, on the way to the sought path, of the one below. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

/-! ## Dense positions -/

theorem shl_one_val (s : U32) (hs : s.val < 16) : (Std.U16.wrapping_shl 1#u16 s).val = 2 ^ s.val := by
  have hp : 2 ^ s.val < 2 ^ 16 := Nat.pow_lt_pow_right (by omega) hs
  simp only [UScalar.val, Std.U16.wrapping_shl, UScalar.wrapping_shl]
  simp [UScalarTy.numBits, Nat.mod_eq_of_lt hs, Nat.shiftLeft_eq]
  simpa using hp

theorem rank_le (m n : Nat) : rank m n ≤ n := by
  unfold rank; exact (List.length_filter_le _ _).trans (by simp)

theorem popcount16_and_low (m n : Nat) (hn : n ≤ 16) : popcount16 (m &&& (2 ^ n - 1)) = rank m n := by
  unfold popcount16 rank
  have : (List.range 16).filter (m &&& (2 ^ n - 1)).testBit = (List.range n).filter m.testBit := by
    have h16 : List.range 16 = List.range n ++ (List.range' n (16 - n)) := by
      rw [List.range_eq_range', List.range_eq_range']
      rw [show 16 = n + (16 - n) by omega, ← List.range'_append_1]; simp
    rw [h16, List.filter_append]
    have h1 : (List.range' n (16 - n)).filter (m &&& (2 ^ n - 1)).testBit = [] := by
      rw [List.filter_eq_nil_iff]; intro x hx; simp
      simp [List.mem_range'] at hx; omega
    rw [h1, List.append_nil]
    apply List.filter_congr; intro x hx; simp
    simp [List.mem_range] at hx; omega
  rw [this]

/-- The low mask below a nibble, as count_below computes it. -/
abbrev lowMask (nib : U8) : U16 :=
  Std.U16.wrapping_sub (Std.U16.wrapping_shl 1#u16 (UScalar.cast .U32 nib)) 1#u16

theorem lowMask_val (nib : U8) (h : nib.val < 16) : (lowMask nib).val = 2 ^ nib.val - 1 := by
  have hc : (UScalar.cast .U32 nib).val = nib.val := by
    rw [UScalar.cast_val_eq]; apply Nat.mod_eq_of_lt; simp [UScalarTy.numBits]; omega
  have hs := shl_one_val (UScalar.cast .U32 nib) (by rw [hc]; exact h)
  rw [hc] at hs
  have hpos : 1 ≤ 2 ^ nib.val := Nat.one_le_two_pow
  have hp : 2 ^ nib.val < 2 ^ 16 := Nat.pow_lt_pow_right (by omega) h
  rw [lowMask, Std.U16.wrapping_sub_val_eq, hs]
  have hlt : 2 ^ nib.val < UScalar.size UScalarTy.U16 := by
    rw [UScalar.size_def]; simpa [UScalarTy.numBits] using hp
  have h1 : (1#u16 : U16).val = 1 := rfl
  rw [h1]
  generalize UScalar.size UScalarTy.U16 = S at *
  rw [show 2 ^ nib.val + (S - 1) = (2 ^ nib.val - 1) + S by omega,
    Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]

theorem count_below_spec (m : alloy_trie.mask.TrieMask) (nib : U8) (h : nib.val < 16) :
    ∃ r, arena.branch_child_idx.BranchChildIdx.count_below m nib = ok r ∧
      r.val = rank m.bits.val nib.val := by
  have hr := rank_le m.bits.val nib.val
  refine ⟨UScalar.cast .U8 (⟨BitVec.ofNat 32 (popcount16 (m.bits &&& lowMask nib).val)⟩ : U32), ?_, ?_⟩
  · unfold arena.branch_child_idx.BranchChildIdx.count_below
    simp only [alloy_trie.mask.TrieMask.get, lift, bind_ok, core.num.U16.count_ones]
  · have hand : (m.bits &&& lowMask nib).val = m.bits.val &&& (2 ^ nib.val - 1) := by
      rw [← lowMask_val nib h]; simp
    rw [hand, popcount16_and_low _ _ (by omega)]
    rw [UScalar.cast_val_eq]
    simp only [UScalar.val]
    simp
    omega

theorem branch_child_idx_new_spec (m : alloy_trie.mask.TrieMask) (nib : U8) (h : nib.val < 16) :
    ∃ r : arena.branch_child_idx.BranchChildIdx, r.val = rank m.bits.val nib.val ∧
      arena.branch_child_idx.BranchChildIdx.new m nib =
        ok (if m.bits.val.testBit nib.val then some r else none) := by
  obtain ⟨r, hr, hv⟩ := count_below_spec m nib h
  refine ⟨r, hv, ?_⟩
  unfold arena.branch_child_idx.BranchChildIdx.new arena.branch_child_idx.BranchChildIdx.new_unchecked
  by_cases hb : m.bits.val.testBit nib.val <;>
    simp [alloy_trie.mask.TrieMask.is_bit_set, h, hb, hr]

/-! ## Popping an entry -/

def isDirtyB (n : Node) : Bool := stateOf n matches some .Dirty

theorem is_dirty_spec (n : Node) (hn : ∀ s, n ≠ .Subtrie s) :
    arena.nodes.ArenaSparseNode.is_dirty n = ok (isDirtyB n) := by
  unfold arena.nodes.ArenaSparseNode.is_dirty
  cases n with
  | Subtrie s => exact absurd rfl (hn s)
  | EmptyRoot s => cases s <;> simp [arena.nodes.ArenaSparseNode.state_ref, isDirtyB, stateOf]
  | Branch b => cases h : b.state <;> simp [arena.nodes.ArenaSparseNode.state_ref, isDirtyB, stateOf, h]
  | Extension k c s => cases s <;> simp [arena.nodes.ArenaSparseNode.state_ref, isDirtyB, stateOf]
  | Leaf s v k => cases s <;> simp [arena.nodes.ArenaSparseNode.state_ref, isDirtyB, stateOf]
  | _ => simp [arena.nodes.ArenaSparseNode.state_ref, isDirtyB, stateOf]

theorem state_mut_spec (n : Node) (hk : (∃ b, n = .Branch b) ∨ (∃ k c s, n = .Extension k c s)) :
    ∃ st, arena.nodes.ArenaSparseNode.state_mut n = ok (st, withState n) := by
  rcases hk with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩
  · exact ⟨b.state, by simp [arena.nodes.ArenaSparseNode.state_mut]; funext s; rfl⟩
  · exact ⟨s, by simp [arena.nodes.ArenaSparseNode.state_mut]; funext s; rfl⟩

theorem branchIdxOf_kind {n : Node} {i j : arena.node_arena.Index} (h : branchIdxOf n i = some j) :
    (∃ b, n = .Branch b) ∨ (∃ k c s, n = .Extension k c s) := by
  cases n with
  | Branch b => exact Or.inl ⟨b, rfl⟩
  | Extension k c s => exact Or.inr ⟨k, c, s, rfl⟩
  | _ => simp [branchIdxOf] at h

/-- The arena after popping entry e from below parent p: if e's node is dirty, p and p's branch
are marked dirty. -/
def popMark (a : Arena) (pi : Nat) (pn : Node) (j : Nat) (B : BranchData) : Nat → Option Node :=
  Function.update (Function.update (nodesView a) pi (some (withState pn .Dirty))) j
    (some (withState (.Branch B) .Dirty))

theorem cursor_pop_spec (c : Cursor) (a : Arena) (hwf : Wf a) (es : List Entry) (e : Entry) (n : Node)
    (hs : c.stack.val = es ++ [e]) (hn : nodesView a e.index.val = some n) (hns : ∀ s, n ≠ .Subtrie s)
    (hpar : ∀ p, es.getLast? = some p → ∃ pn j B, nodesView a p.index.val = some pn ∧
      branchIdxOf pn p.index = some j ∧ nodesView a j.val = some (.Branch B)) :
    ∃ c' a', arena.cursor.ArenaCursor.pop c a = ok (e, c', a') ∧ c'.stack.val = es ∧ c'.path = c.path ∧
      c'.needs_pop = false ∧ Wf a' ∧ SameShape a a' ∧
      ((isDirtyB n = false ∨ es = []) → a' = a) ∧
      (∀ p, es.getLast? = some p → isDirtyB n = true → ∃ pn j B, nodesView a p.index.val = some pn ∧
        branchIdxOf pn p.index = some j ∧ nodesView a j.val = some (.Branch B) ∧
        nodesView a' = popMark a p.index.val pn j.val B) := by
  obtain ⟨v', hp, hv'⟩ := vec_pop_concat c.stack es e hs
  have hidx := index_spec a e.index n hn
  have hdirty := is_dirty_spec n hns
  unfold arena.cursor.ArenaCursor.pop
  cases hl : es.getLast? with
  | none =>
    have hes : es = [] := List.getLast?_eq_none_iff.mp hl
    refine ⟨{ c with stack := v', needs_pop := false }, a, ?_, hv', rfl, rfl, hwf, SameShape.refl a,
      fun _ => rfl, fun p hp' => by simp at hp'⟩
    simp [hp, core.option.Option.expect, Result.ofOption, alloc.vec.Vec.deref, core.slice.Slice.last, hv', hl]
  | some p =>
    obtain ⟨pn, j, B, hpn, hj, hB⟩ := hpar p hl
    have hes : es ≠ [] := by intro h; simp [h] at hl
    cases hd : isDirtyB n with
    | false =>
      refine ⟨{ c with stack := v', needs_pop := false }, a, ?_, hv', rfl, rfl, hwf, SameShape.refl a,
        fun _ => rfl, fun p' _ h => by simp at h⟩
      simp [hp, core.option.Option.expect, Result.ofOption, alloc.vec.Vec.deref, core.slice.Slice.last, hv', hl,
        hidx, hdirty, hd]
    | true =>
      have hbi := branch_idx_spec a p.index pn hpn
      rw [hj] at hbi
      have hkind := branchIdxOf_kind hj
      have hnf : isFree (withState pn .Dirty) = false := by
        rcases hkind with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩ <;> rfl
      obtain ⟨back1, hb1, hb1p⟩ := index_mut_spec a p.index pn hpn
      obtain ⟨st, hst⟩ := state_mut_spec pn hkind
      obtain ⟨hwf1, hv1, -⟩ := hb1p (withState pn .Dirty) hnf hwf
      have hs1 : SameShape a (back1 (withState pn .Dirty)) := index_mut_sameShape a p.index hpn hb1 _ (by
        rcases hkind with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩ <;> rfl)
      by_cases hjp : j = p.index
      · subst hjp
        rw [hpn] at hB; cases hB
        refine ⟨{ c with stack := v', needs_pop := false }, back1 (withState (.Branch B) .Dirty), ?_, hv', rfl, rfl,
          hwf1, hs1, fun h => by simp at h; exact absurd h hes, fun p' hp' _ => ?_⟩
        · simp [hp, core.option.Option.expect, Result.ofOption, alloc.vec.Vec.deref, core.slice.Slice.last, hv', hl,
            hidx, hdirty, hd, hbi, hb1, hst, core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default,
            arena.node_arena.Index.Insts.CoreCmpPartialEqIndex.eq]
        · simp only [Option.some.injEq] at hp'; subst hp'
          refine ⟨_, _, B, hpn, hj, hpn, ?_⟩
          rw [hv1, popMark, Function.update_idem]
      · have hjv : j.val ≠ p.index.val := fun h => hjp (UScalar.eq_of_val_eq h)
        have hB1 : nodesView (back1 (withState pn .Dirty)) j.val = some (.Branch B) := by
          rw [hv1, Function.update_of_ne hjv]; exact hB
        obtain ⟨back2, hb2, hb2p⟩ := index_mut_spec _ j (.Branch B) hB1
        obtain ⟨st2, hst2⟩ := state_mut_spec (.Branch B) (Or.inl ⟨B, rfl⟩)
        obtain ⟨hwf2, hv2, -⟩ := hb2p (withState (.Branch B) .Dirty) rfl hwf1
        have hs2 := index_mut_sameShape _ j hB1 hb2 (withState (.Branch B) .Dirty) rfl
        refine ⟨{ c with stack := v', needs_pop := false }, back2 (withState (.Branch B) .Dirty), ?_, hv', rfl, rfl,
          hwf2, hs1.trans hs2, fun h => by simp at h; exact absurd h hes, fun p' hp' _ => ?_⟩
        · simp [hp, core.option.Option.expect, Result.ofOption, alloc.vec.Vec.deref, core.slice.Slice.last, hv', hl,
            hidx, hdirty, hd, hbi, hb1, hst, core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default,
            arena.node_arena.Index.Insts.CoreCmpPartialEqIndex.eq, hb2, hst2]
          exact fun h => absurd h hjv
        · simp only [Option.some.injEq] at hp'; subst hp'
          exact ⟨_, _, B, hpn, hj, hB, by rw [hv2, hv1]; rfl⟩

/-! ## The stack on the way to a path -/

/-- e' is the child of e on the way to P: past e's short key, at the next nibble of P. -/
def SLink (a : Arena) (P : List (Fin 16)) (e e' : Entry) : Prop :=
  ∃ (nod : Node) (j : arena.node_arena.Index) (B : BranchData) (x : Fin 16), nodesView a e.index.val = some nod ∧ branchIdxOf nod e.index = some j ∧
    nodesView a j.val = some (.Branch B) ∧
    (P.drop e.path_len.val).take (shortKeyOf nod).length = shortKeyOf nod ∧
    P[e.path_len.val + (shortKeyOf nod).length]? = some x ∧ (maskOf B).testBit x.val = true ∧
    (childrenOf B)[rank (maskOf B) x.val]? = some e'.index ∧ e'.index.val < TAG ∧
    e'.path_len.val = e.path_len.val + (shortKeyOf nod).length + 1

def SChain (a : Arena) (P : List (Fin 16)) : List Entry → Prop
  | e :: e' :: rest => SLink a P e e' ∧ SChain a P (e' :: rest)
  | _ => True

/-- The arena shapes seek relies on: no subtries, extensions with a nonempty key over a branch,
branches whose children match their mask, revealed children occupied. -/
def SeekOK (a : Arena) : Prop :=
  ∀ i n, nodesView a i = some n → n ≠ .TakenSubtrie ∧ (∀ s, n ≠ .Subtrie s) ∧
    (∀ k c s, n = .Extension k c s → k.nibbles ≠ [] ∧
      ∀ j : arena.node_arena.Index, c = .Revealed j → ∃ B, nodesView a j.val = some (.Branch B)) ∧
    (∀ B, n = .Branch B → (childrenOf B).length = popcount16 (maskOf B) ∧
      ∀ c ∈ childrenOf B, c.val < TAG → ∃ m, nodesView a c.val = some m)

/-- The seek invariant: a chain from root at path length base towards P. -/
structure SInv (a : Arena) (root : arena.node_arena.Index) (base : Nat) (P : List (Fin 16)) (st : List Entry) :
    Prop where
  chain : SChain a P st
  bottom : ∃ e rest, st = e :: rest ∧ e.index = root ∧ e.path_len.val = base
  base_le : base ≤ P.length
  occ : ∀ e ∈ st, ∃ n, nodesView a e.index.val = some n

theorem SLink.pl_le {a : Arena} {P : List (Fin 16)} {e e' : Entry} (h : SLink a P e e') :
    e.path_len.val < e'.path_len.val ∧ e'.path_len.val ≤ P.length := by
  obtain ⟨nod, j, B, x, -, -, -, -, hx, -, -, -, hpl⟩ := h
  have := (List.getElem?_eq_some_iff.mp hx).1
  omega

theorem SChain.tail {a : Arena} {P : List (Fin 16)} {e : Entry} {l : List Entry} (h : SChain a P (e :: l)) :
    SChain a P l := by
  cases l with
  | nil => trivial
  | cons e' l => exact h.2

theorem SChain.pl_le {a : Arena} {P : List (Fin 16)} :
    ∀ {l : List Entry} {e : Entry}, SChain a P (e :: l) → e.path_len.val ≤ P.length →
      (∀ x ∈ e :: l, e.path_len.val ≤ x.path_len.val ∧ x.path_len.val ≤ P.length) ∧
        (e :: l).length ≤ P.length + 1 - e.path_len.val
  | [], e, _, he => ⟨by simp [he], by simp; omega⟩
  | e' :: l, e, h, he => by
    obtain ⟨h1, h2⟩ := h.1.pl_le
    obtain ⟨ih1, ih2⟩ := SChain.pl_le h.2 h2
    refine ⟨fun x hx => ?_, by simp only [List.length_cons] at ih2 ⊢; omega⟩
    rcases List.mem_cons.mp hx with rfl | hx
    · omega
    · have := ih1 x hx; omega

theorem SChain.append {a : Arena} {P : List (Fin 16)} :
    ∀ {l : List Entry} {x y : Entry}, SChain a P (l ++ [x]) → SLink a P x y → SChain a P (l ++ [x, y])
  | [], _, _, _, h => ⟨h, trivial⟩
  | [z], _, _, hc, h => ⟨hc.1, h, trivial⟩
  | z :: w :: l, x, y, hc, h => ⟨hc.1, SChain.append (l := w :: l) hc.2 h⟩

theorem SChain.prefix {a : Arena} {P : List (Fin 16)} :
    ∀ {l l' : List Entry}, SChain a P (l ++ l') → SChain a P l
  | [], _, _ => trivial
  | [_], _, _ => trivial
  | _ :: y :: l, l', h => ⟨h.1, SChain.prefix (l := y :: l) (l' := l') h.2⟩

theorem SInv.len {a : Arena} {root : arena.node_arena.Index} {base : Nat} {P : List (Fin 16)} {st : List Entry}
    (h : SInv a root base P st) : (∀ x ∈ st, base ≤ x.path_len.val ∧ x.path_len.val ≤ P.length) ∧
      st.length ≤ P.length + 1 - base := by
  obtain ⟨e, rest, rfl, -, hb⟩ := h.bottom
  have := SChain.pl_le h.chain (by rw [hb]; exact h.base_le)
  rw [hb] at this; exact this

/-- What seek found at the head entry e, for the path P. -/
def SeekOut (a : Arena) (P : List (Fin 16)) : arena.cursor.SeekResult → Entry → Prop
  | .EmptyRoot, e => ∃ s, nodesView a e.index.val = some (.EmptyRoot s)
  | .RevealedLeaf, e => ∃ s v k, nodesView a e.index.val = some (.Leaf s v k) ∧
      k.nibbles = P.drop e.path_len.val
  | .Diverged, e => ∃ nod, nodesView a e.index.val = some nod ∧
      ((∃ s v k, nod = .Leaf s v k ∧ k.nibbles ≠ P.drop e.path_len.val) ∨
       (∃ k c s, nod = .Extension k c s ∧ (P.drop e.path_len.val).take k.nibbles.length ≠ k.nibbles) ∨
       ((nod matches .Branch _ | .Extension ..) ∧ P.length ≤ e.path_len.val + (shortKeyOf nod).length ∧
        (P.length = e.path_len.val + (shortKeyOf nod).length → branchIdxOf nod e.index ≠ none)))
  | .NoChild nib, e => ∃ (nod : Node) (j : arena.node_arena.Index) (B : BranchData) (x : Fin 16),
      nodesView a e.index.val = some nod ∧ branchIdxOf nod e.index = some j ∧
      nodesView a j.val = some (.Branch B) ∧
      (P.drop e.path_len.val).take (shortKeyOf nod).length = shortKeyOf nod ∧
      P[e.path_len.val + (shortKeyOf nod).length]? = some x ∧ nib = model.nibbleU8 x ∧
      (maskOf B).testBit x.val = false
  | .Blinded, e => ∃ nod, nodesView a e.index.val = some nod ∧
      (P.drop e.path_len.val).take (shortKeyOf nod).length = shortKeyOf nod ∧
      e.path_len.val + (shortKeyOf nod).length ≤ P.length ∧
      ((∃ k r s, nod = .Extension k (.Blinded r) s) ∨
       (∃ (j : arena.node_arena.Index) (B : BranchData) (x : Fin 16) (c : arena.node_arena.BranchChild),
         branchIdxOf nod e.index = some j ∧ nodesView a j.val = some (.Branch B) ∧
         P[e.path_len.val + (shortKeyOf nod).length]? = some x ∧ (maskOf B).testBit x.val = true ∧
         (childrenOf B)[rank (maskOf B) x.val]? = some c ∧ TAG ≤ c.val))
  | .RevealedSubtrie, e => ∃ s, nodesView a e.index.val = some (.Subtrie s)

theorem seek_usize_size_ge : 4294967296 ≤ UScalar.size .Usize := by
  simp only [UScalar.size_def, UScalarTy.numBits]
  rcases System.Platform.numBits_eq with h | h <;> simp [h]

theorem head_entry_spec (c : Cursor) (e : Entry) (h : c.stack.val.getLast? = some e) :
    arena.cursor.ArenaCursor.head_entry c = ok e := by
  simp [arena.cursor.ArenaCursor.head_entry, core.slice.Slice.last, alloc.vec.Vec.deref, h,
    core.option.Option.expect, Result.ofOption]

theorem SInv.last {a : Arena} {root : arena.node_arena.Index} {base : Nat} {P : List (Fin 16)} {st : List Entry}
    (h : SInv a root base P st) : ∃ e, st.getLast? = some e := by
  obtain ⟨e, rest, rfl, -, -⟩ := h.bottom
  exact ⟨_, List.getLast?_eq_getLast (by simp)⟩

theorem seek_body_spec (a : Arena) (hok : SeekOK a) (root : arena.node_arena.Index) (base : Nat)
    (fp : nybbles.nibbles.Nibbles) (c : Cursor) (hinv : SInv a root base fp.nibbles c.stack.val) :
    arena.cursor.ArenaCursor.seek_loop1.body a fp c ⦃ r => match r with
      | .done (res, c') => c' = c ∧ ∃ e, c.stack.val.getLast? = some e ∧ SeekOut a fp.nibbles res e
      | .cont c' => SInv a root base fp.nibbles c'.stack.val ∧ c'.path = c.path ∧ c'.needs_pop = c.needs_pop ∧
          ∃ e e', c.stack.val.getLast? = some e ∧ c'.stack.val = c.stack.val ++ [e'] ∧ SLink a fp.nibbles e e' ⦄ := by
  obtain ⟨hall, hlen⟩ := hinv.len
  obtain ⟨e, hl⟩ := hinv.last
  have hemem : e ∈ c.stack.val := List.mem_of_getLast? hl
  obtain ⟨hbe, hle⟩ := hall e hemem
  obtain ⟨nod, hn⟩ := hinv.occ e hemem
  obtain ⟨hnt, hns, hext, hbr⟩ := hok _ _ hn
  obtain ⟨sk, hsk, hskk⟩ := short_key_spec nod
  have hpl : (UScalar.cast .Usize e.path_len).val = e.path_len.val := u8_cast_usize_val _
  have hskl : sk.nibbles.length ≤ 64 := sk.length_le
  have hfl : fp.nibbles.length ≤ 64 := fp.length_le
  have hS := seek_usize_size_ge
  have hFv : (⟨BitVec.ofNat _ fp.nibbles.length⟩ : Usize).val = fp.nibbles.length := usize_ofNat_val _ (by omega)
  have hKv : (⟨BitVec.ofNat _ sk.nibbles.length⟩ : Usize).val = sk.nibbles.length := usize_ofNat_val _ (by omega)
  have hLv : (Usize.wrapping_add (UScalar.cast .Usize e.path_len) ⟨BitVec.ofNat _ sk.nibbles.length⟩).val =
      e.path_len.val + sk.nibbles.length := by
    rw [Usize.wrapping_add_val_eq, hpl, hKv]; apply Nat.mod_eq_of_lt
    have : e.path_len.val < 256 := e.path_len.hBounds
    omega
  unfold arena.cursor.ArenaCursor.seek_loop1.body
  simp only [head_entry_spec c e hl, bind_ok, lift, index_spec a e.index nod hn, hskk]
  simp only [nybbles.nibbles.Nibbles.len, bind_ok]
  generalize (Usize.wrapping_add (UScalar.cast .Usize e.path_len) ⟨BitVec.ofNat _ sk.nibbles.length⟩) = L at hLv ⊢
  generalize (⟨BitVec.ofNat _ fp.nibbles.length⟩ : Usize) = F at hFv ⊢
  rw [hsk] at hLv
  by_cases h1 : fp.nibbles.length < e.path_len.val + (shortKeyOf nod).length
  · rw [if_pos (by rw [UScalar.lt_equiv, hFv, hLv]; exact h1), spec_ok]
    refine ⟨rfl, e, hl, nod, hn, Or.inr (Or.inr ⟨?_, by omega, fun he => absurd he h1.ne⟩)⟩
    cases nod with
    | Branch b => rfl
    | Extension k c s => rfl
    | _ => simp only [shortKeyOf, List.length_nil, Nat.add_zero] at h1; omega
  rw [if_neg (by rw [UScalar.lt_equiv, hFv, hLv]; exact h1)]
  -- the branch step, shared by branches and extensions over a revealed branch
  have step : ∀ (j : arena.node_arena.Index) (B : BranchData), branchIdxOf nod e.index = some j →
      nodesView a j.val = some (.Branch B) → (fp.nibbles.drop e.path_len.val).take (shortKeyOf nod).length = shortKeyOf nod →
      e.path_len.val + (shortKeyOf nod).length < fp.nibbles.length →
      (do
        let child_nibble ← fp.get_unchecked L
        let o2 ← arena.branch_child_idx.BranchChildIdx.new B.state_mask child_nibble
        match o2 with
        | none => ok (ControlFlow.done (arena.cursor.SeekResult.NoChild child_nibble, c))
        | some branch_child_idx => do
          let bc ← smallvec.SmallVec.Insts.CoreOpsIndexIndexBranchChildIdxClause0_Item.index
            (Array.Insts.SmallvecArray arena.node_arena.BranchChild 16#usize) B.children branch_child_idx
          let o3 ← bc.revealed_index
          match o3 with
          | none => ok (ControlFlow.done (arena.cursor.SeekResult.Blinded, c))
          | some child_idx => do
            let self1 ← arena.cursor.ArenaCursor.push c a child_idx (L.wrapping_add 1#usize)
            ok (ControlFlow.cont self1)) ⦃ r => match r with
        | .done (res, c') => c' = c ∧ ∃ e, c.stack.val.getLast? = some e ∧ SeekOut a fp.nibbles res e
        | .cont c' => SInv a root base fp.nibbles c'.stack.val ∧ c'.path = c.path ∧ c'.needs_pop = c.needs_pop ∧
            ∃ e e', c.stack.val.getLast? = some e ∧ c'.stack.val = c.stack.val ++ [e'] ∧ SLink a fp.nibbles e e' ⦄ := by
    intro j B hj hB hpre hlt
    have hLlt : L.val < fp.nibbles.length := by omega
    have hx : fp.nibbles[L.val]? = some fp.nibbles[L.val] := List.getElem?_eq_getElem hLlt
    generalize fp.nibbles[L.val] = x at hx
    have hget : fp.get_unchecked L = ok (model.nibbleU8 x) := by
      unfold nybbles.nibbles.Nibbles.get_unchecked
      rw [dif_pos hLlt]; congr; rw [List.getElem?_eq_getElem hLlt] at hx; cases hx; rfl
    have hxv : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
    obtain ⟨r, hr, hnew⟩ := branch_child_idx_new_spec B.state_mask (model.nibbleU8 x) (by rw [hxv]; exact x.isLt)
    rw [hxv] at hr hnew
    rw [hget, bind_ok, hnew]
    have hxL : fp.nibbles[e.path_len.val + (shortKeyOf nod).length]? = some x := by rw [← hLv]; exact hx
    by_cases htb : (maskOf B).testBit x.val = true
    · have htb' : B.state_mask.bits.val.testBit x.val = true := htb
      simp only [htb', ite_true, bind_ok]
      obtain ⟨hcl, hocc⟩ := (hok _ _ hB).2.2.2 B rfl
      have hrk : rank (maskOf B) x.val < (childrenOf B).length := by
        rw [hcl]; exact rank_lt_of_testBit x.isLt htb
      have hch : (childrenOf B)[rank (maskOf B) x.val]? = some (childrenOf B)[rank (maskOf B) x.val] :=
        List.getElem?_eq_getElem hrk
      generalize (childrenOf B)[rank (maskOf B) x.val] = ch at hch
      have hidx := smallvec_index_spec B.children r ch (by rw [hr]; exact hch)
      simp only [hidx, bind_ok, revealed_index_spec]
      by_cases hT : TAG ≤ ch.val
      · simp only [hT, ite_true, spec_ok]
        exact ⟨by first | rfl | trivial, e, hl, nod, hn, hpre, by omega, Or.inr ⟨j, B, x, ch, hj, hB, hxL, htb, hch, hT⟩⟩
      · simp only [hT, ite_false]
        have hL1 : (L.wrapping_add 1#usize).val = L.val + 1 := by
          rw [Usize.wrapping_add_val_eq]; have h1 : (1#usize : Usize).val = 1 := by simp
          rw [h1]; exact Nat.mod_eq_of_lt (by omega)
        obtain ⟨c', hpush, hst, hpath, hnp⟩ := cursor_push_spec c a ch (L.wrapping_add 1#usize) (by omega)
          (by simp [U32.max, U32.numBits]; omega)
        rw [hpush]
        simp only [bind_ok, spec_ok]
        have hcast : (UScalar.cast .U8 (L.wrapping_add 1#usize)).val = L.val + 1 := by
          rw [UScalar.cast_val_eq, hL1]; apply Nat.mod_eq_of_lt; simp [UScalarTy.numBits]; omega
        have hlink : SLink a fp.nibbles e (⟨ch, UScalar.cast .U8 (L.wrapping_add 1#usize), 0#u8⟩ : Entry) := by
          refine ⟨nod, j, B, x, hn, hj, hB, hpre, hxL, htb, hch, ?_, ?_⟩
          · show ch.val < TAG; omega
          · show (UScalar.cast .U8 (L.wrapping_add 1#usize)).val = _; rw [hcast]; omega
        obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
        refine ⟨⟨?_, ?_, hinv.base_le, ?_⟩, hpath, hnp, e, _, hl, hst, hlink⟩
        · have := SChain.append (l := es) (by rw [← hes]; exact hinv.chain) hlink
          rw [hst, hes]; simpa using this
        · obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
          exact ⟨e0, rest ++ [(⟨ch, UScalar.cast .U8 (L.wrapping_add 1#usize), 0#u8⟩ : Entry)],
            by rw [hst, h0]; simp, h0i, h0p⟩
        · intro y hy; rw [hst] at hy
          rcases List.mem_append.mp hy with hy | hy
          · exact hinv.occ y hy
          · simp at hy; subst hy; exact hocc ch (List.mem_of_getElem? hch) (by omega)
    · have htb'' : (maskOf B).testBit x.val = false := by simpa using htb
      have htb' : B.state_mask.bits.val.testBit x.val = false := htb''
      simp only [htb', Bool.false_eq_true, ite_false, bind_ok, spec_ok]
      exact ⟨by first | rfl | trivial, e, hl, nod, j, B, x, hn, hj, hB, hpre, hxL, rfl, htb''⟩
  have hcast_le : (UScalar.cast .Usize e.path_len).val ≤ F.val := by rw [hpl, hFv]; exact hle
  cases nod with
  | EmptyRoot s =>
    have h0 : sk.nibbles = [] := by rw [hsk]; rfl
    simp only [nybbles.nibbles.Nibbles.is_empty, h0, List.isEmpty_nil, bind_ok, ite_true, spec_ok]
    exact ⟨by first | rfl | trivial, e, hl, s, hn⟩
  | Leaf s v k =>
    have h0 : sk.nibbles = [] := by rw [hsk]; rfl
    simp only [nybbles.nibbles.Nibbles.is_empty, h0, List.isEmpty_nil, bind_ok, ite_true,
      nybbles.nibbles.Nibbles.slice_unchecked, hcast_le, true_and, hFv, le_refl, ite_true,
      nybbles.nibbles.Nibbles.Insts.CoreCmpPartialEqNibbles.eq, hpl, List.take_length]
    simp only [hle, and_true, ite_true, bind_ok]
    by_cases hk : List.drop e.path_len.val fp.nibbles = k.nibbles
    · simp only [hk, beq_self_eq_true, ite_true, spec_ok]
      exact ⟨by first | rfl | trivial, e, hl, s, v, k, hn, hk.symm⟩
    · have hk' : (List.drop e.path_len.val fp.nibbles == k.nibbles) = false := by simpa using hk
      simp only [hk', Bool.false_eq_true, ite_false, spec_ok]
      exact ⟨by first | rfl | trivial, e, hl, _, hn, Or.inl ⟨s, v, k, rfl, fun h => hk h.symm⟩⟩
  | Branch b =>
    have h0 : sk.nibbles = [] := by rw [hsk]; rfl
    simp only [nybbles.nibbles.Nibbles.is_empty, h0, List.isEmpty_nil, bind_ok, ite_true]
    by_cases h2 : fp.nibbles.length = e.path_len.val
    · rw [if_pos (by rw [UScalar.eq_equiv, hFv, hLv]; simp [shortKeyOf]; exact h2), spec_ok]
      exact ⟨by first | rfl | trivial, e, hl, _, hn, Or.inr (Or.inr ⟨rfl, by simp [shortKeyOf]; omega, by simp [branchIdxOf]⟩)⟩
    · rw [if_neg (by rw [UScalar.eq_equiv, hFv, hLv]; simp [shortKeyOf]; exact h2)]
      exact step e.index b rfl hn (by simp [shortKeyOf]) (by simp [shortKeyOf] at h1 ⊢; omega)
  | Extension k ch s =>
    obtain ⟨hkne, hrev⟩ := hext k ch s rfl
    have hk0 : sk.nibbles = k.nibbles := by rw [hsk]; rfl
    have hne : sk.nibbles.isEmpty = false := by rw [hk0]; simpa using hkne
    have hLle : L.val ≤ fp.nibbles.length := by rw [hLv]; omega
    simp only [nybbles.nibbles.Nibbles.is_empty, hne, bind_ok, Bool.false_eq_true, ite_false,
      nybbles.nibbles.Nibbles.slice_unchecked]
    rw [if_pos ⟨by rw [hpl, hLv]; omega, hLle⟩]
    simp only [bind_ok, core.cmp.PartialEq.ne.trait_default, core.cmp.PartialEq.ne.default,
      nybbles.nibbles.Nibbles.Insts.CoreCmpPartialEqNibbles.eq, hpl, hLv, hk0]
    have hsl : List.drop e.path_len.val (List.take (e.path_len.val + (shortKeyOf (.Extension k ch s)).length) fp.nibbles) =
        (fp.nibbles.drop e.path_len.val).take k.nibbles.length := by
      rw [List.drop_take]; simp [shortKeyOf]
    rw [hsl]
    by_cases hpre : (fp.nibbles.drop e.path_len.val).take k.nibbles.length = k.nibbles
    · simp only [hpre, beq_self_eq_true, bind_ok, bind_tc_ok, not_true_eq_false, decide_false,
        Bool.false_eq_true, ite_false]
      cases ch with
      | Revealed idx =>
        obtain ⟨B, hB⟩ := hrev idx rfl
        simp only [index_spec a idx _ hB, branch_ref_branch, bind_ok]
        by_cases h2 : fp.nibbles.length = e.path_len.val + k.nibbles.length
        · rw [if_pos (by rw [UScalar.eq_equiv, hFv, hLv]; simp [shortKeyOf]; exact h2), spec_ok]
          exact ⟨by first | rfl | trivial, e, hl, _, hn, Or.inr (Or.inr ⟨rfl, by simp [shortKeyOf]; omega, by simp [branchIdxOf]⟩)⟩
        · rw [if_neg (by rw [UScalar.eq_equiv, hFv, hLv]; simp [shortKeyOf]; exact h2)]
          exact step idx B rfl hB (by simpa [shortKeyOf] using hpre) (by simp [shortKeyOf] at h1 ⊢; omega)
      | Blinded r =>
        simp only [spec_ok]
        exact ⟨by first | rfl | trivial, e, hl, _, hn, by simpa [shortKeyOf] using hpre,
          by simp [shortKeyOf] at h1 ⊢; omega, Or.inl ⟨k, r, s, rfl⟩⟩
    · have hb : (List.take k.nibbles.length (List.drop e.path_len.val fp.nibbles) == k.nibbles) = false := by
        simpa using hpre
      simp only [hb, bind_ok, bind_tc_ok, Bool.false_eq_true, not_false_eq_true, decide_true, ite_true, spec_ok]
      exact ⟨by first | rfl | trivial, e, hl, _, hn, Or.inr (Or.inl ⟨k, ch, s, rfl, hpre⟩)⟩
  | Subtrie st => exact absurd rfl (hns st)
  | TakenSubtrie => exact absurd rfl hnt
  | Free => exact absurd (nodesView_not_free hn) (by simp [isFree])

/-! ## Node shapes kept by state changes -/

theorem erase_branchIdxOf {n n' : Node} (h : erase n' = erase n) (i : arena.node_arena.Index) :
    branchIdxOf n' i = branchIdxOf n i := by
  cases n <;> cases n' <;> simp [erase] at h <;> simp [branchIdxOf, h]
  rename_i c _ _ _ _
  cases c <;> rfl

theorem erase_shortKeyOf {n n' : Node} (h : erase n' = erase n) : shortKeyOf n' = shortKeyOf n := by
  cases n <;> cases n' <;> simp [erase] at h <;> simp [shortKeyOf, h]

theorem SLink.sameShape {a a' : Arena} (hs : SameShape a a') {P : List (Fin 16)} {e e' : Entry}
    (h : SLink a P e e') : SLink a' P e e' := by
  obtain ⟨nod, j, B, x, hn, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := h
  obtain ⟨n', hn', he⟩ := hs.symm.nodesView_some hn
  obtain ⟨m', hm', hme⟩ := hs.symm.nodesView_some hB
  cases m' with
  | Branch B' =>
    obtain ⟨hcB, hmB⟩ := erase_branch hme.symm
    have hch' : childrenOf B' = childrenOf B := by simp [childrenOf, hcB]
    have hmk : maskOf B' = maskOf B := by simp [maskOf, hmB]
    refine ⟨n', j, B', x, hn', by rw [erase_branchIdxOf he.symm]; exact hj, hm', by rw [erase_shortKeyOf he.symm]; exact hpre,
      by rw [erase_shortKeyOf he.symm]; exact hx, by rw [hmk]; exact htb, by rw [hmk, hch']; exact hch, hlt,
      by rw [erase_shortKeyOf he.symm]; exact hpl⟩
  | _ => simp [erase] at hme

theorem SChain.sameShape {a a' : Arena} (hs : SameShape a a') {P : List (Fin 16)} :
    ∀ {l : List Entry}, SChain a P l → SChain a' P l
  | [], _ => trivial
  | [_], _ => trivial
  | _ :: _ :: _, h => ⟨h.1.sameShape hs, SChain.sameShape hs h.2⟩

theorem SeekOK.sameShape {a a' : Arena} (h : SeekOK a) (hs : SameShape a a') : SeekOK a' := by
  intro i n hn
  obtain ⟨n0, hn0, he⟩ := hs.nodesView_some hn
  obtain ⟨h1, h2, h3, h4⟩ := h i n0 hn0
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro hc; subst hc; cases n0 <;> simp [erase] at he; exact h1 rfl
  · intro s hc; subst hc; cases n0 <;> simp [erase] at he; subst he; exact h2 _ rfl
  · intro k c s hc; subst hc
    cases n0 with
    | Extension k0 c0 s0 =>
      simp [erase] at he; obtain ⟨rfl, rfl⟩ := he
      obtain ⟨hk, hr⟩ := h3 _ _ _ rfl
      refine ⟨hk, fun j hj => ?_⟩
      obtain ⟨B, hB⟩ := hr j hj
      obtain ⟨m, hm, hme⟩ := hs.symm.nodesView_some hB
      cases m with
      | Branch B' => exact ⟨B', hm⟩
      | _ => simp [erase] at hme
    | _ => simp [erase] at he
  · intro B hc; subst hc
    cases n0 with
    | Branch B0 =>
      obtain ⟨hcB, hmB⟩ := erase_branch he
      have hch' : childrenOf B = childrenOf B0 := by simp [childrenOf, hcB]
      have hmk : maskOf B = maskOf B0 := by simp [maskOf, hmB]
      obtain ⟨hl, ho⟩ := h4 B0 rfl
      refine ⟨by rw [hch', hmk]; exact hl, fun c hc hlt => ?_⟩
      rw [hch'] at hc
      obtain ⟨m, hm⟩ := ho c hc hlt
      obtain ⟨m', hm', -⟩ := hs.symm.nodesView_some hm
      exact ⟨m', hm'⟩
    | _ => simp [erase] at he

theorem SInv.sameShape {a a' : Arena} (hs : SameShape a a') {root : arena.node_arena.Index} {base : Nat}
    {P : List (Fin 16)} {st : List Entry} (h : SInv a root base P st) : SInv a' root base P st :=
  ⟨h.chain.sameShape hs, h.bottom, h.base_le, fun e he => by
    obtain ⟨n, hn⟩ := h.occ e he
    obtain ⟨n', hn', -⟩ := hs.symm.nodesView_some hn
    exact ⟨n', hn'⟩⟩

theorem SChain.last_link {a : Arena} {P : List (Fin 16)} :
    ∀ {es : List Entry} {p e : Entry}, SChain a P (es ++ [e]) → es.getLast? = some p → SLink a P p e
  | [], _, _, _, h => by simp at h
  | [x], p, e, hc, h => by simp at h; subst h; exact hc.1
  | x :: y :: l, p, e, hc, h => SChain.last_link (es := y :: l) hc.2 (by simpa using h)

theorem SChain.le_last {a : Arena} {P : List (Fin 16)} :
    ∀ {l : List Entry} {e : Entry}, SChain a P (l ++ [e]) → ∀ x ∈ l ++ [e], x.path_len.val ≤ e.path_len.val
  | [], e, _, x, hx => by simp at hx; subst hx; exact le_refl _
  | [y], e, hc, x, hx => by
    have := hc.1.pl_le
    simp at hx; rcases hx with rfl | rfl <;> omega
  | y :: z :: l, e, hc, x, hx => by
    have ih := SChain.le_last (l := z :: l) hc.2
    rcases List.mem_cons.mp hx with rfl | hx
    · have := hc.1.pl_le; have := ih z (by simp); omega
    · exact ih x hx

theorem commonPrefix_spec : ∀ (l l' : List (Fin 16)),
    l.take (model.commonPrefix l l') = l'.take (model.commonPrefix l l') ∧
      model.commonPrefix l l' ≤ l.length ∧ model.commonPrefix l l' ≤ l'.length
  | [], l' => by simp [model.commonPrefix]
  | x :: xs, [] => by simp [model.commonPrefix]
  | x :: xs, y :: ys => by
    obtain ⟨h1, h2, h3⟩ := commonPrefix_spec xs ys
    unfold model.commonPrefix
    by_cases hxy : x = y
    · subst hxy; simp only [ite_true]
      exact ⟨by simp [List.take_succ_cons, h1], by simp; omega, by simp; omega⟩
    · simp [hxy]

theorem take_eq_getElem? {P P' : List (Fin 16)} {n i : Nat} (h : P.take n = P'.take n) (hi : i < n) :
    P[i]? = P'[i]? := by
  have h1 : (P.take n)[i]? = P[i]? := List.getElem?_take_of_lt hi
  have h2 : (P'.take n)[i]? = P'[i]? := List.getElem?_take_of_lt hi
  rw [← h1, ← h2, h]

theorem take_eq_drop_take {P P' : List (Fin 16)} {n p m : Nat} (h : P.take n = P'.take n) (hm : p + m ≤ n) :
    (P.drop p).take m = (P'.drop p).take m := by
  have : List.take m (List.drop p (List.take n P)) = List.take m (List.drop p (List.take n P')) := by rw [h]
  simp only [List.drop_take, List.take_take] at this
  rwa [show min m (n - p) = m by omega] at this

theorem SLink.transfer {a : Arena} {P P' : List (Fin 16)} {n : Nat} (h : P.take n = P'.take n) {e e' : Entry}
    (hl : SLink a P e e') (hn : e'.path_len.val ≤ n) : SLink a P' e e' := by
  obtain ⟨nod, j, B, x, hnod, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  refine ⟨nod, j, B, x, hnod, hj, hB, ?_, ?_, htb, hch, hlt, hpl⟩
  · rw [← take_eq_drop_take h (by omega)]; exact hpre
  · rw [← take_eq_getElem? h (by omega)]; exact hx

theorem SChain.transfer {a : Arena} {P P' : List (Fin 16)} {n : Nat} (h : P.take n = P'.take n) :
    ∀ {l : List Entry}, SChain a P l → (∀ x ∈ l, x.path_len.val ≤ n) → SChain a P' l
  | [], _, _ => trivial
  | [_], _, _ => trivial
  | x :: y :: l, hc, hle => ⟨hc.1.transfer h (hle y (by simp)),
      SChain.transfer h (l := y :: l) hc.2 (fun z hz => hle z (List.mem_cons_of_mem _ hz))⟩

/-! ## The descent loop -/

def lastPl (c : Cursor) : Nat := (c.stack.val.getLast?.map (·.path_len.val)).getD 0

theorem seek_loop1_spec (a : Arena) (hok : SeekOK a) (root : arena.node_arena.Index) (base : Nat)
    (fp : nybbles.nibbles.Nibbles) (c : Cursor) (hinv : SInv a root base fp.nibbles c.stack.val) :
    arena.cursor.ArenaCursor.seek_loop1 c a fp ⦃ r =>
      SInv a root base fp.nibbles r.2.stack.val ∧ r.2.path = c.path ∧ r.2.needs_pop = c.needs_pop ∧
        c.stack.val <+: r.2.stack.val ∧ ∃ e, r.2.stack.val.getLast? = some e ∧ SeekOut a fp.nibbles r.1 e ⦄ := by
  unfold arena.cursor.ArenaCursor.seek_loop1
  apply loop.spec_decr_nat (fun x => fp.nibbles.length + 1 - lastPl x)
    (fun x => SInv a root base fp.nibbles x.stack.val ∧ x.path = c.path ∧ x.needs_pop = c.needs_pop ∧
      c.stack.val <+: x.stack.val)
  · rintro x ⟨hi, hp, hnp, hpre⟩
    apply spec_mono (seek_body_spec a hok root base fp x hi)
    intro r h
    cases r with
    | done y =>
      obtain ⟨res, c'⟩ := y
      obtain ⟨rfl, e, hl, ho⟩ := h
      exact ⟨hi, hp, hnp, hpre, e, hl, ho⟩
    | cont c' =>
      obtain ⟨hi', hp', hnp', e, e', hl, hst, hlink⟩ := h
      refine ⟨⟨hi', hp'.trans hp, hnp'.trans hnp, hst ▸ hpre.trans (List.prefix_append _ _)⟩, ?_⟩
      have h1 := hlink.pl_le
      simp only [lastPl, hl, hst, List.getLast?_append, List.getLast?_singleton, Option.map_some, Option.getD_some,
        Option.some_or]
      omega
  · exact ⟨hinv, rfl, rfl, List.prefix_refl _⟩

/-! ## Popping back to the common prefix -/

theorem SInv.pop {a : Arena} {root : arena.node_arena.Index} {base : Nat} {P : List (Fin 16)} {es : List Entry}
    {e : Entry} (h : SInv a root base P (es ++ [e])) (hne : es ≠ []) : SInv a root base P es := by
  refine ⟨SChain.prefix h.chain, ?_, h.base_le, fun x hx => h.occ x (List.mem_append_left _ hx)⟩
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := h.bottom
  cases es with
  | nil => exact absurd rfl hne
  | cons y ys =>
    simp only [List.cons_append, List.cons.injEq] at h0
    exact ⟨y, ys, rfl, h0.1 ▸ h0i, h0.1 ▸ h0p⟩

/-- A seek and a drain both pop a suffix and propagate dirty states. Keep that information
rather than just the final shape, so the cache proof can follow each delayed invalidation. -/
inductive StackMoves (a : Arena) (st : List Entry) : Arena → List Entry → Prop where
  | start : StackMoves a st a st
  | descend {b u v} : StackMoves a st b u → u <+: v → StackMoves a st b v
  | pop {b b' es e n} (prev : StackMoves a st b (es ++ [e])) (occ : nodesView b e.index.val = some n)
      (shape : SameShape b b') (clean : isDirtyB n = false → b' = b)
      (mark : isDirtyB n = true → ∃ p pn j B, es.getLast? = some p ∧
        nodesView b p.index.val = some pn ∧ branchIdxOf pn p.index = some j ∧
        nodesView b j.val = some (.Branch B) ∧ ChildOf b j.val e.index.val ∧
        nodesView b' = popMark b p.index.val pn j.val B) : StackMoves a st b' es

theorem StackMoves.of_pop {a b b' : Arena} {st es : List Entry} {e : Entry} {n : Node} {P : List (Fin 16)}
    (prev : StackMoves a st b (es ++ [e])) (occ : nodesView b e.index.val = some n)
    (chain : SChain b P (es ++ [e])) (hne : es ≠ []) (shape : SameShape b b')
    (clean : (isDirtyB n = false ∨ es = []) → b' = b)
    (mark : ∀ p, es.getLast? = some p → isDirtyB n = true → ∃ pn j B, nodesView b p.index.val = some pn ∧
      branchIdxOf pn p.index = some j ∧ nodesView b j.val = some (.Branch B) ∧
      nodesView b' = popMark b p.index.val pn j.val B) : StackMoves a st b' es := by
  refine .pop prev occ shape (fun hc => clean (.inl hc)) (fun hd => ?_)
  have hp := List.getLast?_eq_getLast hne
  obtain ⟨pn, j, B, hn, hj, hB, hm⟩ := mark _ hp hd
  obtain ⟨nod, j', B', x, hn', hj', hB', -, -, -, hch, hlt, -⟩ := chain.last_link hp
  rw [hn] at hn'; cases hn'; rw [hj] at hj'; cases hj'; rw [hB] at hB'; cases hB'
  exact ⟨_, _, _, _, hp, hn, hj, hB, .inr ⟨_, _, hB, List.mem_of_getElem? hch, hlt, rfl⟩, hm⟩

theorem seek_loop0_spec (a : Arena) (hwf : Wf a) (hok : SeekOK a) (root : arena.node_arena.Index) (base : Nat)
    (c : Cursor) (common : Usize) (hinv : SInv a root base c.path.nibbles c.stack.val) :
    arena.cursor.ArenaCursor.seek_loop0 c a common ⦃ r =>
      SInv r.2.2.2 root base c.path.nibbles r.1.val ∧ r.2.1 = c.path ∧
        Wf r.2.2.2 ∧ SeekOK r.2.2.2 ∧ SameShape a r.2.2.2 ∧ r.1.val <+: c.stack.val ∧
        StackMoves a c.stack.val r.2.2.2 r.1.val ∧ ∀ e, r.1.val.getLast? = some e → (r.1.val.length ≤ 1 ∨ e.path_len.val ≤ common.val) ⦄ := by
  unfold arena.cursor.ArenaCursor.seek_loop0
  apply loop.spec_decr_nat (fun x => x.1.stack.val.length)
    (fun x => SInv x.2 root base c.path.nibbles x.1.stack.val ∧ x.1.path = c.path ∧ Wf x.2 ∧ SeekOK x.2 ∧
      SameShape a x.2 ∧ x.1.stack.val <+: c.stack.val ∧ StackMoves a c.stack.val x.2 x.1.stack.val)
  · rintro ⟨c', a'⟩ ⟨hi, hp, hw, hk, hs, hpre, moves⟩
    simp only at hi hp hw hk hs hpre moves
    simp only [uncurry_apply_pair]
    unfold arena.cursor.ArenaCursor.seek_loop0.body
    obtain ⟨e, hl⟩ := hi.last
    obtain ⟨es, hes⟩ : ∃ es, c'.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
    by_cases hlen : 1 < c'.stack.val.length
    · rw [if_pos (by rw [GT.gt, UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using hlen)]
      simp only [head_entry_spec c' e hl, bind_ok, lift]
      by_cases hgt : common.val < e.path_len.val
      · rw [if_pos (by rw [GT.gt, UScalar.lt_equiv, u8_cast_usize_val]; exact hgt)]
        have hne : es ≠ [] := by intro h; rw [hes, h] at hlen; simp at hlen
        obtain ⟨n, hn⟩ := hi.occ e (List.mem_of_getLast? hl)
        obtain ⟨-, hns, -, -⟩ := hk _ _ hn
        have hpar : ∀ p, es.getLast? = some p → ∃ pn j B, nodesView a' p.index.val = some pn ∧
            branchIdxOf pn p.index = some j ∧ nodesView a' j.val = some (.Branch B) := by
          intro p hp'
          have hc : SChain a' c.path.nibbles (es ++ [e]) := hes ▸ hi.chain
          obtain ⟨nod, j, B, x, hnod, hj, hB, -⟩ := hc.last_link hp'
          exact ⟨nod, j, B, hnod, hj, hB⟩
        obtain ⟨c'', a'', hpop, hst, hpath, -, hw', hs', clean, mark⟩ := cursor_pop_spec c' a' hw es e n hes hn hns hpar
        simp only [hpop, bind_ok]
        show spec (ok (ControlFlow.cont (c'', a''))) _
        rw [spec_ok]
        refine ⟨⟨?_, by rw [hpath, hp], hw', hk.sameShape hs', hs.trans hs', ?_, ?_⟩, ?_⟩
        · rw [hst]; exact ((hes ▸ hi : SInv a' root base c.path.nibbles (es ++ [e])).pop hne).sameShape hs'
        · rw [hst]; exact (List.prefix_append es [e]).trans (hes ▸ hpre)
        · rw [hst]
          exact StackMoves.of_pop (hes ▸ moves) hn (hes ▸ hi.chain : SChain a' c.path.nibbles (es ++ [e])) hne hs' clean mark
        · rw [hst, hes]; simp
      · rw [if_neg (by rw [GT.gt, UScalar.lt_equiv, u8_cast_usize_val]; exact hgt), spec_ok]
        exact ⟨hi, hp, hw, hk, hs, hpre, moves, fun e' he' => by rw [hl] at he'; cases he'; right; omega⟩
    · rw [if_neg (by rw [GT.gt, UScalar.lt_equiv, alloc.vec.Vec.len_val]; simpa using hlen), spec_ok]
      exact ⟨hi, hp, hw, hk, hs, hpre, moves, fun _ _ => Or.inl (by simp only; omega)⟩
  · exact ⟨hinv, rfl, hwf, hok, SameShape.refl a, List.prefix_refl _, .start⟩

theorem seek_spec (a : Arena) (hwf : Wf a) (hok : SeekOK a) (root : arena.node_arena.Index) (base : Nat)
    (c : Cursor) (fp : nybbles.nibbles.Nibbles) (hinv : SInv a root base c.path.nibbles c.stack.val)
    (hbase : base ≤ model.commonPrefix c.path.nibbles fp.nibbles) :
    arena.cursor.ArenaCursor.seek c a fp ⦃ r =>
      Wf r.2.2 ∧ SeekOK r.2.2 ∧ SameShape a r.2.2 ∧ SInv r.2.2 root base fp.nibbles r.2.1.stack.val ∧
        r.2.1.path = fp ∧ StackMoves a c.stack.val r.2.2 r.2.1.stack.val ∧
        ∃ e, r.2.1.stack.val.getLast? = some e ∧ SeekOut r.2.2 fp.nibbles r.1 e ⦄ := by
  unfold arena.cursor.ArenaCursor.seek
  simp only [nybbles.nibbles.Nibbles.common_prefix_length, bind_ok]
  obtain ⟨htk, hcl, hcl'⟩ := commonPrefix_spec c.path.nibbles fp.nibbles
  have h64 := fp.length_le
  have hcv : (⟨BitVec.ofNat _ (model.commonPrefix c.path.nibbles fp.nibbles)⟩ : Usize).val =
      model.commonPrefix c.path.nibbles fp.nibbles := usize_ofNat_val _ (by omega)
  apply spec_bind (seek_loop0_spec a hwf hok root base c _ hinv)
  rintro ⟨v, n, b, a1⟩ ⟨hi, hp, hw, hk, hs, hpre, moves, hlast⟩
  simp only at hi hp hw hk hs hpre moves hlast ⊢
  obtain ⟨e, hl⟩ := hi.last
  obtain ⟨es, hes⟩ : ∃ es, v.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  have hle : e.path_len.val ≤ model.commonPrefix c.path.nibbles fp.nibbles := by
    rcases hlast e hl with h | h
    · obtain ⟨e0, rest, h0, -, h0p⟩ := hi.bottom
      have : rest = [] := by rw [h0] at h; simpa using h
      subst this
      rw [h0] at hl; simp at hl; subst hl; omega
    · rw [hcv] at h; exact h
  have hh : arena.cursor.ArenaCursor.head_entry { stack := v, path := n, needs_pop := b } = ok e :=
    head_entry_spec _ e hl
  show (do
    let acse ← arena.cursor.ArenaCursor.head_entry { stack := v, path := n, needs_pop := b }
    let i ← lift (UScalar.cast UScalarTy.Usize acse.path_len)
    if i > (⟨BitVec.ofNat _ (model.commonPrefix c.path.nibbles fp.nibbles)⟩ : Usize) then
        ok (arena.cursor.SeekResult.Diverged, { stack := v, path := n, needs_pop := b }, a1)
      else do
        let (sr, self1) ← arena.cursor.ArenaCursor.seek_loop1 { stack := v, path := fp, needs_pop := b } a1 fp
        ok (sr, self1, a1)) ⦃ _ ⦄
  rw [hh]
  simp only [bind_ok, lift]
  rw [if_neg (by rw [GT.gt, UScalar.lt_equiv, u8_cast_usize_val, hcv]; omega)]
  have hinv1 : SInv a1 root base fp.nibbles v.val := by
    refine ⟨SChain.transfer htk hi.chain (fun x hx => ?_), hi.bottom, by omega, hi.occ⟩
    have hc : SChain a1 c.path.nibbles (es ++ [e]) := hes ▸ hi.chain
    have := hc.le_last x (hes ▸ hx)
    omega
  apply spec_bind (seek_loop1_spec a1 hk root base fp { stack := v, path := fp, needs_pop := b } hinv1)
  rintro ⟨sr, c1⟩ ⟨hi1, hp1, -, hpre1, e1, hl1, ho1⟩
  show spec (ok (sr, c1, a1)) _
  rw [spec_ok]
  exact ⟨hw, hk, hs, hi1, hp1, moves.descend hpre1, e1, hl1, ho1⟩

end reth_trie_sparse.spec
