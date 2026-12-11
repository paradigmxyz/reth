import RethTrieSparse.Spec.WalkLemmas

/-! # The hashing walk, part 1: cursor primitives -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse

abbrev Entry := arena.cursor.ArenaCursorStackEntry
abbrev Cursor := arena.cursor.ArenaCursor

/-- Should the walk descend into this node: a branch or extension whose encoding is not cached. -/
def descendable : Node → Bool
  | .Branch b => !(b.state matches .Cached ..)
  | .Extension _ _ s => !(s matches .Cached ..)
  | _ => false

/-- The branch below a branch or extension node: the node itself, or an extension's revealed
branch (`cursor::branch_idx`). -/
def branchIdxOf : Node → arena.node_arena.Index → Option arena.node_arena.Index
  | .Branch _, i => some i
  | .Extension _ (.Revealed j) _, _ => some j
  | _, _ => none

theorem branch_idx_spec (a : Arena) (i : arena.node_arena.Index) (n : Node) (h : nodesView a i.val = some n) :
    arena.cursor.branch_idx a i = ok (branchIdxOf n i) := by
  unfold arena.cursor.branch_idx
  rw [index_spec a i n h]
  cases n with
  | Extension k c s => cases c <;> simp [branchIdxOf, arena.nodes.ExtensionChild.revealed_index]
  | _ => simp [branchIdxOf]

theorem descend_call_spec (d : Std.Usize) (n : Node) :
    arena.ArenaParallelSparseTrie.encode_dirty_branches.closure.Insts.CoreOpsFunctionFnPairUsizeShared2ArenaSparseNodeBool.call
      () (d, n) = ok (descendable n) := by
  unfold arena.ArenaParallelSparseTrie.encode_dirty_branches.closure.Insts.CoreOpsFunctionFnPairUsizeShared2ArenaSparseNodeBool.call
  cases n with
  | Branch b => cases h : b.state <;> simp [descendable, arena.nodes.ArenaSparseNode.is_cached,
      arena.nodes.ArenaSparseNode.state_ref, core.option.Option.is_some_and, h,
      arena.nodes.ArenaSparseNode.is_cached.closure.Insts.CoreOpsFunctionFnOnceTupleShared1ArenaSparseNodeStateBool.call_once]
  | Extension k c st => cases st <;> simp [descendable, arena.nodes.ArenaSparseNode.is_cached,
      arena.nodes.ArenaSparseNode.state_ref, core.option.Option.is_some_and,
      arena.nodes.ArenaSparseNode.is_cached.closure.Insts.CoreOpsFunctionFnOnceTupleShared1ArenaSparseNodeStateBool.call_once]
  | _ => simp [descendable]

/-! ## Stack operations -/

theorem cursor_push_spec (c : Cursor) (a : Arena) (idx : arena.node_arena.Index) (pl : Std.Usize)
    (hpl : pl.val < 256) (hlen : c.stack.val.length < U32.max) :
    ∃ c', arena.cursor.ArenaCursor.push c a idx pl = ok c' ∧
      c'.stack.val = c.stack.val ++ [{ index := idx, path_len := UScalar.cast .U8 pl, next_dense_idx := 0#u8 }] ∧
      c'.path = c.path ∧ c'.needs_pop = c.needs_pop := by
  obtain ⟨v, hv, hvv⟩ := push_ex c.stack ({ index := idx, path_len := UScalar.cast .U8 pl, next_dense_idx := 0#u8 } : Entry) hlen
  refine ⟨{ c with stack := v }, ?_, hvv, rfl, rfl⟩
  simp [arena.cursor.ArenaCursor.push, lift, hv]

theorem usize_ofNat_val (n : Nat) (h : n < 2 ^ 32) : (⟨BitVec.ofNat _ n⟩ : Std.Usize).val = n := by
  simp only [UScalar.val]; rw [BitVec.toNat_ofNat]; apply Nat.mod_eq_of_lt
  rcases System.Platform.numBits_eq with h' | h' <;> simp [UScalarTy.numBits, h'] <;> omega

theorem cursor_reset_spec (c : Cursor) (a : Arena) (idx : arena.node_arena.Index) (path : nybbles.nibbles.Nibbles) :
    ∃ c' e, arena.cursor.ArenaCursor.reset c a idx path = ok c' ∧ c'.stack.val = [e] ∧ e.index = idx ∧
      e.path_len.val = path.nibbles.length ∧ e.next_dense_idx = 0#u8 ∧ c'.path = path ∧ c'.needs_pop = false := by
  unfold arena.cursor.ArenaCursor.reset
  have hpl : path.nibbles.length < 256 := by have := path.length_le; omega
  have hv := usize_ofNat_val path.nibbles.length (by omega)
  obtain ⟨c', hc', hs, hp, hn⟩ := cursor_push_spec { stack := alloc.vec.Vec.new _, path, needs_pop := false } a idx
    ⟨BitVec.ofNat _ path.nibbles.length⟩ (by rw [hv]; exact hpl) (by simp [U32.max, U32.numBits])
  refine ⟨c', _, ?_, by simpa using hs, rfl, ?_, rfl, hp, hn⟩
  · simpa [alloc.vec.Vec.clear, nybbles.nibbles.Nibbles.len] using hc'
  · rw [UScalar.cast_val_eq]; simp only [UScalar.val, BitVec.toNat_ofNat, UScalarTy.numBits]
    rcases System.Platform.numBits_eq with h | h <;> simp [h] <;> omega


/-! ## Popping a finished entry -/

theorem is_dirty_cached (n : Node) (r : RlpNode) (ep : traits.TrieNodeEpoch) (h : stateOf n = some (.Cached r ep)) :
    arena.nodes.ArenaSparseNode.is_dirty n = ok false := by
  unfold arena.nodes.ArenaSparseNode.is_dirty
  cases n <;> simp_all [arena.nodes.ArenaSparseNode.state_ref, stateOf]

theorem vec_pop_concat {T : Type} (v : alloc.vec.Vec T) (l : List T) (x : T) (h : v.val = l ++ [x]) :
    ∃ v', alloc.vec.Vec.pop alloc.alloc.Global v = ok (some x, v') ∧ v'.val = l := by
  obtain ⟨hl, hp⟩ := pop_concat v l x h
  exact ⟨_, hp, by simp⟩

/-- Popping an entry whose node is not dirty leaves the arena unchanged. -/
theorem cursor_pop_clean (c : Cursor) (a : Arena) (es : List Entry) (e : Entry) (n : Node)
    (hs : c.stack.val = es ++ [e]) (hn : nodesView a e.index.val = some n) {r : RlpNode} {ep : traits.TrieNodeEpoch}
    (hd : stateOf n = some (.Cached r ep)) :
    ∃ c', arena.cursor.ArenaCursor.pop c a = ok (e, c', a) ∧ c'.stack.val = es ∧ c'.path = c.path ∧
      c'.needs_pop = false := by
  obtain ⟨v', hp, hv'⟩ := vec_pop_concat c.stack es e hs
  have hidx := index_spec a e.index n hn
  have hdirty := is_dirty_cached n r ep hd
  refine ⟨{ c with stack := v', needs_pop := false }, ?_, hv', rfl, rfl⟩
  unfold arena.cursor.ArenaCursor.pop
  cases hl : es.getLast? with
  | none => simp [hp, core.option.Option.expect, Result.ofOption, alloc.vec.Vec.deref, core.slice.Slice.last, hv', hl]
  | some p => simp [hp, core.option.Option.expect, Result.ofOption, alloc.vec.Vec.deref, core.slice.Slice.last, hv', hl,
      hidx, hdirty]


theorem u32max_le_usize : U32.max ≤ Usize.max := by
  simp only [U32.max, Usize.max, U32.numBits, Usize.numBits]
  rcases System.Platform.numBits_eq with h | h <;> simp [h]

theorem vec_push_eq {T : Type} (v : alloc.vec.Vec T) (x : T) (h : v.val.length < U32.max) :
    v.push x = ok (alloc.vec.Vec.from (v.val ++ [x]) (by have := u32max_le_usize; simp; omega)) := by
  obtain ⟨v', hp, hv'⟩ := push_ex v x h
  rw [hp]; congr 1; apply alloc.vec.Vec.ext; simp [hv']

/-! ## Scanning a branch's children for one to descend into -/

/-- The child at dense position `d` is revealed and needs a visit. -/
def DescendAt (a : Arena) (B : BranchData) (d : Nat) : Prop :=
  d < (setBits (maskOf B)).length ∧
  ∃ (c : arena.node_arena.BranchChild) (n : Node), (childrenOf B)[d]? = some c ∧ c.val < TAG ∧ nodesView a c.val = some n ∧ descendable n = true

/-- The revealed children of `B` are occupied. -/
def ChildrenOcc (a : Arena) (B : BranchData) : Prop :=
  ∀ (d : Nat) (c : arena.node_arena.BranchChild), d < (setBits (maskOf B)).length → (childrenOf B)[d]? = some c →
    c.val < TAG → ∃ n, nodesView a c.val = some n

abbrev scanInst := arena.ArenaParallelSparseTrie.encode_dirty_branches.closure.Insts.CoreOpsFunctionFnPairUsizeShared2ArenaSparseNodeBool

theorem smallvec_index_spec (sv : smallvec.SmallVec (Array arena.node_arena.BranchChild 16#usize) arena.node_arena.BranchChild)
    (d : arena.branch_child_idx.BranchChildIdx) (c : arena.node_arena.BranchChild) (h : sv.items.val[d.val]? = some c) :
    smallvec.SmallVec.Insts.CoreOpsIndexIndexBranchChildIdxClause0_Item.index
      (Array.Insts.SmallvecArray arena.node_arena.BranchChild 16#usize) sv d = ok c := by
  unfold smallvec.SmallVec.Insts.CoreOpsIndexIndexBranchChildIdxClause0_Item.index
  have hlt := (List.getElem?_eq_some_iff.mp h).1
  have hel := (List.getElem?_eq_some_iff.mp h).2
  simp [smallvec.SmallVec.as_slice, arena.branch_child_idx.BranchChildIdx.get, Slice.index_usize, h]

theorem branch_ref_branch (B : BranchData) : arena.nodes.ArenaSparseNode.branch_ref (.Branch B) = ok B := by
  simp [arena.nodes.ArenaSparseNode.branch_ref]

/-- The iterator measure used by the scan loops. -/
noncomputable def iterMeasure (m : Nat) (it : arena.branch_child_idx.BranchChildIter) : Nat :=
  open Classical in if h : ∃ k, IterAt it m k then (setBits m).length - Classical.choose h else 0

theorem iterMeasure_eq {m k : Nat} {it : arena.branch_child_idx.BranchChildIter} (h : IterAt it m k) :
    iterMeasure m it = (setBits m).length - k := by
  have he : ∃ k, IterAt it m k := ⟨k, h⟩
  unfold iterMeasure
  rw [dite_cond_eq_true (eq_true he), (Classical.choose_spec he).unique h]


/-- What scanning the children of the head's branch from dense position `start` produces: no
child to descend into (the cursor is unchanged), or the first one, pushed onto the stack. -/
def ScanPost (a : Arena) (B : BranchData) (v : alloc.vec.Vec Entry) (es : List Entry) (head : Entry)
    (n : nybbles.nibbles.Nibbles) (b : Bool) (hpl : Nat) (sk : nybbles.nibbles.Nibbles) (start : Nat)
    (r : Cursor × Bool) : Prop :=
  (r.2 = false ∧ r.1 = { stack := v, path := n, needs_pop := b } ∧
    ∀ d, start ≤ d → d < (setBits (maskOf B)).length → ¬ DescendAt a B d) ∨
  (r.2 = true ∧ ∃ (d : Nat) (child : arena.node_arena.Index) (h' ce : Entry),
    start ≤ d ∧ d < (setBits (maskOf B)).length ∧ (childrenOf B)[d]? = some child ∧ child.val < TAG ∧
    DescendAt a B d ∧ (∀ d', start ≤ d' → d' < d → ¬ DescendAt a B d') ∧
    r.1.stack.val = es ++ [h', ce] ∧ h'.index = head.index ∧ h'.path_len = head.path_len ∧
    h'.next_dense_idx.val = d + 1 ∧ ce.index = child ∧ ce.path_len.val = hpl + sk.nibbles.length + 1 ∧
    ce.next_dense_idx.val = 0 ∧
    r.1.path.nibbles = n.nibbles.take hpl ++ sk.nibbles ++ [Fin.ofNat 16 ((setBits (maskOf B))[d]!)] ∧
    r.1.needs_pop = b)

theorem scan_spec (a : Arena) (B : BranchData) (bidx : arena.node_arena.Index) (v : alloc.vec.Vec Entry)
    (es : List Entry) (head : Entry) (n : nybbles.nibbles.Nibbles) (b : Bool) (hpl : Std.Usize)
    (sk : nybbles.nibbles.Nibbles) (start : Std.Usize) (cd : Std.Usize)
    (it : arena.branch_child_idx.BranchChildIter) (k : Nat)
    (hB : nodesView a bidx.val = some (.Branch B)) (hocc : ChildrenOcc a B)
    (hlen : (setBits (maskOf B)).length ≤ (childrenOf B).length)
    (hv : v.val = es ++ [head]) (hes : es.length + 2 < U32.max)
    (hp1 : hpl.val ≤ n.nibbles.length) (hp2 : hpl.val + sk.nibbles.length + 1 ≤ 64)
    (hit : IterAt it (maskOf B) k) (hdone : ∀ d, start.val ≤ d → d < k → ¬ DescendAt a B d) :
    arena.cursor.ArenaCursor.next_loop0_loop0 scanInst it v n b a () hpl bidx sk start cd ⦃
      ScanPost a B v es head n b hpl.val sk start.val ⦄ := by
  unfold arena.cursor.ArenaCursor.next_loop0_loop0
  apply loop.spec_decr_nat (iterMeasure (maskOf B))
    (fun it => ∃ k, IterAt it (maskOf B) k ∧ ∀ d, start.val ≤ d → d < k → ¬ DescendAt a B d)
  · rintro it ⟨k, hit, hdone⟩
    have hkle := hit.le
    unfold arena.cursor.ArenaCursor.next_loop0_loop0.body
    rcases Nat.lt_or_ge k (setBits (maskOf B)).length with hk | hk
    · obtain ⟨d, nib, it', hnx, hd, hnib, hit'⟩ := iter_next_some hit hk
      have hmeas : iterMeasure (maskOf B) it' < iterMeasure (maskOf B) it := by
        rw [iterMeasure_eq hit', iterMeasure_eq hit]; omega
      have hk16 : k < 16 := lt_of_lt_of_le hk (by unfold setBits; exact (List.length_filter_le _ _).trans (by simp))
      have hget : (UScalar.cast .Usize d : Std.Usize).val = k := by
        rw [UScalar.cast_val_eq, hd]; apply Nat.mod_eq_of_lt
        rcases System.Platform.numBits_eq with h | h <;> simp [UScalarTy.numBits, h] <;> omega
      simp only [hnx, bind_ok, uncurry_apply_pair, arena.branch_child_idx.BranchChildIdx.get]
      by_cases hks : (UScalar.cast .Usize d : Std.Usize) < start
      · -- Before the resume point: skip.
        have hks' : k < start.val := by rw [UScalar.lt_equiv, hget] at hks; exact hks
        simp only [hks, ite_true, spec_ok]
        refine ⟨⟨k + 1, hit', fun d' h1 h2 => hdone d' h1 (by omega)⟩, hmeas⟩
      · have hks' : start.val ≤ k := by rw [UScalar.lt_equiv, hget] at hks; omega
        obtain ⟨c, hc⟩ : ∃ c, (childrenOf B)[k]? = some c := by
          cases h : (childrenOf B)[k]? with
          | none => rw [List.getElem?_eq_none_iff] at h; omega
          | some c => exact ⟨c, rfl⟩
        have hsv := smallvec_index_spec B.children d c (by rw [hd]; exact hc)
        simp only [hks, ite_false, index_spec a bidx _ hB, branch_ref_branch, hsv, revealed_index_spec, bind_ok, uncurry_apply_pair]
        by_cases hcb : TAG ≤ c.val
        · -- A blinded child: skip.
          simp only [hcb, ite_true, spec_ok]
          refine ⟨⟨k + 1, hit', fun d' h1 h2 => ?_⟩, hmeas⟩
          rcases Nat.lt_or_ge d' k with h | h
          · exact hdone d' h1 h
          · have : d' = k := by omega
            subst this; rintro ⟨-, c', n', hc', hlt, -, -⟩; rw [hc] at hc'; cases hc'; omega
        · simp only [hcb, ite_false]
          obtain ⟨nod, hnd⟩ := hocc k c hk hc (by omega)
          simp only [index_spec a c nod hnd, bind_ok]
          by_cases hds : descendable nod = true
          · simp only [descend_call_spec, hds, bind_ok, ite_true]
            have hdesc : DescendAt a B k := ⟨hk, c, nod, hc, by omega, hnd, hds⟩
            -- the head entry and the path updates
            have hlast : (v.slice.val).getLast? = some head := by
              show v.val.getLast? = some head; rw [hv]; simp
            have hpl_le : hpl.val ≤ n.nibbles.length := hp1
            simp only [lift, alloc.vec.Vec.deref_mut, core.slice.Slice.last_mut, bind_ok, uncurry_apply_pair, hlast,
              nybbles.nibbles.Nibbles.truncate, hpl_le, ite_true]
            have hext : (List.take hpl.val n.nibbles).length + sk.nibbles.length ≤ 64 := by
              simp only [List.length_take]; omega
            have hpush : (List.take hpl.val n.nibbles ++ sk.nibbles).length < 64 := by
              simp only [List.length_append, List.length_take]; omega
            simp only [nybbles.nibbles.Nibbles.extend, dif_pos hext, bind_ok, nybbles.nibbles.Nibbles.push_unchecked,
              dif_pos hpush, nybbles.nibbles.Nibbles.len]
            have hn3 : (List.take hpl.val n.nibbles ++ sk.nibbles ++ [Fin.ofNat 16 nib.val]).length = hpl.val + sk.nibbles.length + 1 := by
              simp only [List.length_append, List.length_take, List.length_singleton]; omega
            have hlen3 : (⟨BitVec.ofNat _ (List.take hpl.val n.nibbles ++ sk.nibbles ++ [Fin.ofNat 16 nib.val]).length⟩ : Std.Usize).val =
                hpl.val + sk.nibbles.length + 1 := by
              rw [usize_ofNat_val _ (by rw [hn3]; omega), hn3]
            have hv0 : v.slice.val.length < U32.max := by show v.val.length < U32.max; rw [hv]; simp; omega
            simp (disch := simpa [alloc.vec.Vec.val, List.length_set] using hv0) only [arena.cursor.ArenaCursor.push, lift, bind_ok,
              vec_push_eq, Slice.from_val, spec_ok]
            right
            refine ⟨rfl, k, c, ?h', ?ce, hks', hk, hc, by omega, hdesc, fun d' h1 h2 => hdone d' h1 h2, ?stk, ?rest⟩
            case stk =>
              have e2 : v.slice.val = es ++ [head] := hv
              show (alloc.vec.Vec.from _ _).val = _
              rw [alloc.vec.Vec.from_val]
              show (Slice.from _ _).val ++ _ = _
              rw [Slice.from_val, e2]
              simp only [List.length_append, List.length_singleton, Nat.add_sub_cancel, List.set_append_right,
                le_refl, Nat.sub_self, List.set_cons_zero, List.set_nil, List.append_assoc, List.singleton_append]
              rfl
            case rest =>
              refine ⟨rfl, rfl, ?_, rfl, ?_, by simp, ?_, rfl⟩
              · have h8 : (UScalar.cast UScalarTy.U8 (UScalar.cast UScalarTy.Usize d)).val = k := by
                  rw [UScalar.cast_val_eq, hget]; simp only [UScalarTy.numBits]; omega
                rw [U8.wrapping_add_val_eq, h8]; simp only [UScalarTy.numBits, U8.size, UScalar.size]; simp; omega
              · rw [UScalar.cast_val_eq]
                have hl : (List.take (↑hpl) n.nibbles).length + (sk.nibbles.length + 1) = hpl.val + sk.nibbles.length + 1 := by
                  simp only [List.length_take]; omega
                rw [hl, usize_ofNat_val _ (by omega)]; simp only [UScalarTy.numBits]; omega
              · simp [hnib, List.getElem!_eq_getElem?_getD, List.getElem?_eq_getElem hk]
          · have hdsf : descendable nod = false := by simpa using hds
            simp only [descend_call_spec, hdsf, bind_ok, Bool.false_eq_true, ite_false, spec_ok]
            refine ⟨⟨k + 1, hit', fun d' h1 h2 => ?_⟩, hmeas⟩
            rcases Nat.lt_or_ge d' k with h | h
            · exact hdone d' h1 h
            · have : d' = k := by omega
              subst this; rintro ⟨-, c', n', hc', -, hn', hd'⟩; rw [hc] at hc'; cases hc'; rw [hnd] at hn'; cases hn'
              rw [hdsf] at hd'; cases hd'
    · obtain ⟨it', hnx⟩ := iter_next_none hit hk
      simp only [hnx, bind_ok, uncurry_apply_pair, spec_ok]
      left
      exact ⟨rfl, rfl, fun d h1 h2 => hdone d h1 (by omega)⟩
  · exact ⟨k, hit, hdone⟩

end reth_trie_sparse.spec
