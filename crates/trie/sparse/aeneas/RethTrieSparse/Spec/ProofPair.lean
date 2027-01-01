import RethTrieSparse.Spec.ProofOrder

/-! # Pairing an extension with its next proof and advancing the slice -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

abbrev ProofSlice := Slice ProofNode
abbrev TakeInst := arena.take_extension_child.closure.Insts.CoreOpsFunctionFnOnceTupleShared1ProofTrieNodeBool

/-- The optional second node must be a branch at exactly the concatenated path. -/
theorem next_is_branch (ps : ProofSlice) (i : Usize) (p : ProofNode) (e : alloy_trie.nodes.extension.ExtensionNode)
    (hget : ps.val[i.val]? = some p) (he : p.node = .Extension e)
    (hbound : p.path.nibbles.length + e.key.nibbles.length ≤ 64) (q : Option ProofNode) :
    ∃ b, core.option.Option.is_some_and TakeInst q (ps, i, e) = ok b ∧
      (b = true → ∃ u, q = some u ∧ Adjacent p u) := by
  cases q with
  | none => exact ⟨false, rfl, by simp⟩
  | some u =>
    obtain ⟨hi, hpi⟩ := List.getElem?_eq_some_iff.mp hget
    simp only [core.option.Option.is_some_and, uncurry_apply_pair,
      arena.take_extension_child.closure.Insts.CoreOpsFunctionFnOnceTupleShared1ProofTrieNodeBool.call_once,
      slice_index_ok ps i hi, hpi, bind_ok, nybbles.nibbles.Nibbles.join, nybbles.nibbles.Nibbles.extend,
      hbound, ↓reduceDIte, nybbles.nibbles.Nibbles.Insts.CoreCmpPartialEqNibbles.eq]
    by_cases hu : u.path.nibbles = p.path.nibbles ++ e.key.nibbles
    · simp only [hu, beq_self_eq_true, ↓reduceIte]
      cases hz : u.node with
      | Branch B => exact ⟨true, rfl, fun _ => ⟨u, rfl, e, B, he, hz, hu⟩⟩
      | _ => exact ⟨false, rfl, by simp⟩
    · have hne : (u.path.nibbles == p.path.nibbles ++ e.key.nibbles) = false := by simpa using hu
      simp [hne]

theorem slice_mut_hit {α : Type} (ps : Slice α) (i : Usize) {p} (h : ps.val[i.val]? = some p) :
    ps.index_mut_usize i = ok (p, ps.set i) := by
  obtain ⟨hi, he⟩ := List.getElem?_eq_some_iff.mp h
  simp [Slice.index_mut_usize, slice_index_ok _ _ hi, he]

/-- The input prefix is now one proof, or that proof and an adjacent child. No
later entry was changed; reading the still-current proof at index i is safe. -/
structure Selected (ps : ProofSlice) (i : Usize) (p : ProofNode) (ys : ProofSlice) (q : Option ProofNode) : Prop where
  len : ys.val.length = ps.val.length
  headEq : ys.val[i.val]? = some p
  room : i.val + 1 + q.toList.length ≤ ps.val.length
  tailEq : ps.val.drop i.val = (p :: q.toList) ++ ys.val.drop (i.val + 1 + q.toList.length)
  pair : ∀ u, q = some u → Adjacent p u

theorem Selected.one {ps : ProofSlice} {i : Usize} {p : ProofNode} (h : ps.val[i.val]? = some p) :
    Selected ps i p ps none := by
  obtain ⟨hi, he⟩ := List.getElem?_eq_some_iff.mp h
  exact ⟨rfl, h, hi, by rw [List.drop_eq_getElem_cons hi, he]; rfl, by simp⟩

theorem Selected.two {ps : ProofSlice} {i j : Usize} {p q : ProofNode} (h : ps.val[i.val]? = some p)
    (hj : j.val = i.val + 1) (hget : ps.val[j.val]? = some q) (hadj : Adjacent p q) (value : ProofNode) :
    Selected ps i p (ps.set j value) (some q) := by
  obtain ⟨hi, he⟩ := List.getElem?_eq_some_iff.mp h
  obtain ⟨hlt, hq⟩ := List.getElem?_eq_some_iff.mp hget
  refine ⟨by simp, ?_, by simp; omega, ?_, fun u he => by cases he; exact hadj⟩
  · simp only [Slice.set_val_eq, List.getElem?_set_ne (show j.val ≠ i.val by omega), h]
  · simp only [Slice.set_val_eq, Option.toList_some, List.length_singleton,
      List.drop_set_of_lt (show j.val < i.val + 1 + 1 by omega)]
    rw [List.drop_eq_getElem_cons hi, he, ← hj, List.drop_eq_getElem_cons hlt, hq]
    rfl

theorem take_extension_child_spec {ps : ProofSlice} {i : Usize} {p : ProofNode} {base t}
    (hp : ps.val[i.val]? = some p) (hv : ValidProof base t p) (ht : base.length + height t ≤ 64) :
    arena.take_extension_child ps i ⦃ y => Selected ps i p y.2 y.1 ⦄ := by
  obtain ⟨hi, he⟩ := List.getElem?_eq_some_iff.mp hp
  rw [arena.take_extension_child, slice_index_ok _ _ hi, he, bind_ok]
  cases hn : p.node with
  | Extension e =>
    obtain ⟨j, hj, hjv⟩ := usize_add_one i (by have := ps.property; have := usize_max_lt_size; omega)
    obtain ⟨b, hb, hb'⟩ := next_is_branch ps i p e hp hn (hv.bound ht hn) (ps.val[j.val]?)
    have hg : core.slice.Slice.get (core.slice.index.SliceIndexUsizeSlice ProofNode) ps j =
        ok (ps.val[j.val]?) := by
      change ok (ps[j]?) = _
      rw [Slice.getElem?_Usize_eq]
    simp only [hj, bind_ok, hg, hb]
    cases b with
    | false => simp only [Bool.false_eq_true, ↓reduceIte, spec_ok]; exact Selected.one hp
    | true =>
      obtain ⟨q, hq, hadj⟩ := hb' rfl
      simp only [↓reduceIte, bind_ok, slice_mut_hit ps j hq, uncurry_apply_pair,
        reth_trie_common.trie.ProofTrieNode.empty, core.mem.replace, spec_ok]
      exact Selected.two hp hjv hq hadj _
  | _ => rw [spec_ok]; exact Selected.one hp


theorem Selected.next {ps i p ys q} (h : Selected ps i p ys q) :
    ∃ j k, (lift (Usize.wrapping_add i 1#usize) : Result Usize) = ok j ∧
      (lift (Usize.wrapping_add j (core.convert.num.FromUsizeBool.from (core.option.Option.is_some q))) :
        Result Usize) = ok k ∧ k.val = i.val + 1 + q.toList.length := by
  have := h.room
  have := ps.property
  have := usize_max_lt_size
  obtain ⟨j, he, hv⟩ := usize_add_one i (by omega)
  refine ⟨j, _, he, rfl, ?_⟩
  have hq : (core.convert.num.FromUsizeBool.from (core.option.Option.is_some q)).val = q.toList.length := by
    cases q <;> simp [core.option.Option.is_some, core.convert.num.FromUsizeBool.from]
  rw [Usize.wrapping_add_val_eq, hv, hq, Nat.mod_eq_of_lt (by omega)]

theorem Selected.advance {a σ b τ root base t ps i p ys q} {k : Usize} (h : Selected ps i p ys q)
    (hk : k.val = i.val + 1 + q.toList.length) (v : ProofNode)
    (hps : Proofs a root base t (ps.val.drop i.val)) (hg : Opens a σ b τ)
    (seen : ∀ z ∈ p :: q.toList, Visible b root (relative base z)) :
    i.val < k.val ∧ k.val ≤ (ys.set i v).val.length ∧ (ys.set i v).val.length = ps.val.length ∧
    ps.val.drop i.val = (p :: q.toList) ++ (ys.set i v).val.drop k.val ∧
    Proofs b root base t ((ys.set i v).val.drop k.val) := by
  rw [h.tailEq] at hps
  have hi : i.val < k.val := by omega
  simp only [Slice.set_val_eq, List.length_set, List.drop_set_of_lt hi, h.len]
  rw [hk]
  exact ⟨by omega, h.room, trivial, h.tailEq, hps.advance hg seen⟩

theorem select_spec {ps : ProofSlice} {i : Usize} {p : ProofNode} {base t}
    (h : ps.val[i.val]? = some p) (hv : ValidProof base t p) (ht : base.length + height t ≤ 64)
    (res : arena.cursor.SeekResult) :
    ∃ (b : Bool) (ys : ProofSlice) (q : Option ProofNode),
      (match res with
      | .EmptyRoot => ok false
      | .RevealedLeaf => ok false
      | .Blinded => ok true
      | .Diverged => ok false
      | .NoChild _ => ok false
      | .RevealedSubtrie => ok false) = ok b ∧
      (if b then do
          let (child, ys') ← arena.take_extension_child ps i
          ok (ys', child)
        else ok (ps, none)) = ok (ys, q) ∧
      Selected ps i p ys q ∧ (∀ u, q = some u → res = .Blinded) := by
  cases res with
  | Blinded =>
    obtain ⟨⟨q, ys⟩, he, hs⟩ := spec_to_ok (take_extension_child_spec h hv ht)
    exact ⟨true, ys, q, rfl, by simp [he], hs, by simp⟩
  | _ => exact ⟨false, ps, none, rfl, rfl, .one h, by simp⟩

theorem leaf_counter_read (a : Arena) (o : Option Idx) (ho : ∀ i, o = some i → ∃ n, nodesView a i.val = some n) :
    ∃ b, core.option.Option.is_some_and
      arena.ArenaSparseSubtrie.reveal_nodes.closure.Insts.CoreOpsFunctionFnOnceTupleIndexBool o a = ok b := by
  cases o with
  | none => exact ⟨false, rfl⟩
  | some i =>
    obtain ⟨n, hn⟩ := ho _ rfl
    simp only [core.option.Option.is_some_and,
      arena.ArenaSparseSubtrie.reveal_nodes.closure.Insts.CoreOpsFunctionFnOnceTupleIndexBool.call_once,
      index_spec _ _ _ hn, bind_ok]
    cases n <;> exact ⟨_, rfl⟩

end reth_trie_sparse.spec
