import RethTrieSparse.Spec.WalkDefs

/-! # Lemmas for the hashing walk

* fuel monotonicity of `subtreeAt` (and `branchTree`/`slotsTree`/`slotTree`);
* invariance under `SameShape`;
* the semantics of `BranchChildIter` (`IterAt`);
* the node encoders against `ATrie.ref`;
* the branch mask helpers do not panic. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

/-! ## Fuel monotonicity -/

/-- One more level of fuel keeps every result of `subtreeAt f`. -/
def SubMono (f : Nat) : Prop :=
  ∀ (a : Arena) (i : arena.node_arena.Index) (t : ATrie), subtreeAt f a i = some t → subtreeAt (f + 1) a i = some t

theorem slotTree_succ_of {f : Nat} (hP : SubMono f) {a : Arena} {b : BranchData} {n : Nat} {t : ATrie}
    (h : slotTree f a b n = some t) : slotTree (f + 1) a b n = some t := by
  rw [slotTree] at h ⊢
  by_cases hm : (maskOf b).testBit n = true
  · simp only [hm, ite_true] at h ⊢
    cases hc : (childrenOf b)[rank (maskOf b) n]? with
    | none => simp [hc] at h
    | some c =>
      simp only [hc] at h ⊢
      by_cases ht : TAG ≤ c.val
      · simp only [ht, ite_true] at h ⊢; exact h
      · simp only [ht, ite_false] at h ⊢; exact hP _ _ _ h
  · simp only [hm] at h ⊢; exact h

theorem slotsTree_succ_of {f : Nat} (hP : SubMono f) {a : Arena} {b : BranchData} :
    ∀ (k n : Nat) (ts : List ATrie), slotsTree f a b k n = some ts → slotsTree (f + 1) a b k n = some ts
  | 0, n, ts, h => by rw [slotsTree] at h ⊢; exact h
  | k + 1, n, ts, h => by
    rw [slotsTree] at h ⊢
    cases h1 : slotTree f a b n with
    | none => simp [h1] at h
    | some t =>
      cases h2 : slotsTree f a b k (n + 1) with
      | none => simp [h1, h2] at h
      | some ts' =>
        rw [slotTree_succ_of hP h1, slotsTree_succ_of hP k (n + 1) ts' h2]
        simpa [h1, h2] using h

theorem branchTree_succ_of {f : Nat} (hP : SubMono f) {a : Arena} {b : BranchData} {t : ATrie}
    (h : branchTree f a b = some t) : branchTree (f + 1) a b = some t := by
  rw [branchTree] at h ⊢
  cases hs : slotsTree f a b 16 0 with
  | none => simp [hs] at h
  | some ts => rw [slotsTree_succ_of hP 16 0 ts hs]; simpa [hs] using h

theorem subMono : ∀ f, SubMono f
  | 0 => by intro a i t h; simp [subtreeAt] at h
  | f + 1 => by
    have ih := subMono f
    intro a i t h
    rw [subtreeAt] at h ⊢
    rcases hn : nodesView a i.val with _ | n
    · simp [hn] at h
    · simp only [hn] at h ⊢
      cases n with
      | EmptyRoot s => exact h
      | Leaf s v k => exact h
      | Extension k c s =>
        cases c with
        | Blinded r => exact h
        | Revealed j =>
          simp only at h ⊢
          rcases hj : nodesView a j.val with _ | m
          · simp [hj] at h
          · simp only [hj] at h ⊢
            cases m with
            | Branch b =>
              dsimp only at h ⊢
              cases hb : branchTree f a b with
              | none => simp [hb] at h
              | some tb => rw [branchTree_succ_of ih hb]; simpa [hb] using h
            | _ => simp at h
      | Branch b => exact branchTree_succ_of ih h
      | Subtrie s => exact ih _ _ _ h
      | TakenSubtrie => simp at h
      | Free => simp at h

/-- Fuel monotonicity of `subtreeAt`. -/
theorem subtreeAt_succ {f : Nat} {a : Arena} {i : arena.node_arena.Index} {t : ATrie}
    (h : subtreeAt f a i = some t) : subtreeAt (f + 1) a i = some t := subMono f a i t h

theorem slotTree_succ {f : Nat} {a : Arena} {b : BranchData} {n : Nat} {t : ATrie}
    (h : slotTree f a b n = some t) : slotTree (f + 1) a b n = some t := slotTree_succ_of (subMono f) h

theorem slotsTree_succ {f : Nat} {a : Arena} {b : BranchData} {k n : Nat} {ts : List ATrie}
    (h : slotsTree f a b k n = some ts) : slotsTree (f + 1) a b k n = some ts :=
  slotsTree_succ_of (subMono f) k n ts h

theorem branchTree_succ {f : Nat} {a : Arena} {b : BranchData} {t : ATrie}
    (h : branchTree f a b = some t) : branchTree (f + 1) a b = some t := branchTree_succ_of (subMono f) h

theorem subtreeAt_mono {f f' : Nat} (hf : f ≤ f') {a : Arena} {i : arena.node_arena.Index} {t : ATrie}
    (h : subtreeAt f a i = some t) : subtreeAt f' a i = some t := by
  induction hf with
  | refl => exact h
  | step _ ih => exact subtreeAt_succ ih

theorem slotTree_mono {f f' : Nat} (hf : f ≤ f') {a : Arena} {b : BranchData} {n : Nat} {t : ATrie}
    (h : slotTree f a b n = some t) : slotTree f' a b n = some t := by
  induction hf with
  | refl => exact h
  | step _ ih => exact slotTree_succ ih

theorem slotsTree_mono {f f' : Nat} (hf : f ≤ f') {a : Arena} {b : BranchData} {k n : Nat} {ts : List ATrie}
    (h : slotsTree f a b k n = some ts) : slotsTree f' a b k n = some ts := by
  induction hf with
  | refl => exact h
  | step _ ih => exact slotsTree_succ ih

theorem branchTree_mono {f f' : Nat} (hf : f ≤ f') {a : Arena} {b : BranchData} {t : ATrie}
    (h : branchTree f a b = some t) : branchTree f' a b = some t := by
  induction hf with
  | refl => exact h
  | step _ ih => exact branchTree_succ ih

/-! ## Shapes -/

theorem SameShape.refl (a : Arena) : SameShape a a := ⟨rfl, rfl, rfl, rfl⟩

theorem SameShape.symm {a a' : Arena} (h : SameShape a a') : SameShape a' a :=
  ⟨h.1.symm, h.2.1.symm, h.2.2.1.symm, h.2.2.2.symm⟩

theorem SameShape.trans {a b c : Arena} (h₁ : SameShape a b) (h₂ : SameShape b c) : SameShape a c :=
  ⟨h₂.1.trans h₁.1, h₂.2.1.trans h₁.2.1, h₂.2.2.1.trans h₁.2.2.1, h₂.2.2.2.trans h₁.2.2.2⟩

theorem erase_eq_free {n : Node} (h : erase n = .Free) : n = .Free := by
  cases n <;> simp_all [erase]

theorem SameShape.getElem? {a a' : Arena} (h : SameShape a a') (i : Nat) :
    (a'.nodes.val[i]?).map erase = (a.nodes.val[i]?).map erase := by
  rw [← List.getElem?_map, ← List.getElem?_map, h.1]

theorem isFree_erase (n : Node) : isFree (erase n) = isFree n := by
  cases n <;> rfl

theorem SameShape.nodesView_none {a a' : Arena} (h : SameShape a a') (i : Nat) :
    nodesView a' i = none ↔ nodesView a i = none := by
  have hg := h.getElem? i
  unfold nodesView
  rcases h1 : a'.nodes.val[i]? with _ | x' <;> rcases h2 : a.nodes.val[i]? with _ | x <;>
    simp only [h1, h2, Option.map_none, Option.map_some, reduceCtorEq, Option.some.injEq] at hg ⊢
  have := isFree_erase x'
  rw [hg, isFree_erase] at this
  rw [this]; split <;> simp

theorem SameShape.nodesView_some {a a' : Arena} (h : SameShape a a') {i : Nat} {n' : Node}
    (hn : nodesView a' i = some n') : ∃ n, nodesView a i = some n ∧ erase n' = erase n := by
  have hg := h.getElem? i
  obtain ⟨h1, hf⟩ := spec.nodesView_some.mp hn
  rw [h1] at hg
  rcases h2 : a.nodes.val[i]? with _ | x
  · simp [h2] at hg
  · simp only [h2, Option.map_some, Option.some.injEq] at hg
    refine ⟨x, spec.nodesView_some.mpr ⟨h2, ?_⟩, hg⟩
    rw [← isFree_erase, ← hg, isFree_erase, hf]

theorem slotTree_congr {f : Nat} {a : Arena} {b b' : BranchData} (hc : b'.children = b.children)
    (hm : b'.state_mask = b.state_mask) (n : Nat) : slotTree f a b' n = slotTree f a b n := by
  cases b; cases b'
  simp only at hc hm; subst hc; subst hm
  rw [slotTree, slotTree]; rfl

theorem sameShape_slots {a a' : Arena} (h : SameShape a a') {f : Nat}
    (hs : ∀ i, subtreeAt f a' i = subtreeAt f a i) :
    (∀ b n, slotTree f a' b n = slotTree f a b n) ∧ (∀ b k n, slotsTree f a' b k n = slotsTree f a b k n) ∧
      (∀ b, branchTree f a' b = branchTree f a b) := by
  have hbl : blindedView a' = blindedView a := by
    funext s; unfold blindedView; rw [h.2.2.1, h.2.2.2]
  have h1 : ∀ b n, slotTree f a' b n = slotTree f a b n := by
    intro b n; rw [slotTree, slotTree, hbl]; simp only [hs]
  have h2 : ∀ b k n, slotsTree f a' b k n = slotsTree f a b k n := by
    intro b k
    induction k with
    | zero => intro n; rw [slotsTree, slotsTree]
    | succ k ih => intro n; rw [slotsTree, slotsTree, h1, ih]
  exact ⟨h1, h2, fun b => by rw [branchTree, branchTree, h2]⟩

theorem slotsTree_congr {f : Nat} {a : Arena} {b b' : BranchData} (hc : b'.children = b.children)
    (hm : b'.state_mask = b.state_mask) : ∀ k n, slotsTree f a b' k n = slotsTree f a b k n
  | 0, n => by rw [slotsTree, slotsTree]
  | k + 1, n => by rw [slotsTree, slotsTree, slotTree_congr hc hm, slotsTree_congr hc hm k]

theorem branchTree_congr {f : Nat} {a : Arena} {b b' : BranchData} (hc : b'.children = b.children)
    (hm : b'.state_mask = b.state_mask) : branchTree f a b' = branchTree f a b := by
  rw [branchTree, branchTree, slotsTree_congr hc hm]

theorem sameShape_subtreeAt {a a' : Arena} (h : SameShape a a') : ∀ f i, subtreeAt f a' i = subtreeAt f a i
  | 0, i => by simp [subtreeAt]
  | f + 1, i => by
    have hbr := (sameShape_slots h (sameShape_subtreeAt h f)).2.2
    rw [subtreeAt, subtreeAt]
    rcases hn' : nodesView a' i.val with _ | n'
    · rw [(h.nodesView_none _).mp hn']
    · obtain ⟨n, hn, he⟩ := h.nodesView_some hn'
      rw [hn]
      cases n' <;> cases n <;> simp [erase] at he
      all_goals try rfl
      all_goals try dsimp only
      · rw [hbr, branchTree_congr he.1 he.2]
      · obtain ⟨rfl, rfl⟩ := he
        rename_i k c s1 s2
        cases c with
        | Blinded r => rfl
        | Revealed j =>
          dsimp only
          rcases hj' : nodesView a' j.val with _ | m'
          · rw [(h.nodesView_none _).mp hj']
          · obtain ⟨m, hm, hme⟩ := h.nodesView_some hj'
            rw [hm]
            cases m' <;> cases m <;> simp [erase] at hme
            all_goals try rfl
            dsimp only
            rw [hbr, branchTree_congr hme.1 hme.2]
      · obtain ⟨rfl, rfl⟩ := he; rfl
      · subst he; rfl


theorem erase_branch {b b' : BranchData} (h : erase (.Branch b') = erase (.Branch b)) :
    b'.children = b.children ∧ b'.state_mask = b.state_mask := by
  simp only [erase, arena.nodes.ArenaSparseNode.Branch.injEq] at h
  cases b; cases b'
  simp_all

/-! ### Consequences of `SameShape` -/

theorem SameShape.blindedView_eq {a a' : Arena} (h : SameShape a a') : blindedView a' = blindedView a := by
  funext s; unfold blindedView; rw [h.2.2.1, h.2.2.2]

theorem SameShape.subtreeAt_eq {a a' : Arena} (h : SameShape a a') (f : Nat) (i : arena.node_arena.Index) :
    subtreeAt f a' i = subtreeAt f a i := sameShape_subtreeAt h f i

theorem SameShape.slotTree_eq {a a' : Arena} (h : SameShape a a') (f : Nat) (b : BranchData) (n : Nat) :
    slotTree f a' b n = slotTree f a b n := (sameShape_slots h (sameShape_subtreeAt h f)).1 b n

theorem SameShape.slotsTree_eq {a a' : Arena} (h : SameShape a a') (f : Nat) (b : BranchData) (k n : Nat) :
    slotsTree f a' b k n = slotsTree f a b k n := (sameShape_slots h (sameShape_subtreeAt h f)).2.1 b k n

theorem SameShape.branchTree_eq {a a' : Arena} (h : SameShape a a') (f : Nat) (b : BranchData) :
    branchTree f a' b = branchTree f a b := (sameShape_slots h (sameShape_subtreeAt h f)).2.2 b

/-- The same, with the branch data also changed up to `erase`. -/
theorem SameShape.branchTree_eq' {a a' : Arena} (h : SameShape a a') (f : Nat) {b b' : BranchData}
    (he : erase (.Branch b') = erase (.Branch b)) : branchTree f a' b' = branchTree f a b := by
  obtain ⟨hc, hm⟩ := erase_branch he
  rw [h.branchTree_eq, branchTree_congr hc hm]

theorem SameShape.slotTree_eq' {a a' : Arena} (h : SameShape a a') (f : Nat) {b b' : BranchData}
    (he : erase (.Branch b') = erase (.Branch b)) (n : Nat) : slotTree f a' b' n = slotTree f a b n := by
  obtain ⟨hc, hm⟩ := erase_branch he
  rw [h.slotTree_eq, slotTree_congr hc hm]

theorem SameShape.denotes_iff {a a' : Arena} (h : SameShape a a') (i : arena.node_arena.Index) (t : ATrie) :
    Denotes a' i t ↔ Denotes a i t := by
  unfold Denotes; simp only [h.subtreeAt_eq]

theorem SameShape.wf {a a' : Arena} (hwf : Wf a) (h : SameShape a a') : Wf a' := by
  obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
  have hlen : a'.nodes.val.length = a.nodes.val.length := by
    have := congrArg List.length h.1; simpa using this
  refine ⟨by omega, by rw [h.2.2.1]; exact h2, by rw [h.2.1]; exact h3, ?_, by rw [h.2.2.2]; exact h5, ?_⟩
  · intro i hi
    rw [h.2.1] at hi
    have := h.getElem? i.val
    rw [h4 i hi] at this
    rcases h' : a'.nodes.val[i.val]? with _ | x
    · simp [h'] at this
    · simp only [h', Option.map_some, Option.some.injEq] at this
      rw [erase_eq_free (this.trans (by simp [erase]))]
  · intro s hs; rw [h.2.2.2] at hs; rw [h.2.2.1]; exact h6 s hs

/-- Replacing an occupied node by one with the same shape. -/
theorem sameShape_set (a : Arena) (u : Usize) (n' : Node) {n : Node} (hget : a.nodes.val[u.val]? = some n)
    (he : erase n' = erase n) :
    SameShape a (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u n') a.free a.blinded a.blinded_free) := by
  refine ⟨?_, rfl, rfl, rfl⟩
  simp only [mk_nodes, alloc.vec.Vec.set_val_eq]
  obtain ⟨hl, hx⟩ := List.getElem?_eq_some_iff.mp hget
  rw [List.map_set, he, ← List.map_set, ← hx, List.set_getElem_self]

/-- `arena[idx] = n'` (through `IndexMut`) with `erase n' = erase n` keeps the shape. -/
theorem index_mut_sameShape (a : Arena) (idx : arena.node_arena.Index) {n : Node} {back : Node → Arena}
    (hn : nodesView a idx.val = some n)
    (h : arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx = ok (n, back))
    (n' : Node) (he : erase n' = erase n) : SameShape a (back n') := by
  obtain ⟨hget, hnf⟩ := spec.nodesView_some.mp hn
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hlt : u.val < a.nodes.val.length := by rw [huv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.nodes.val[u.val] = n := by
    have := (List.getElem?_eq_some_iff.mp hget).2; simp only [huv]; exact this
  have heq : arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
      ok (n, fun n' => arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u n') a.free a.blinded a.blinded_free) := by
    unfold arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut
    simp only [hu, bind_ok, index_mut_usize_eq _ _ hlt, hel]
    cases n <;> simp_all [isFree, massert]
  rw [heq] at h
  simp only [ok.injEq, Prod.mk.injEq] at h
  rw [← h.2]
  exact sameShape_set a u n' (by rw [huv]; exact hget) he

/-! ## `BranchChildIter` -/

theorem setBits_length (m : Nat) : (setBits m).length = popcount16 m := rfl

theorem setBits_nodup (m : Nat) : (setBits m).Nodup := List.nodup_range.filter _

theorem mem_setBits {m n : Nat} : n ∈ setBits m ↔ n < 16 ∧ m.testBit n = true := by
  simp [setBits]

theorem setBits_split (m n : Nat) (hn : n ≤ 16) :
    setBits m = (List.range n).filter m.testBit ++
      (List.map (fun x => n + x) (List.range (16 - n))).filter m.testBit := by
  unfold setBits
  conv_lhs => rw [show 16 = n + (16 - n) by omega]
  rw [List.range_add, List.filter_append]

theorem setBits_getElem?_rank {m n : Nat} (hn : n < 16) (hb : m.testBit n = true) :
    (setBits m)[rank m n]? = some n := by
  have hs := setBits_split m n hn.le
  rw [show 16 - n = (15 - n) + 1 by omega, List.range_succ_eq_map] at hs
  rw [hs, List.getElem?_append_right (by simp [rank])]
  simp [rank, List.filter_cons, hb]

theorem rank_lt_length {m n : Nat} (hn : n < 16) (hb : m.testBit n = true) :
    rank m n < (setBits m).length := by
  have := setBits_getElem?_rank hn hb
  exact (List.getElem?_eq_some_iff.mp this).1

/-- The nibble of a set bit is at its rank among the set bits. -/
theorem setBits_getElem_rank {m n : Nat} (hn : n < 16) (hb : m.testBit n = true) :
    (setBits m)[rank m n]'(rank_lt_length hn hb) = n :=
  (List.getElem?_eq_some_iff.mp (setBits_getElem?_rank hn hb)).2

theorem rank_le_rank {m n j : Nat} (h : n ≤ j) : rank m n ≤ rank m j := by
  unfold rank
  rw [show j = n + (j - n) by omega, List.range_add, List.filter_append, List.length_append]
  omega

theorem rank_lt_rank {m n j : Nat} (h : n < j) (hb : m.testBit n = true) : rank m n < rank m j := by
  unfold rank
  rw [show j = n + (j - n) by omega, List.range_add, List.filter_append, List.length_append]
  have : 0 < (((List.range (j - n)).map (fun x => n + x)).filter m.testBit).length := by
    apply List.length_pos_of_mem (a := n)
    simp only [List.mem_filter, List.mem_map, List.mem_range, hb, and_true]
    exact ⟨0, by omega, by omega⟩
  omega

/-- The `k`-th set bit has rank `k`. -/
theorem rank_setBits {m k : Nat} (hk : k < (setBits m).length) : rank m ((setBits m)[k]) = k := by
  have hmem := List.getElem_mem hk
  obtain ⟨h16, hb⟩ := mem_setBits.mp hmem
  have h1 := setBits_getElem?_rank h16 hb
  have h2 : (setBits m)[k]? = some (setBits m)[k] := List.getElem?_eq_getElem hk
  have hlt := rank_lt_length h16 hb
  rw [List.getElem?_eq_getElem hlt] at h1
  simp only [Option.some.injEq] at h1
  exact ((setBits_nodup m).getElem_inj_iff).mp (h1.trans rfl)

theorem eq_of_rank_eq {m n k : Nat} (hn : n < 16) (hb : m.testBit n = true) (hk : k < (setBits m).length)
    (hr : rank m n = k) : n = (setBits m)[k] := by
  have h1 := setBits_getElem?_rank hn hb
  rw [hr, List.getElem?_eq_getElem hk] at h1
  exact (Option.some.inj h1).symm

theorem setBits_length_le (m : Nat) : (setBits m).length ≤ 16 := popcount16_le m

theorem setBits_get_lt {m k : Nat} (hk : k < (setBits m).length) : (setBits m)[k] < 16 :=
  (mem_setBits.mp (List.getElem_mem hk)).1

theorem testBit_setBits_get {m k : Nat} (hk : k < (setBits m).length) : m.testBit ((setBits m)[k]) = true :=
  (mem_setBits.mp (List.getElem_mem hk)).2

theorem rank_setBits_get {m k : Nat} (hk : k < (setBits m).length) : rank m ((setBits m)[k]) = k :=
  rank_setBits hk

theorem rank_lt_of_testBit {m n : Nat} (hn : n < 16) (hb : m.testBit n = true) : rank m n < (setBits m).length :=
  rank_lt_length hn hb

theorem setBits_get_rank {m n : Nat} (hn : n < 16) (hb : m.testBit n = true) : (setBits m)[rank m n]? = some n :=
  setBits_getElem?_rank hn hb

/-- `it` is positioned after the first `k` set bits of the 16-bit mask `m`: it has yielded `k`
items, and the bits left to yield are the set bits of rank `k` or more. -/
def IterAt (it : arena.branch_child_idx.BranchChildIter) (m : Nat) (k : Nat) : Prop :=
  m < 2 ^ 16 ∧ k ≤ (setBits m).length ∧ it.inner.count.val = k ∧
    ∀ n, it.inner.iter.mask.val.testBit n = (decide (n < 16) && m.testBit n && decide (k ≤ rank m n))

theorem IterAt.le {it : arena.branch_child_idx.BranchChildIter} {m k : Nat} (h : IterAt it m k) :
    k ≤ (setBits m).length := h.2.1

theorem IterAt.unique {it : arena.branch_child_idx.BranchChildIter} {m k k' : Nat} (h : IterAt it m k)
    (h' : IterAt it m k') : k = k' := h.2.2.1.symm.trans h'.2.2.1

theorem find_range_eq {p : Nat → Bool} {j : Nat} (hj : p j = true) (hlt : ∀ n < j, p n = false) :
    ∀ N, j < N → (List.range N).find? p = some j
  | 0, h => absurd h (Nat.not_lt_zero _)
  | N + 1, h => by
    rw [List.range_succ, List.find?_append]
    by_cases hN : j < N
    · rw [find_range_eq hj hlt N hN]; rfl
    · have : j = N := by omega
      subst this
      have : (List.range j).find? p = none :=
        List.find?_eq_none.mpr (fun x hx => by simp [hlt x (List.mem_range.mp hx)])
      rw [this]; simp [hj]

/-- `x &&& (x - 1)` clears the lowest set bit. -/
theorem testBit_and_pred {M j : Nat} (hj : M.testBit j = true) (hlow : ∀ n < j, M.testBit n = false)
    (n : Nat) : (M &&& (M - 1)).testBit n = (M.testBit n && decide (n ≠ j)) := by
  have hp : 2 ^ (j + 1) = 2 ^ j * 2 := by rw [Nat.pow_succ]
  have hpos := Nat.one_le_two_pow (n := j)
  have hmod : M % 2 ^ (j + 1) = 2 ^ j := by
    apply Nat.eq_of_testBit_eq; intro i
    rw [Nat.testBit_mod_two_pow, Nat.testBit_two_pow]
    by_cases hi : i < j + 1
    · by_cases hij : i = j
      · subst hij; simp [hj]
      · have : i < j := by omega
        simp [hlow i this, Ne.symm hij]
    · simp [hi]; omega
  have hdm := Nat.div_add_mod M (2 ^ (j + 1))
  rw [hmod] at hdm
  generalize hq : M / 2 ^ (j + 1) = q at hdm
  have hM1 : M - 1 = 2 ^ (j + 1) * q + (2 ^ j - 1) := by omega
  rw [Nat.testBit_and]
  by_cases hn : n < j
  · simp [hlow n hn]
  · rw [hM1, Nat.testBit_two_pow_mul_add _ (by omega)]
    by_cases hnj : n = j
    · subst hnj; simp [Nat.testBit_two_pow_sub_one]
    · have h1 : ¬ n < j + 1 := by omega
      have hMn : M.testBit n = q.testBit (n - (j + 1)) := by
        rw [← hdm, Nat.testBit_two_pow_mul_add _ (by omega)]; simp [h1]
      simp [h1, hMn, hnj]

theorem u16OfNat_val (x : Nat) (h : x < 2 ^ 16) : (u16OfNat x h).val = x := by
  unfold u16OfNat; simp only [UScalar.val]; simp; omega

theorem u8OfNat_val (x : Nat) (h : x < 2 ^ 8) : (u8OfNat x h).val = x := by
  unfold u8OfNat; simp only [UScalar.val]; simp; omega

theorem iter_new_spec (mask : alloy_trie.mask.TrieMask) :
    ∃ it, arena.branch_child_idx.BranchChildIter.new mask = ok it ∧ IterAt it mask.bits.val 0 := by
  have hm : mask.bits.val < 2 ^ 16 := by have := mask.bits.hBounds; simpa [U16.numBits] using this
  refine ⟨{ inner := { iter := ⟨mask.bits⟩, count := 0#usize } }, by simp [arena.branch_child_idx.BranchChildIter.new, alloy_trie.mask.TrieMask.iter, core.iter.traits.iterator.Iterator.enumerate.trait_default, core.iter.traits.iterator.Iterator.enumerate.default], hm, Nat.zero_le _, by simp, ?_⟩
  intro n
  simp only [alloy_trie.mask.TrieMask.iter, Nat.zero_le, decide_true, Bool.and_true]
  by_cases hn : n < 16
  · simp [hn]
  · have : mask.bits.val.testBit n = false :=
      Nat.testBit_lt_two_pow (lt_of_lt_of_le hm (Nat.pow_le_pow_right (by omega) (by omega)))
    simp [hn, this]

theorem iter_next_some {it : arena.branch_child_idx.BranchChildIter} {m k : Nat} (h : IterAt it m k)
    (hk : k < (setBits m).length) :
    ∃ d nib it', arena.branch_child_idx.BranchChildIter.Insts.CoreIterTraitsIteratorIteratorPairBranchChildIdxU8.next it =
        ok (some (d, nib), it') ∧
      d.val = k ∧ nib.val = (setBits m)[k] ∧ IterAt it' m (k + 1) := by
  obtain ⟨hm, hkl, hc, hM⟩ := h
  have hjmem := List.getElem_mem hk
  obtain ⟨hj16, hjb⟩ := mem_setBits.mp hjmem
  have hrj := rank_setBits hk
  generalize hjdef : (setBits m)[k] = j at hj16 hjb hrj
  generalize hMdef : it.inner.iter.mask.val = M at hM
  have hMj : M.testBit j = true := by rw [hM]; simp [hj16, hjb, hrj]
  have hlow : ∀ n < j, M.testBit n = false := by
    intro n hn; rw [hM]
    by_cases hb : m.testBit n = true
    · have := rank_lt_rank hn hb; simp [hb]; omega
    · simp [hb]
  have hne : M ≠ 0 := by intro h0; rw [h0] at hMj; simp at hMj
  have hlowest : lowestBit M = j := by
    unfold lowestBit; rw [find_range_eq hMj hlow 16 hj16]; rfl
  have hMlt : M < 2 ^ 16 := by rw [← hMdef]; have := it.inner.iter.mask.hBounds; simpa [U16.numBits] using this
  obtain ⟨c', hc', hc'v⟩ := spec_to_ok (UScalar.add_spec (x := it.inner.count) (y := 1#usize) (by
    have h16 : k < 16 := by have := popcount16_le m; rw [setBits_length] at hk; omega
    have : 2 ^ 32 ≤ 2 ^ System.Platform.numBits :=
      Nat.pow_le_pow_right (by omega) (by rcases System.Platform.numBits_eq with h | h <;> omega)
    simp [UScalar.max]; omega))
  have hnext : arena.branch_child_idx.BranchChildIter.Insts.CoreIterTraitsIteratorIteratorPairBranchChildIdxU8.next it =
      ok (some (UScalar.cast .U8 it.inner.count, u8OfNat (lowestBit M) (by have := lowestBit_lt M; omega)),
        { inner := { iter := ⟨u16OfNat (M &&& (M - 1)) (lt_of_le_of_lt Nat.and_le_left hMlt)⟩, count := c' } }) := by
    simp [arena.branch_child_idx.BranchChildIter.Insts.CoreIterTraitsIteratorIteratorPairBranchChildIdxU8.next,
      core.iter.adapters.enumerate.IteratorEnumerate.next,
      alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.next, hMdef, hne, hc',
      arena.branch_child_idx.IteratorBranchChildIterPairBranchChildIdxU8.next.closure.Insts.CoreOpsFunctionFnOnceTuplePairUsizeU8PairBranchChildIdxU8.call_once, lift]
  refine ⟨_, _, _, hnext, ?_, ?_, ?_⟩
  · have h16 : k < 16 := by have := popcount16_le m; rw [setBits_length] at hk; omega
    rw [UScalar.cast_val_eq, hc]; simp; omega
  · rw [u8OfNat_val, hlowest]
  · refine ⟨hm, by omega, by rw [hc'v, hc]; simp, ?_⟩
    intro n
    simp only [u16OfNat_val]
    rw [testBit_and_pred hMj hlow, hM]
    by_cases hn : n < 16
    · by_cases hb : m.testBit n = true
      · by_cases hr : rank m n = k
        · have : n = j := by rw [← hjdef]; exact eq_of_rank_eq hn hb hk hr
          subst this; simp [hr, hrj]
        · have hnj : n ≠ j := fun e => hr (e ▸ hrj)
          simp [hn, hb, hnj]; omega
      · simp [hb]
    · simp [hn]

theorem iter_next_none {it : arena.branch_child_idx.BranchChildIter} {m k : Nat} (h : IterAt it m k)
    (hk : (setBits m).length ≤ k) :
    ∃ it', arena.branch_child_idx.BranchChildIter.Insts.CoreIterTraitsIteratorIteratorPairBranchChildIdxU8.next it =
      ok (none, it') := by
  obtain ⟨hm, hkl, hc, hM⟩ := h
  have hz : it.inner.iter.mask.val = 0 := by
    apply Nat.eq_of_testBit_eq; intro n; rw [hM, Nat.zero_testBit]
    by_cases hn : n < 16
    · by_cases hb : m.testBit n = true
      · have := rank_lt_length hn hb; simp [hn, hb]; omega
      · simp [hb]
    · simp [hn]
  exact ⟨{ inner := { iter := it.inner.iter, count := it.inner.count } }, by simp [arena.branch_child_idx.BranchChildIter.Insts.CoreIterTraitsIteratorIteratorPairBranchChildIdxU8.next,
      core.iter.adapters.enumerate.IteratorEnumerate.next,
      alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.next, hz]⟩


/-! ## Encoders against the abstract trie -/

section encoders
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

theorem toBytes_append (l l' : List U8) : model.toBytes (l ++ l') = model.toBytes l ++ model.toBytes l' := by
  apply ByteArray.ext
  simp [model.toBytes, ByteArray.data_append]

theorem toBytes_rlpNodeFromRlp (e : ByteArray) :
    model.toBytes (model.rlpNodeFromRlp (model.ofBytes e)).bytes = abstract.refOf e := by
  unfold model.rlpNodeFromRlp abstract.refOf
  by_cases hs : e.size < 32
  · have hl : (model.ofBytes e).length < 32 := by rw [model.ofBytes_length]; exact hs
    simp only [hl, hs, _root_.dite_true, ite_true, toBytes_ofBytes]
  · have hl : ¬ (model.ofBytes e).length < 32 := by rw [model.ofBytes_length]; exact hs
    simp only [hl, hs, _root_.dite_false, ite_false, toBytes_ofBytes]
    rw [show ∀ l : List U8, (160#u8 :: l) = [160#u8] ++ l from fun _ => rfl, toBytes_append, toBytes_ofBytes]
    rfl

/-- (a) `LeafNodeRef::rlp` into a cleared buffer gives the reference of the abstract leaf. -/
theorem leaf_rlp_ref (k : nybbles.nibbles.Nibbles) (v : alloc.vec.Vec U8) (hv : v.val.length < 2 ^ 30) :
    ∃ r buf, alloy_trie.nodes.leaf.LeafNodeRef.rlp { key := k, value := alloc.vec.Vec.deref v }
        (alloc.vec.Vec.new U8) = ok (r, buf) ∧
      (ATrie.leaf k.nibbles (model.toBytes v.val)).ref = .ok (model.toBytes r.bytes) := by
  obtain ⟨e, he, hle⟩ := leaf_encode_ok k v.val hv
  have hlen : (model.ofBytes e).length ≤ Usize.max := by
    rw [model.ofBytes_length]; have := usize_max_ge; omega
  refine ⟨model.rlpNodeFromRlp (model.ofBytes e), alloc.vec.Vec.from (model.ofBytes e) hlen, ?_, ?_⟩
  · have hd : (alloc.vec.Vec.deref v).val = v.val := by
      simp [alloc.vec.Vec.deref, alloc.vec.Vec.val]
    simp only [alloy_trie.nodes.leaf.LeafNodeRef.rlp, hd, leafEncoding_eq k v.val e he]
    exact rlpInto_cleared _ hlen
  · have hl : abstract.leafEnc k.nibbles (model.toBytes v.val) = .ok e := by
      unfold abstract.leafEnc; unfold unencoded at he; exact he
    simp only [ATrie.ref, hl, toBytes_rlpNodeFromRlp]
    rfl

/-- (b) `ExtensionNodeRef::rlp` into a cleared buffer, over a child whose reference is `c`. -/
theorem ext_rlp_ref (k : nybbles.nibbles.Nibbles) (c : RlpNode) (t : ATrie)
    (ht : t.ref = .ok (model.toBytes c.bytes)) (hc : c.bytes.length ≤ Usize.max) :
    ∃ r buf, alloy_trie.nodes.extension.ExtensionNodeRef.rlp { key := k, child := Slice.from c.bytes hc }
        (alloc.vec.Vec.new U8) = ok (r, buf) ∧
      (ATrie.ext k.nibbles t).ref = .ok (model.toBytes r.bytes) := by
  have hp := size_hp k.nibbles false
  have hk := k.length_le
  have hcl := c.length_le
  have hcs := toBytes_size c.bytes
  obtain ⟨ep, hep, hle⟩ := encode_bytes_small (nibbleListToCompact k.nibbles false) (by omega)
  have hb : encodeBytes (nibbleListToCompact k.nibbles false) = .ok ep := by
    rw [encode] at hep; exact hep
  have hpay : (ep ++ model.toBytes c.bytes).size < 2 ^ 64 := by simp; omega
  obtain ⟨pre, hpre⟩ := lengthPrefix_ok .list _ hpay
  have hpre_le := (lengthPrefix_size_le _ _ _ hpre).1
  have hpre' : lengthPrefix .list (ep.size + (model.toBytes c.bytes).size) = .ok pre := by
    simpa using hpre
  have hext : model.extensionEncoding k c.bytes = some (model.ofBytes (pre ++ (ep ++ model.toBytes c.bytes))) := by
    simp [model.extensionEncoding, hb, hpre', Bind.bind, Except.bind, Pure.pure, Except.pure]
  have hlen : (model.ofBytes (pre ++ (ep ++ model.toBytes c.bytes))).length ≤ Usize.max := by
    rw [model.ofBytes_length]; have := usize_max_ge; simp; omega
  refine ⟨model.rlpNodeFromRlp (model.ofBytes (pre ++ (ep ++ model.toBytes c.bytes))), alloc.vec.Vec.from _ hlen, ?_, ?_⟩
  · simp only [alloy_trie.nodes.extension.ExtensionNodeRef.rlp, Slice.from_val, hext]
    exact rlpInto_cleared _ hlen
  · have he : abstract.extEnc k.nibbles (model.toBytes c.bytes) = .ok (pre ++ (ep ++ model.toBytes c.bytes)) := by
      simp [abstract.extEnc, abstract.listEnc, hb, hpre', Bind.bind, Except.bind, Pure.pure, Except.pure]
    simp only [ATrie.ref, ht, toBytes_rlpNodeFromRlp]
    simp [Bind.bind, Except.bind, he, Functor.map, Except.map]

theorem rank_succ (m i : Nat) : rank m (i + 1) = rank m i + (if m.testBit i then 1 else 0) := by
  unfold rank
  rw [List.range_succ, List.filter_append, List.length_append]
  by_cases h : m.testBit i = true <;> simp [h]

theorem branchSlots_length_le (m : Nat) : ∀ (d i : Nat) (L : List (List U8)), (∀ x ∈ L, x.length ≤ 33) →
    (model.branchSlots m d i L).flatten.length ≤ 33 * d
  | 0, _, _, _ => by simp [model.branchSlots]
  | d + 1, i, L, hL => by
    unfold model.branchSlots
    split
    · have h1 : (L.headD []).length ≤ 33 := by
        cases L with
        | nil => simp
        | cons x xs => exact hL x (by simp)
      have h2 := branchSlots_length_le m d (i + 1) L.tail (fun x hx => hL x (List.mem_of_mem_tail hx))
      simp only [List.flatten_cons, List.length_append]; omega
    · have h2 := branchSlots_length_le m d (i + 1) L hL
      simp only [List.flatten_cons, List.length_append, List.length_cons, List.length_nil]; omega

theorem refsOf_drop (m : Nat) (cs : List RlpNode) (ts : List ATrie) (hts : ts.length = 16)
    (hset : ∀ n < 16, m.testBit n = true →
      ∃ t c, ts[n]? = some t ∧ cs[rank m n]? = some c ∧ t.ref = .ok (model.toBytes c.bytes))
    (hunset : ∀ n < 16, m.testBit n = false → ts[n]? = some .empty) :
    ∀ d i, i + d = 16 → abstract.refsOf (ts.drop i) =
      .ok (model.toBytes (model.branchSlots m d i ((cs.drop (rank m i)).map (·.bytes))).flatten)
  | 0, i, h => by
    have : ts.drop i = [] := List.drop_eq_nil_of_le (by omega)
    rw [this, abstract.refsOf]; rfl
  | d + 1, i, h => by
    have hi : i < ts.length := by omega
    rw [List.drop_eq_getElem_cons hi, abstract.refsOf]
    have ih := refsOf_drop m cs ts hts hset hunset d (i + 1) (by omega)
    rw [ih, model.branchSlots]
    by_cases hb : m.testBit i = true
    · obtain ⟨t, c, ht, hc, hr⟩ := hset i (by omega) hb
      have ht' : ts[i] = t := by rw [List.getElem?_eq_getElem hi] at ht; exact Option.some.inj ht
      have hcd : cs.drop (rank m i) = c :: cs.drop (rank m i + 1) := by
        have hlt := (List.getElem?_eq_some_iff.mp hc).1
        rw [List.drop_eq_getElem_cons hlt]
        rw [List.getElem?_eq_getElem hlt] at hc
        rw [Option.some.inj hc]
      simp only [hb, ite_true, rank_succ, hcd, ht', hr, List.map_cons, List.headD_cons, List.tail_cons,
        List.flatten_cons, toBytes_append]
      rfl
    · have hb' : m.testBit i = false := by simpa using hb
      have ht := hunset i (by omega) hb'
      have ht' : ts[i] = .empty := by rw [List.getElem?_eq_getElem hi] at ht; exact Option.some.inj ht
      simp only [hb', Bool.false_eq_true, ite_false, rank_succ, Nat.add_zero, ht', List.flatten_cons,
        toBytes_append]
      rfl

/-- (c) `BranchNodeRef::rlp` into a cleared buffer, over the references of the set slots, gives the
reference of the abstract branch. -/
theorem branch_rlp_ref (sm : alloy_trie.mask.TrieMask) (m : Nat) (hm : sm.bits.val = m)
    (cs : List RlpNode) (hcs : cs.length = popcount16 m) (hcl : cs.length ≤ Usize.max)
    (ts : List ATrie) (hts : ts.length = 16)
    (hset : ∀ n < 16, m.testBit n = true →
      ∃ t c, ts[n]? = some t ∧ cs[rank m n]? = some c ∧ t.ref = .ok (model.toBytes c.bytes))
    (hunset : ∀ n < 16, m.testBit n = false → ts[n]? = some .empty) :
    ∃ r buf, alloy_trie.nodes.branch.BranchNodeRef.rlp { stack := Slice.from cs hcl, state_mask := sm }
        (alloc.vec.Vec.new U8) = ok (r, buf) ∧
      (ATrie.branch ts).ref = .ok (model.toBytes r.bytes) := by
  have hrefs := refsOf_drop m cs ts hts hset hunset 16 0 rfl
  simp only [List.drop_zero, show rank m 0 = 0 from rfl] at hrefs
  generalize hsl : model.branchSlots m 16 0 (cs.map (·.bytes)) = slots at hrefs
  have hsz : slots.flatten.length ≤ 33 * 16 := by
    rw [← hsl]; apply branchSlots_length_le
    intro x hx; simp only [List.mem_map] at hx; obtain ⟨c, _, rfl⟩ := hx; exact c.length_le
  have h80 : (⟨#[0x80]⟩ : ByteArray).size = 1 := rfl
  have hpay : (model.toBytes slots.flatten ++ ⟨#[0x80]⟩).size < 2 ^ 64 := by
    rw [ByteArray.size_append, toBytes_size, h80]; omega
  obtain ⟨pre, hpre⟩ := lengthPrefix_ok .list _ hpay
  have hpre_le := (lengthPrefix_size_le _ _ _ hpre).1
  rw [ByteArray.size_append] at hpre
  have hEnc : abstract.branchEnc (model.toBytes slots.flatten) =
      .ok (pre ++ (model.toBytes slots.flatten ++ ⟨#[0x80]⟩)) := by
    simp [abstract.branchEnc, abstract.listEnc, hpre, Bind.bind, Except.bind, Pure.pure, Except.pure]
  have hlen : (model.ofBytes (pre ++ (model.toBytes slots.flatten ++ ⟨#[0x80]⟩))).length ≤ Usize.max := by
    rw [model.ofBytes_length]; have := usize_max_ge
    rw [ByteArray.size_append, ByteArray.size_append, toBytes_size, h80]; omega
  refine ⟨model.rlpNodeFromRlp (model.ofBytes (pre ++ (model.toBytes slots.flatten ++ ⟨#[0x80]⟩))), alloc.vec.Vec.from _ hlen, ?_, ?_⟩
  · have hk : popcount16 sm.bits.val ≤ cs.length := by rw [hm, hcs]
    simp only [alloy_trie.nodes.branch.BranchNodeRef.rlp, Slice.from_val, hk, ite_true, hm, ← hcs,
      Nat.sub_self, List.drop_zero, hsl, model.branchEncoding, hEnc, le_refl]
    exact rlpInto_cleared _ hlen
  · simp only [ATrie.ref, hrefs, toBytes_rlpNodeFromRlp]
    simp [Bind.bind, Except.bind, hEnc, Functor.map, Except.map]

/-- (d) What a non-empty node caches is its reference. -/
theorem cachedRef_of_ref {t : ATrie} (hne : t ≠ .empty) {r : RlpNode} (h : t.ref = .ok (model.toBytes r.bytes)) :
    cachedRef t = some r.bytes := by
  cases t with
  | empty => exact absurd rfl hne
  | _ => simp only [cachedRef, h, ofBytes_toBytes]

/-- (d) The empty trie caches `RlpNode::word_rlp(&EMPTY_ROOT_HASH)`. -/
theorem cachedRef_empty :
    ∃ h w, alloy_trie.EMPTY_ROOT_HASH = ok h ∧ alloy_trie.nodes.rlp.RlpNode.word_rlp h = ok w ∧
      cachedRef .empty = some w.bytes :=
  ⟨_, _, rfl, rfl, rfl⟩

end encoders


/-! ## The branch mask helpers do not panic -/

/-- What `hash_mask_bit`, `has_blinded_branch` and `node_tree_mask_bit` need of a revealed child
`i`: it is occupied; a branch is cached; an extension over a revealed child points to a branch; a
subtrie's root is (recursively) ready in the subtrie's arena. -/
inductive ChildReady : Arena → arena.node_arena.Index → Prop
  | emptyRoot {a i s} : nodesView a i.val = some (.EmptyRoot s) → ChildReady a i
  | leaf {a i s v k} : nodesView a i.val = some (.Leaf s v k) → ChildReady a i
  | extBlinded {a i k r s} : nodesView a i.val = some (.Extension k (.Blinded r) s) → ChildReady a i
  | extRevealed {a i k j s b} : nodesView a i.val = some (.Extension k (.Revealed j) s) →
      nodesView a j.val = some (.Branch b) → ChildReady a i
  | branch {a i b r ep} : nodesView a i.val = some (.Branch b) → b.state = .Cached r ep → ChildReady a i
  | subtrie {a i s} : nodesView a i.val = some (.Subtrie s) → ChildReady s.arena s.root → ChildReady a i
  | taken {a i} : nodesView a i.val = some .TakenSubtrie → ChildReady a i

/-- Every child of `b` is ready: one child per set bit, and every revealed child is ready. -/
def ChildrenReady (a : Arena) (b : BranchData) : Prop :=
  (childrenOf b).length = popcount16 (maskOf b) ∧ ∀ c ∈ childrenOf b, c.val < TAG → ChildReady a c

theorem ChildReady.ok {a : Arena} {i : arena.node_arena.Index} (h : ChildReady a i) :
    ∃ n, nodesView a i.val = some n ∧ (∃ x, arena.nodes.ArenaSparseNode.hash_mask_bit n = ok x) ∧
      (∃ x, arena.has_blinded_branch a i = ok x) ∧ (∃ x, arena.node_tree_mask_bit a i = ok x) := by
  induction h with
  | emptyRoot hn =>
    refine ⟨_, hn, ?_, ?_, ?_⟩
    · rw [arena.nodes.ArenaSparseNode.hash_mask_bit]; simp
    · rw [arena.has_blinded_branch, index_spec _ _ _ hn]; simp
    · rw [arena.node_tree_mask_bit, index_spec _ _ _ hn]; simp
  | leaf hn =>
    refine ⟨_, hn, ?_, ?_, ?_⟩
    · rw [arena.nodes.ArenaSparseNode.hash_mask_bit]; simp
    · rw [arena.has_blinded_branch, index_spec _ _ _ hn]; simp
    · rw [arena.node_tree_mask_bit, index_spec _ _ _ hn]; simp
  | extBlinded hn =>
    refine ⟨_, hn, ?_, ?_, ?_⟩
    · rw [arena.nodes.ArenaSparseNode.hash_mask_bit]; simp
    · rw [arena.has_blinded_branch, index_spec _ _ _ hn]; simp
    · rw [arena.node_tree_mask_bit, index_spec _ _ _ hn]; simp
  | extRevealed hn hj =>
    refine ⟨_, hn, ?_, ?_, ?_⟩
    · rw [arena.nodes.ArenaSparseNode.hash_mask_bit]; simp
    · rw [arena.has_blinded_branch, index_spec _ _ _ hn]; simp
    · rw [arena.node_tree_mask_bit, index_spec _ _ _ hn]
      simp [index_spec _ _ _ hj, arena.nodes.ArenaSparseNode.branch_ref,
        reth_trie_common.trie.BranchNodeMasks.is_empty]
  | branch hn hs =>
    refine ⟨_, hn, ?_, ?_, ?_⟩
    · rw [arena.nodes.ArenaSparseNode.hash_mask_bit]
      simp [hs, arena.nodes.ArenaSparseNodeState.cached_rlp_node, core.option.Option.expect, Result.ofOption,
        alloy_trie.nodes.rlp.RlpNode.is_hash]
    · rw [arena.has_blinded_branch, index_spec _ _ _ hn]; simp
    · rw [arena.node_tree_mask_bit, index_spec _ _ _ hn]; simp [reth_trie_common.trie.BranchNodeMasks.is_empty]
  | subtrie hn _ ih =>
    obtain ⟨n, hn', ⟨x1, h1⟩, ⟨x2, h2⟩, ⟨x3, h3⟩⟩ := ih
    refine ⟨_, hn, ?_, ?_, ?_⟩
    · rw [arena.nodes.ArenaSparseNode.hash_mask_bit]; simp [index_spec _ _ _ hn', h1]
    · rw [arena.has_blinded_branch, index_spec _ _ _ hn]; simp [h2]
    · rw [arena.node_tree_mask_bit, index_spec _ _ _ hn]; simp [h3]
  | taken hn =>
    refine ⟨_, hn, ?_, ?_, ?_⟩
    · rw [arena.nodes.ArenaSparseNode.hash_mask_bit]; simp
    · rw [arena.has_blinded_branch, index_spec _ _ _ hn]; simp
    · rw [arena.node_tree_mask_bit, index_spec _ _ _ hn]; simp

theorem smallvec_index_eq (sv : smallvec.SmallVec (Array arena.node_arena.BranchChild 16#usize) arena.node_arena.BranchChild)
    (d : U8) (hd : d.val < sv.items.val.length) :
    smallvec.SmallVec.Insts.CoreOpsIndexIndexBranchChildIdxClause0_Item.index
      (Array.Insts.SmallvecArray arena.node_arena.BranchChild 16#usize) sv d = ok (sv.items.val[d.val]) := by
  have hc : (UScalar.cast .Usize d).val = d.val := by
    rw [UScalar.cast_val_eq]; apply Nat.mod_eq_of_lt
    have := d.hBounds
    have : 2 ^ 32 ≤ 2 ^ UScalarTy.Usize.numBits :=
      Nat.pow_le_pow_right (by omega) (by rcases System.Platform.numBits_eq with h | h <;> simp [h])
    simp [U8.numBits] at *
    all_goals omega
  simp [smallvec.SmallVec.Insts.CoreOpsIndexIndexBranchChildIdxClause0_Item.index, smallvec.SmallVec.as_slice,
    arena.branch_child_idx.BranchChildIdx.get, Slice.index_usize, hc, hd]

theorem get_branch_masks_ok (a : Arena) (b : BranchData) (h : ChildrenReady a b) :
    ∃ masks, arena.ArenaParallelSparseTrie.get_branch_masks a b = ok masks := by
  obtain ⟨it, hit, hat⟩ := iter_new_spec b.state_mask
  have hspec := loop.spec_decr_nat
    (measure := fun x : arena.branch_child_idx.BranchChildIter × reth_trie_common.trie.BranchNodeMasks ×
      reth_trie_common.trie.BranchNodeMasks => 17 - x.1.inner.count.val)
    (inv := fun x => ∃ k, IterAt x.1 (maskOf b) k) (post := fun _ => True)
    (body := fun x => arena.ArenaParallelSparseTrie.get_branch_masks_loop.body a b.children x.1 x.2.1 x.2.2)
    (it, b.branch_masks, ⟨zeroMask, zeroMask⟩) ?_ ⟨0, hat⟩
  · obtain ⟨v, hv, _⟩ := spec_to_ok hspec
    refine ⟨v, ?_⟩
    unfold arena.ArenaParallelSparseTrie.get_branch_masks arena.ArenaParallelSparseTrie.get_branch_masks_loop
    simp only [reth_trie_common.trie.BranchNodeMasks.Insts.CoreDefaultDefault.default, bind_ok, hit]
    exact hv
  · rintro ⟨iter1, bnm1, masks1⟩ ⟨k, hk⟩
    dsimp only at hk ⊢
    by_cases hlt : k < (setBits (maskOf b)).length
    · obtain ⟨d, nib, it', hnext, hd, hnib, hat'⟩ := iter_next_some hk hlt
      have hkc : k < (childrenOf b).length := by rw [h.1]; exact hlt
      have hidx := smallvec_index_eq b.children d (by rw [hd]; exact hkc)
      have hnib16 : nib.val < 16 := by
        rw [hnib]; exact (mem_setBits.mp (List.getElem_mem hlt)).1
      have hcount' : it'.inner.count.val = k + 1 := hat'.2.2.1
      have hcount : iter1.inner.count.val = k := hk.2.2.1
      have hmeas : 17 - (k + 1) < 17 - k := by
        have := hat'.le; rw [setBits_length] at this; have := popcount16_le (maskOf b); omega
      have hpost : ∀ m' : reth_trie_common.trie.BranchNodeMasks,
          (∃ k', IterAt it' (maskOf b) k') ∧ 17 - it'.inner.count.val < 17 - iter1.inner.count.val :=
        fun _ => ⟨⟨k + 1, hat'⟩, by rw [hcount', hcount]; exact hmeas⟩
      simp only [hd] at hidx
      generalize hc : b.children.items.val[k] = c at hidx
      have hcmem : c ∈ childrenOf b := by rw [← hc]; exact List.getElem_mem _
      have hset : ∀ (masks : reth_trie_common.trie.BranchNodeMasks) (hb tb : Bool),
          ∃ m', reth_trie_common.trie.BranchNodeMasks.set_child_bits masks nib hb tb = ok m' := by
        intro masks hb tb; simp [reth_trie_common.trie.BranchNodeMasks.set_child_bits, hnib16]
      have hbit : ∀ (tm : alloy_trie.mask.TrieMask), alloy_trie.mask.TrieMask.is_bit_set tm nib =
          ok (tm.bits.val.testBit nib.val) := by
        intro tm; simp [alloy_trie.mask.TrieMask.is_bit_set, hnib16]
      by_cases htag : TAG ≤ c.val
      · obtain ⟨m', hm'⟩ := hset masks1 (bnm1.hash_mask.bits.val.testBit nib.val)
          (bnm1.tree_mask.bits.val.testBit nib.val)
        have hbody : arena.ArenaParallelSparseTrie.get_branch_masks_loop.body a b.children iter1 bnm1 masks1 =
            ok (.cont (it', bnm1, m')) := by
          simp [arena.ArenaParallelSparseTrie.get_branch_masks_loop.body, hnext, hidx, revealed_index_spec, htag,
            hbit, hm']
        rw [hbody, spec_ok]; exact hpost m'
      · obtain ⟨n, hn, ⟨x1, h1⟩, ⟨x2, h2⟩, ⟨x3, h3⟩⟩ := (h.2 c hcmem (by omega)).ok
        have hidxn := index_spec _ _ _ hn
        cases x2
        · obtain ⟨m', hm'⟩ := hset masks1 x1 x3
          have hbody : arena.ArenaParallelSparseTrie.get_branch_masks_loop.body a b.children iter1 bnm1 masks1 =
              ok (.cont (it', bnm1, m')) := by
            simp [arena.ArenaParallelSparseTrie.get_branch_masks_loop.body, hnext, hidx, revealed_index_spec, htag,
              hidxn, h1, h2, h3, hm']
          rw [hbody, spec_ok]; exact hpost m'
        · obtain ⟨m', hm'⟩ := hset masks1 x1 (bnm1.tree_mask.bits.val.testBit nib.val)
          have hbody : arena.ArenaParallelSparseTrie.get_branch_masks_loop.body a b.children iter1 bnm1 masks1 =
              ok (.cont (it', bnm1, m')) := by
            simp [arena.ArenaParallelSparseTrie.get_branch_masks_loop.body, hnext, hidx, revealed_index_spec, htag,
              hidxn, h1, h2, hbit, hm']
          rw [hbody, spec_ok]; exact hpost m'
    · obtain ⟨it', hnext⟩ := iter_next_none hk (by omega)
      have hbody : arena.ArenaParallelSparseTrie.get_branch_masks_loop.body a b.children iter1 bnm1 masks1 =
          ok (.done masks1) := by
        simp [arena.ArenaParallelSparseTrie.get_branch_masks_loop.body, hnext]
      rw [hbody, spec_ok]; trivial


/-- What `cached_hash` needs of a revealed child: a cached branch, extension or leaf, or a subtrie whose
root is (recursively) such a node. -/
inductive HashReady : Arena → arena.node_arena.Index → Prop
  | branch {a i b r ep} : nodesView a i.val = some (.Branch b) → b.state = .Cached r ep → HashReady a i
  | ext {a i k c r ep} : nodesView a i.val = some (.Extension k c (.Cached r ep)) → HashReady a i
  | leaf {a i v k r ep} : nodesView a i.val = some (.Leaf (.Cached r ep) v k) → HashReady a i
  | subtrie {a i s} : nodesView a i.val = some (.Subtrie s) → HashReady s.arena s.root → HashReady a i

theorem HashReady.ok {a : Arena} {i : arena.node_arena.Index} (h : HashReady a i) :
    ∃ n, nodesView a i.val = some n ∧ ∃ x, arena.nodes.ArenaSparseNode.cached_hash n = ok x := by
  induction h with
  | branch hn hs =>
    refine ⟨_, hn, ?_⟩
    rw [arena.nodes.ArenaSparseNode.cached_hash]
    simp only [hs, arena.nodes.ArenaSparseNodeState.cached_rlp_node, core.option.Option.expect, Result.ofOption,
      bind_ok, alloy_trie.nodes.rlp.RlpNode.as_hash]
    split <;> simp [core.option.Option.unwrap_or_else,
      arena.nodes.ArenaSparseNode.cached_hash.closure.Insts.CoreOpsFunctionFnOnceTupleFixedBytes32.call_once,
      alloy_trie.nodes.rlp.RlpNode.as_slice, alloy_primitives.utils.keccak256,
      Shared0T.Insts.CoreConvertAsRef.as_ref, Slice.Insts.CoreConvertAsRefSlice.as_ref]
  | ext hn =>
    refine ⟨_, hn, ?_⟩
    rw [arena.nodes.ArenaSparseNode.cached_hash]
    simp only [arena.nodes.ArenaSparseNodeState.cached_rlp_node, core.option.Option.expect, Result.ofOption,
      bind_ok, alloy_trie.nodes.rlp.RlpNode.as_hash]
    split <;> simp [core.option.Option.unwrap_or_else,
      arena.nodes.ArenaSparseNode.cached_hash.closure.Insts.CoreOpsFunctionFnOnceTupleFixedBytes32.call_once,
      alloy_trie.nodes.rlp.RlpNode.as_slice, alloy_primitives.utils.keccak256,
      Shared0T.Insts.CoreConvertAsRef.as_ref, Slice.Insts.CoreConvertAsRefSlice.as_ref]
  | leaf hn =>
    refine ⟨_, hn, ?_⟩
    rw [arena.nodes.ArenaSparseNode.cached_hash]
    simp only [arena.nodes.ArenaSparseNodeState.cached_rlp_node, core.option.Option.expect, Result.ofOption,
      bind_ok, alloy_trie.nodes.rlp.RlpNode.as_hash]
    split <;> simp [core.option.Option.unwrap_or_else,
      arena.nodes.ArenaSparseNode.cached_hash.closure.Insts.CoreOpsFunctionFnOnceTupleFixedBytes32.call_once,
      alloy_trie.nodes.rlp.RlpNode.as_slice, alloy_primitives.utils.keccak256,
      Shared0T.Insts.CoreConvertAsRef.as_ref, Slice.Insts.CoreConvertAsRefSlice.as_ref]
  | subtrie hn _ ih =>
    obtain ⟨n, hn', x, hx⟩ := ih
    refine ⟨_, hn, ?_⟩
    rw [arena.nodes.ArenaSparseNode.cached_hash]; simp [index_spec _ _ _ hn', hx]

/-- What `branch_node_compact` needs: one child per set bit, and every child whose nibble is set in the
hash mask is either revealed and `HashReady`, or blinded with a 33-byte (hash) reference. -/
def CompactReady (a : Arena) (b : BranchData) : Prop :=
  (childrenOf b).length = popcount16 (maskOf b) ∧
  ∀ n < 16, (maskOf b).testBit n = true → b.branch_masks.hash_mask.bits.val.testBit n = true →
    ∀ c, (childrenOf b)[rank (maskOf b) n]? = some c →
      (c.val < TAG → HashReady a c) ∧ (TAG ≤ c.val → ∃ r, blindedView a (c.val - TAG) = some r ∧ r.bytes.length = 33)

theorem branch_node_compact_ok (a : Arena) (b : BranchData) (h : CompactReady a b) :
    ∃ c, arena.nodes.ArenaSparseNodeBranch.branch_node_compact b a = ok c := by
  obtain ⟨it, hit, hat⟩ := iter_new_spec b.state_mask
  have hspec := loop.spec_decr_nat
    (measure := fun x : arena.branch_child_idx.BranchChildIter ×
      alloc.vec.Vec (alloy_primitives.bits.fixed.FixedBytes 32#usize) => 17 - x.1.inner.count.val)
    (inv := fun x => ∃ k, IterAt x.1 (maskOf b) k ∧ x.2.val.length ≤ k) (post := fun _ => True)
    (body := fun x => arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body b.children
      b.branch_masks.hash_mask a x.1 x.2)
    (it, alloc.vec.Vec.new _) ?_ ⟨0, hat, by simp⟩
  · obtain ⟨v, hv, _⟩ := spec_to_ok hspec
    unfold arena.nodes.ArenaSparseNodeBranch.branch_node_compact
      arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop
    simp only [alloy_trie.mask.TrieMask.count_bits, lift, bind_ok, hit, alloc.vec.Vec.with_capacity]
    rw [hv]
    simp [alloy_trie.nodes.branch.BranchNodeCompact.new, core.convert.IntoFrom.into]
  · rintro ⟨iter1, hashes⟩ ⟨k, hk, hlen⟩
    dsimp only at hk hlen ⊢
    by_cases hlt : k < (setBits (maskOf b)).length
    · obtain ⟨d, nib, it', hnext, hd, hnib, hat'⟩ := iter_next_some hk hlt
      have hkc : k < (childrenOf b).length := by rw [h.1]; exact hlt
      have hidx := smallvec_index_eq b.children d (by rw [hd]; exact hkc)
      have hnibmem := mem_setBits.mp (List.getElem_mem hlt)
      have hnib16 : nib.val < 16 := by rw [hnib]; exact hnibmem.1
      have hcount' : it'.inner.count.val = k + 1 := hat'.2.2.1
      have hcount : iter1.inner.count.val = k := hk.2.2.1
      have h16 : k < 16 := by have := popcount16_le (maskOf b); rw [setBits_length] at hlt; omega
      have hmeas : 17 - (k + 1) < 17 - k := by omega
      have hpost : ∀ hs : alloc.vec.Vec (alloy_primitives.bits.fixed.FixedBytes 32#usize), hs.val.length ≤ k + 1 →
          (∃ k', IterAt it' (maskOf b) k' ∧ hs.val.length ≤ k') ∧
            17 - it'.inner.count.val < 17 - iter1.inner.count.val :=
        fun hs hl => ⟨⟨k + 1, hat', hl⟩, by rw [hcount', hcount]; exact hmeas⟩
      simp only [hd] at hidx
      have hrank : rank (maskOf b) nib.val = k := by rw [hnib]; exact rank_setBits hlt
      have hcget : (childrenOf b)[rank (maskOf b) nib.val]? = some b.children.items.val[k] := by
        rw [hrank]; exact List.getElem?_eq_getElem hkc
      generalize hc : b.children.items.val[k] = c at hidx hcget
      have hbit : alloy_trie.mask.TrieMask.is_bit_set b.branch_masks.hash_mask nib =
          ok (b.branch_masks.hash_mask.bits.val.testBit nib.val) := by
        simp [alloy_trie.mask.TrieMask.is_bit_set, hnib16]
      have hpush : ∀ x, ∃ v', hashes.push x = ok v' ∧ v'.val = hashes.val ++ [x] := fun x =>
        push_ex hashes x (by simp [U32.max, U32.numBits]; omega)
      by_cases hhm : b.branch_masks.hash_mask.bits.val.testBit nib.val = true
      · have hready := h.2 nib.val hnib16 (by rw [hnib]; exact hnibmem.2) hhm c hcget
        by_cases htag : TAG ≤ c.val
        · obtain ⟨r, hr, hr33⟩ := hready.2 htag
          have hbl := impl_blinded_spec a c r htag hr
          obtain ⟨v', hv', hv'v⟩ := hpush (Array.make 32#usize r.bytes.tail (by simp [hr33]))
          have hbody : arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body b.children
              b.branch_masks.hash_mask a iter1 hashes = ok (.cont (it', v')) := by
            simp [arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body, hnext, hidx, hbit, hhm,
              revealed_index_spec, htag, hbl, alloy_trie.nodes.rlp.RlpNode.as_hash, hr33,
              core.option.Option.expect, Result.ofOption, hv']
          rw [hbody, spec_ok]; exact hpost v' (by rw [hv'v]; simp; omega)
        · obtain ⟨n, hn, x, hx⟩ := (hready.1 (by omega)).ok
          obtain ⟨v', hv', hv'v⟩ := hpush x
          have hbody : arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body b.children
              b.branch_masks.hash_mask a iter1 hashes = ok (.cont (it', v')) := by
            simp [arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body, hnext, hidx, hbit, hhm,
              revealed_index_spec, htag, index_spec _ _ _ hn, hx, hv']
          rw [hbody, spec_ok]; exact hpost v' (by rw [hv'v]; simp; omega)
      · have hbody : arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body b.children
            b.branch_masks.hash_mask a iter1 hashes = ok (.cont (it', hashes)) := by
          simp [arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body, hnext, hidx, hbit, hhm]
        rw [hbody, spec_ok]; exact hpost hashes (by omega)
    · obtain ⟨it', hnext⟩ := iter_next_none hk (by omega)
      have hbody : arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body b.children
          b.branch_masks.hash_mask a iter1 hashes = ok (.done hashes) := by
        simp [arena.nodes.ArenaSparseNodeBranch.branch_node_compact_loop.body, hnext]
      rw [hbody, spec_ok]; trivial

/-- The form asked for: `ChildrenReady` plus the hash-mask condition. -/
theorem branch_node_compact_ok' (a : Arena) (b : BranchData) (h : ChildrenReady a b)
    (hh : ∀ n < 16, (maskOf b).testBit n = true → b.branch_masks.hash_mask.bits.val.testBit n = true →
      ∀ c, (childrenOf b)[rank (maskOf b) n]? = some c →
        (c.val < TAG → HashReady a c) ∧
          (TAG ≤ c.val → ∃ r, blindedView a (c.val - TAG) = some r ∧ r.bytes.length = 33)) :
    ∃ c, arena.nodes.ArenaSparseNodeBranch.branch_node_compact b a = ok c :=
  branch_node_compact_ok a b ⟨h.1, hh⟩

end reth_trie_sparse.spec
