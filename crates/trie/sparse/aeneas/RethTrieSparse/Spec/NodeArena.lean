import RethTrieSparse.Funs
import Mathlib.Data.Finset.Card

/-! # Specification of `NodeArena`

The arena is specified by two partial maps, as in the Verus proofs:
* `nodesView`: occupied slot ↦ node (a slot holding `Free` is unoccupied);
* `blindedView`: live side-table slot ↦ RLP of an unrevealed child.

`Wf` is the invariant every operation preserves. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse

abbrev Node := arena.nodes.ArenaSparseNode
abbrev Arena := arena.node_arena.NodeArena
abbrev RlpNode := alloy_trie.nodes.rlp.RlpNode


@[simp] theorem mk_nodes (n : alloc.vec.Vec Node) f b bf : (arena.node_arena.NodeArena.mk n f b bf).nodes = n := rfl
@[simp] theorem mk_free (n : alloc.vec.Vec Node) f b bf : (arena.node_arena.NodeArena.mk n f b bf).free = f := rfl
@[simp] theorem mk_blinded (n : alloc.vec.Vec Node) f b bf : (arena.node_arena.NodeArena.mk n f b bf).blinded = b := rfl
@[simp] theorem mk_blinded_free (n : alloc.vec.Vec Node) f b bf :
    (arena.node_arena.NodeArena.mk n f b bf).blinded_free = bf := rfl

@[simp] theorem arena_eta (a : Arena) :
    arena.node_arena.NodeArena.mk a.nodes a.free a.blinded a.blinded_free = a := by
  cases a; rfl

/-- Arena indices and blinded slots must stay below the tag bit of `BranchChild` (`2^31`). -/
notation "TAG" => (2147483648 : Nat)

def isFree : Node → Bool
  | .Free => true
  | _ => false

/-- Occupied slot ↦ node. -/
def nodesView (a : Arena) (i : Nat) : Option Node :=
  match a.nodes.val[i]? with
  | some n => if isFree n then none else some n
  | none => none

/-- Live blinded slot ↦ RLP. -/
def blindedView (a : Arena) (s : Nat) : Option RlpNode :=
  if s ∈ a.blinded_free.val.map (·.val) then none else a.blinded.val[s]?

/-- The arena invariant. -/
structure Wf (a : Arena) : Prop where
  nodes_le : a.nodes.val.length ≤ TAG
  blinded_le : a.blinded.val.length ≤ TAG
  free_nodup : (a.free.val.map (·.val)).Nodup
  free_slot : ∀ i ∈ a.free.val, a.nodes.val[i.val]? = some .Free
  blinded_free_nodup : (a.blinded_free.val.map (·.val)).Nodup
  blinded_free_lt : ∀ s ∈ a.blinded_free.val, s.val < a.blinded.val.length


theorem Index.get_spec (i : arena.node_arena.Index) :
    ∃ u, arena.node_arena.Index.get i = ok u ∧ u.val = i.val := by
  simp [arena.node_arena.Index.get]


theorem BLINDED_eq : arena.node_arena.BranchChild.BLINDED = ok 2147483648#u32 := by
  unfold arena.node_arena.BranchChild.BLINDED; rfl

theorem pop_nil {T : Type} (v : alloc.vec.Vec T) (h : v.val = []) :
    alloc.vec.Vec.pop alloc.alloc.Global v = ok (none, v) := by
  unfold alloc.vec.Vec.pop; split <;> simp_all

theorem pop_concat {T : Type} (v : alloc.vec.Vec T) (l : List T) (x : T) (h : v.val = l ++ [x]) :
    ∃ hl, alloc.vec.Vec.pop alloc.alloc.Global v = ok (some x, alloc.vec.Vec.from l hl) := by
  have hl : l.length ≤ Usize.max := by have := v.property; simp [h] at this; omega
  refine ⟨hl, ?_⟩
  unfold alloc.vec.Vec.pop; split <;> simp_all

theorem index_mut_usize_eq {T : Type} (v : alloc.vec.Vec T) (i : Usize) (h : i.val < v.length) :
    alloc.vec.Vec.index_mut (core.slice.index.SliceIndexUsizeSlice T) v i =
      ok (v.val[i.val], alloc.vec.Vec.set v i) := by
  simp [alloc.vec.Vec.index_mut_slice_index, alloc.vec.Vec.index_mut_usize, alloc.vec.Vec.index_usize, h]

theorem index_mut_usize_eq' {T : Type} (v : alloc.vec.Vec T) (i : Usize) (h : i.val < v.val.length) :
    alloc.vec.Vec.index_mut_usize v i = ok (v.val[i.val], alloc.vec.Vec.set v i) := by
  simp [alloc.vec.Vec.index_mut_usize, alloc.vec.Vec.index_usize, h]

theorem cast_u32_usize (i : U32) : (UScalar.cast .Usize i).val = i.val := by
  simp


theorem nodesView_set (a a' : Arena) (i : Usize) (n : Node) (h : i.val < a.nodes.val.length)
    (h' : a'.nodes = alloc.vec.Vec.set a.nodes i n) (j : Nat) :
    nodesView a' j =
      if j = i.val then (if isFree n then none else some n) else nodesView a j := by
  unfold nodesView
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, h', alloc.vec.Vec.set_val_eq]
  by_cases hj : j = i.val
  · subst hj; simp [h]
  · simp [hj, List.getElem?_set_ne (Ne.symm hj)]

theorem Index.new_spec (i : Usize) (h : i.val < TAG) :
    ∃ idx, arena.node_arena.Index.new i = ok idx ∧ idx.val = i.val := by
  unfold arena.node_arena.Index.new
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, BLINDED_eq, bind_ok, lift, massert]
  have h1 : (UScalar.cast .Usize (2147483648#u32 : U32)).val = 2147483648 := by
    simp [UScalar.cast_val_eq]
    rcases System.Platform.numBits_eq with h | h <;> simp [h]
  have h2 : i < UScalar.cast .Usize (2147483648#u32 : U32) := by
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, UScalar.lt_equiv, h1]; simpa using h
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, h2, ite_true, bind_ok, ok.injEq, exists_eq_left']
  simp [UScalar.cast_val_eq]; omega

theorem push_ex {T : Type} (v : alloc.vec.Vec T) (x : T) (h : v.val.length < U32.max) :
    ∃ v', v.push x = ok v' ∧ v'.val = v.val ++ [x] := by
  unfold alloc.vec.Vec.push
  have : v.val.length + 1 ≤ U32.max := by omega
  simp [this]

theorem insert_spec (a : Arena) (node : Node) (hwf : Wf a) (hnf : isFree node = false)
    (hcap : a.free.val ≠ [] ∨ a.nodes.val.length < TAG) :
    ∃ idx a', arena.node_arena.NodeArena.insert a node = ok (idx, a') ∧ Wf a' ∧
      idx.val < TAG ∧ nodesView a idx.val = none ∧
      nodesView a' = Function.update (nodesView a) idx.val (some node) ∧
      blindedView a' = blindedView a := by
  unfold arena.node_arena.NodeArena.insert
  rcases List.eq_nil_or_concat a.free.val with hnil | ⟨l, x, hlx⟩
  · -- No free slot: push at the end.
    have hlt : a.nodes.val.length < TAG := by simp_all
    obtain ⟨idx, hidx, hidxv⟩ := Index.new_spec a.nodes.len (by simpa using hlt)
    obtain ⟨v1, hpush, hv1⟩ := push_ex a.nodes node (by simp [U32.max, U32.numBits]; omega)
    refine ⟨idx, (arena.node_arena.NodeArena.mk (v1) (a.free) (a.blinded) (a.blinded_free)), ?_, ?_, ?_, ?_, ?_, ?_⟩
    · simp [pop_nil _ hnil, hidx, hpush]
    · obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
      refine ⟨by simp [hv1]; omega, h2, h3, ?_, h5, h6⟩
      simp [hnil]
    · simp [hidxv]; omega
    · simp [nodesView, hidxv]
    · funext j
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, nodesView, hv1, hidxv, Function.update, alloc.vec.Vec.len_val]
      by_cases hj : j = a.nodes.val.length
      · subst hj; simp [hnf]
      · have happ : (a.nodes.val ++ [node])[j]? = a.nodes.val[j]? := by
          rcases Nat.lt_or_gt_of_ne hj with hlt' | hgt
          · exact List.getElem?_append_left hlt'
          · rw [List.getElem?_eq_none (by simp; omega), List.getElem?_eq_none (by omega)]
        simp [hj, happ]
    · rfl
  · obtain ⟨hl, hpop⟩ := pop_concat _ _ _ (by simpa using hlx)
    obtain ⟨u, hu, huv⟩ := Index.get_spec x
    have hxmem : x ∈ a.free.val := by simp [hlx]
    have hxfree := hwf.free_slot x hxmem
    have hxlt : u.val < a.nodes.val.length := by
      rw [huv]; exact (List.getElem?_eq_some_iff.mp hxfree).1
    refine ⟨x, (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u node) (alloc.vec.Vec.from l hl) (a.blinded) (a.blinded_free)),
      ?_, ?_, ?_, ?_, ?_, ?_⟩
    · simp [hpop, hu, index_mut_usize_eq' _ _ hxlt]
    · obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
      have hnd : ((l ++ [x]).map (·.val)).Nodup := by simpa [hlx] using h3
      refine ⟨by simpa using h1, h2, ?_, ?_, h5, h6⟩
      · simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.from_val]; exact (List.Nodup.sublist (by simp) hnd)
      · intro i hi
        simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.from_val] at hi
        have hne : i.val ≠ u.val := by
          rw [huv]; intro heq
          simp [List.nodup_append] at hnd
          exact hnd.2 i hi heq
        simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq]
        rw [List.getElem?_set_ne (Ne.symm hne)]
        exact h4 i (by simp [hlx, hi])
    · have := (List.getElem?_eq_some_iff.mp hxfree).1
      have := hwf.nodes_le
      omega
    · simp [nodesView, hxfree, isFree]
    · funext j
      have := nodesView_set a (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u node) (alloc.vec.Vec.from l hl) (a.blinded) (a.blinded_free)) u node hxlt rfl j
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, Function.update]
      rw [this, huv]
      by_cases hj : j = x.val <;> simp [hj, hnf]
    · rfl


theorem spec_to_ok {α : Type} {m : Result α} {P : α → Prop} (h : spec m P) : ∃ v, m = ok v ∧ P v := by
  cases m <;> simp_all [spec_ok, spec_vis, spec_div]

theorem set_opt_none {α : Type} (l : List α) (i : Nat) : l.set_opt i none = l := by
  induction l generalizing i with
  | nil => simp
  | cons x tl ih => cases i <;> simp [List.set_opt, ih]

theorem set_opt_some {α : Type} (l : List α) (i : Nat) (y : α) : l.set_opt i (some y) = l.set i y := by
  induction l generalizing i with
  | nil => simp
  | cons x tl ih => cases i <;> simp [List.set_opt, ih]

theorem vec_slice_getElem? {T : Type} (v : alloc.vec.Vec T) (u : Usize) : v.slice[u]? = v.val[u.val]? := by
  rfl

/-! ## Basic facts about the views -/

theorem nodesView_some {a : Arena} {i : Nat} {n : Node} :
    nodesView a i = some n ↔ a.nodes.val[i]? = some n ∧ isFree n = false := by
  unfold nodesView
  split <;> rename_i h
  · split <;> simp_all <;> (intro he; subst he; assumption)
  · simp_all

theorem nodesView_none {a : Arena} {i : Nat} :
    nodesView a i = none ↔ a.nodes.val[i]? = none ∨ a.nodes.val[i]? = some .Free := by
  unfold nodesView
  split <;> rename_i x h
  · cases x <;> simp_all [isFree]
  · simp_all

theorem nodup_length_le {l : List Nat} (hnd : l.Nodup) (n : Nat) (h : ∀ x ∈ l, x < n) :
    l.length ≤ n := by
  rw [← List.toFinset_card_of_nodup hnd]
  calc l.toFinset.card ≤ (Finset.range n).card :=
        Finset.card_le_card (by intro x hx; simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.mem_toFinset] at hx; simpa using h x hx)
    _ = n := Finset.card_range n

theorem Wf.free_length_le {a : Arena} (hwf : Wf a) : a.free.val.length ≤ a.nodes.val.length := by
  have := nodup_length_le hwf.free_nodup a.nodes.val.length (by
    intro x hx
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.mem_map] at hx
    obtain ⟨i, hi, rfl⟩ := hx
    exact (List.getElem?_eq_some_iff.mp (hwf.free_slot i hi)).1)
  simpa using this

theorem Wf.blinded_free_length_le {a : Arena} (hwf : Wf a) :
    a.blinded_free.val.length ≤ a.blinded.val.length := by
  have := nodup_length_le hwf.blinded_free_nodup a.blinded.val.length (by
    intro x hx
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.mem_map] at hx
    obtain ⟨i, hi, rfl⟩ := hx
    exact hwf.blinded_free_lt i hi)
  simpa using this

theorem Wf.set_free {a : Arena} (hwf : Wf a) (u : Usize) (hu : u.val < a.nodes.val.length) :
    Wf (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u .Free) (a.free) (a.blinded) (a.blinded_free)) := by
  obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
  refine ⟨by simpa using h1, h2, h3, ?_, h5, h6⟩
  intro i hi
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq]
  by_cases he : i.val = u.val
  · rw [he]; simp [hu]
  · rw [List.getElem?_set_ne (Ne.symm he)]; exact h4 i hi

/-! ## `NodeArena` operations -/

theorem new_spec :
    ∃ a, arena.node_arena.NodeArena.new = ok a ∧ Wf a ∧
      nodesView a = (fun _ => none) ∧ blindedView a = (fun _ => none) := by
  refine ⟨_, rfl, ⟨by simp, by simp, by simp, by simp, by simp, by simp⟩, ?_, ?_⟩ <;>
    funext i <;> simp [nodesView, blindedView]

theorem drain_node_spec (a : Arena) (idx : arena.node_arena.Index) (n : Node) (hwf : Wf a)
    (h : nodesView a idx.val = some n) :
    ∃ a', arena.node_arena.NodeArena.drain_node a idx = ok (n, a') ∧ Wf a' ∧
      nodesView a' = Function.update (nodesView a) idx.val none ∧
      blindedView a' = blindedView a := by
  obtain ⟨hget, hnf⟩ := nodesView_some.mp h
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hlt : u.val < a.nodes.val.length := by rw [huv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.nodes.val[u.val] = n := by
    have := (List.getElem?_eq_some_iff.mp hget).2; simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, huv]; exact this
  refine ⟨(arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u .Free) (a.free) (a.blinded) (a.blinded_free)), ?_, hwf.set_free u hlt, ?_, rfl⟩
  · unfold arena.node_arena.NodeArena.drain_node
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hu, bind_ok, index_mut_usize_eq _ _ hlt, core.mem.replace, hel]
    cases n <;> simp_all [isFree, massert]
  · funext j
    rw [nodesView_set a _ u .Free hlt rfl j, huv]
    by_cases hj : j = idx.val <;> simp [hj, isFree]

/-- Every free slot is on the free list. -/
def Tight (a : Arena) : Prop := ∀ i : Nat, a.nodes.val[i]? = some .Free → i ∈ a.free.val.map (·.val)

theorem remove_sizes (a : Arena) (idx : arena.node_arena.Index) (hwf : Wf a) :
    ∃ a', arena.node_arena.NodeArena.remove a idx = ok (nodesView a idx.val, a') ∧ Wf a' ∧
      nodesView a' = Function.update (nodesView a) idx.val none ∧
      blindedView a' = blindedView a ∧ (Tight a → Tight a') ∧
      a'.nodes.val.length = a.nodes.val.length ∧ a'.blinded = a.blinded := by
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hsl : a.nodes.slice[u]? = a.nodes.val[idx.val]? := by rw [← huv]; rfl
  have hbackv : ∀ o, ({ slice := a.nodes.slice.set_opt u o } : alloc.vec.Vec Node).val =
      a.nodes.val.set_opt idx.val o := by
    intro o; rw [← huv]; simp [alloc.vec.Vec.val]
  -- The body once the index is computed, up to definitional unfolding.
  have hrun : arena.node_arena.NodeArena.remove a idx =
      (match a.nodes.slice[u]? with
        | none => ok (none, (arena.node_arena.NodeArena.mk (({ slice := a.nodes.slice.set_opt u none } : alloc.vec.Vec Node)) (a.free) (a.blinded) (a.blinded_free)))
        | some slot => do
          let b ← match slot with
            | .EmptyRoot _ => ok false | .Branch _ => ok false | .Extension _ _ _ => ok false
            | .Leaf _ _ _ => ok false | .Subtrie _ => ok false | .TakenSubtrie => ok false
            | .Free => ok true
          if b = true then
            ok (none, (arena.node_arena.NodeArena.mk (({ slice := a.nodes.slice.set_opt u a.nodes.slice[u]? } : alloc.vec.Vec Node)) (a.free) (a.blinded) (a.blinded_free)))
          else do
            let v ← a.free.push idx
            ok (some slot, (arena.node_arena.NodeArena.mk (({ slice := a.nodes.slice.set_opt u (some .Free) } : alloc.vec.Vec Node)) (v) (a.blinded) (a.blinded_free)))) := by
    unfold arena.node_arena.NodeArena.remove
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, lift, alloc.vec.Vec.deref_mut, bind_ok, hu, core.slice.Slice.get_mut,
      core.slice.index.Usize.get_mut, core.mem.replace]
    rfl
  rw [hrun, hsl]
  rcases hx : a.nodes.val[idx.val]? with _ | n
  · -- Out of bounds: nothing changes.
    have hv : nodesView a idx.val = none := by simp [nodesView, hx]
    have ha : ((arena.node_arena.NodeArena.mk (({ slice := a.nodes.slice.set_opt u none } : alloc.vec.Vec Node)) (a.free) (a.blinded) (a.blinded_free)) : Arena) = a := by
      have : ({ slice := a.nodes.slice.set_opt u none } : alloc.vec.Vec Node) = a.nodes :=
        alloc.vec.Vec.ext _ _ (by rw [hbackv, set_opt_none])
      rw [this, arena_eta]
    refine ⟨a, by simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hv, ha], hwf, ?_, rfl, id, rfl, rfl⟩
    funext j; by_cases hj : j = idx.val <;> simp [Function.update, hj, hv]
  · have hlt : idx.val < a.nodes.val.length := (List.getElem?_eq_some_iff.mp hx).1
    have hset : ({ slice := a.nodes.slice.set_opt u (some .Free) } : alloc.vec.Vec Node) =
        alloc.vec.Vec.set a.nodes u .Free := by
      apply alloc.vec.Vec.ext; rw [hbackv, set_opt_some]; simp [huv]
    by_cases hn : isFree n = true
    · -- Already free: nothing changes.
      have hnF : n = .Free := by cases n <;> simp_all [isFree]
      subst hnF
      have hv : nodesView a idx.val = none := by simp [nodesView, hx, isFree]
      have ha : ((arena.node_arena.NodeArena.mk (({ slice := a.nodes.slice.set_opt u (some .Free) } : alloc.vec.Vec Node)) (a.free) (a.blinded) (a.blinded_free)) : Arena) = a := by
        rw [hset]
        have : alloc.vec.Vec.set a.nodes u .Free = a.nodes := by
          apply alloc.vec.Vec.ext
          simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq, huv]
          obtain ⟨hl', he'⟩ := List.getElem?_eq_some_iff.mp hx
          rw [← he']; exact List.set_getElem_self hl'
        rw [this, arena_eta]
      refine ⟨a, by simp [hv, ha], hwf, ?_, rfl, id, rfl, rfl⟩
      funext j; by_cases hj : j = idx.val <;> simp [Function.update, hj, hv]
    · have hnf : isFree n = false := by simpa using hn
      have hv : nodesView a idx.val = some n := nodesView_some.mpr ⟨hx, hnf⟩
      have hfl := hwf.free_length_le
      have hnl := hwf.nodes_le
      obtain ⟨v, hpush, hvv⟩ := push_ex a.free idx (by simp [U32.max, U32.numBits]; omega)
      have hulen : u.val < a.nodes.val.length := by rw [huv]; exact hlt
      refine ⟨(arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u .Free) (v) (a.blinded) (a.blinded_free)), ?_, ?_, ?_, rfl, ?_, by simp, rfl⟩
      · rw [hv, ← hset]
        cases n <;> simp_all [isFree]
      · obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
        have hnotin : idx.val ∉ a.free.val.map (·.val) := by
          intro hm
          simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.mem_map] at hm
          obtain ⟨i, hi, hiv⟩ := hm
          have := h4 i hi
          rw [hiv, hx] at this
          cases this; simp [isFree] at hnf
        refine ⟨by simpa using h1, h2, ?_, ?_, h5, h6⟩
        · (try simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free] at *); rw [hvv, List.map_append, List.nodup_append]
          simp_all
        · intro i hi
          (try simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free] at *); rw [hvv] at hi
          simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq]
          rcases List.mem_append.mp hi with hi | hi
          · by_cases he : i.val = u.val
            · rw [he]; simp [hulen]
            · rw [List.getElem?_set_ne (Ne.symm he)]; exact h4 i hi
          · simp at hi; subst hi; rw [← huv]; simp [hulen]
      · funext j
        rw [nodesView_set a _ u .Free hulen rfl j, huv]
        by_cases hj : j = idx.val <;> simp [hj, isFree]
      · intro ht i hi
        simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq] at hi
        simp only [mk_free]
        (try simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free] at *); rw [hvv, List.map_append, List.mem_append]
        by_cases he : i = u.val
        · right; simp [he, huv]
        · left; rw [List.getElem?_set_ne (Ne.symm he)] at hi; exact ht i hi

theorem remove_spec_len (a : Arena) (idx : arena.node_arena.Index) (hwf : Wf a) :
    ∃ a', arena.node_arena.NodeArena.remove a idx = ok (nodesView a idx.val, a') ∧ Wf a' ∧
      nodesView a' = Function.update (nodesView a) idx.val none ∧
      blindedView a' = blindedView a ∧ (Tight a → Tight a') ∧ a'.nodes.val.length = a.nodes.val.length := by
  obtain ⟨b, he, hw, hv, hb, ht, hl, -⟩ := remove_sizes a idx hwf
  exact ⟨b, he, hw, hv, hb, ht, hl⟩

theorem remove_spec (a : Arena) (idx : arena.node_arena.Index) (hwf : Wf a) :
    ∃ a', arena.node_arena.NodeArena.remove a idx = ok (nodesView a idx.val, a') ∧ Wf a' ∧
      nodesView a' = Function.update (nodesView a) idx.val none ∧
      blindedView a' = blindedView a ∧ (Tight a → Tight a') := by
  obtain ⟨a', h1, h2, h3, h4, h5, -⟩ := remove_spec_len a idx hwf
  exact ⟨a', h1, h2, h3, h4, h5⟩

theorem get_spec (a : Arena) (idx : arena.node_arena.Index) :
    arena.node_arena.NodeArena.get a idx = ok (nodesView a idx.val) := by
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  unfold arena.node_arena.NodeArena.get nodesView
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hu, bind_ok, core.slice.Slice.get, core.slice.index.SliceIndexUsizeSlice,
    core.slice.index.Usize.get, alloc.vec.Vec.deref]
  have hs : ∀ h, (Slice.from a.nodes.val h)[u]? = a.nodes.val[idx.val]? := by
    intro h; rw [← huv]; simp
  rw [hs]
  rcases a.nodes.val[idx.val]? with _ | n
  · rfl
  · cases n <;> rfl

theorem contains_key_spec (a : Arena) (idx : arena.node_arena.Index) :
    arena.node_arena.NodeArena.contains_key a idx = ok (nodesView a idx.val).isSome := by
  simp [arena.node_arena.NodeArena.contains_key, get_spec, core.option.Option.is_some]

theorem len_spec (a : Arena) (hwf : Wf a) :
    ∃ r, arena.node_arena.NodeArena.len a = ok r ∧
      r.val = a.nodes.val.length - a.free.val.length ∧ a.free.val.length ≤ a.nodes.val.length := by
  have hle := hwf.free_length_le
  unfold arena.node_arena.NodeArena.len
  refine ⟨_, rfl, ?_, hle⟩
  have hn := hwf.nodes_le
  have hS : 4294967296 ≤ UScalar.size .Usize := by
    simp only [UScalar.size_def, UScalarTy.numBits]
    rcases System.Platform.numBits_eq with h | h <;> simp [h]
  rw [Usize.wrapping_sub_val_eq]
  simp only [alloc.vec.Vec.len_val]
  rw [show a.nodes.val.length + (UScalar.size .Usize - a.free.val.length) =
      (a.nodes.val.length - a.free.val.length) + UScalar.size .Usize by omega,
    Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]

theorem index_spec (a : Arena) (idx : arena.node_arena.Index) (n : Node)
    (h : nodesView a idx.val = some n) :
    arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexIndexArenaSparseNode.index a idx = ok n := by
  obtain ⟨hget, hnf⟩ := nodesView_some.mp h
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  unfold arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexIndexArenaSparseNode.index
  have hg : a.nodes[u.val]? = some n := by rw [huv]; exact hget
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hu, bind_ok, alloc.vec.Vec.index_slice_index, alloc.vec.Vec.index_usize, hg]
  cases n <;> simp_all [isFree, massert]

/-- `arena[idx] = n'` (through `IndexMut`) on an occupied slot: replaces the node, and keeps the
invariant as long as the new node is not `Free`. -/
theorem index_mut_spec (a : Arena) (idx : arena.node_arena.Index) (n : Node)
    (h : nodesView a idx.val = some n) :
    ∃ back, arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
        ok (n, back) ∧
      ∀ n', isFree n' = false → Wf a → Wf (back n') ∧
        nodesView (back n') = Function.update (nodesView a) idx.val (some n') ∧
        blindedView (back n') = blindedView a := by
  obtain ⟨hget, hnf⟩ := nodesView_some.mp h
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hlt : u.val < a.nodes.val.length := by rw [huv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.nodes.val[u.val] = n := by
    have := (List.getElem?_eq_some_iff.mp hget).2; simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, huv]; exact this
  refine ⟨fun n' => (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u n') (a.free) (a.blinded) (a.blinded_free)), ?_, ?_⟩
  · unfold arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hu, bind_ok, index_mut_usize_eq _ _ hlt, hel]
    cases n <;> simp_all [isFree, massert]
  · intro n' hn' hwf
    refine ⟨?_, ?_, rfl⟩
    · obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
      refine ⟨by simpa using h1, h2, h3, ?_, h5, h6⟩
      intro i hi
      have hne : i.val ≠ u.val := by
        intro he; have := h4 i hi; rw [he, huv] at this; rw [hget] at this
        cases this; simp [isFree] at hnf
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq]
      rw [List.getElem?_set_ne (Ne.symm hne)]; exact h4 i hi
    · funext j
      rw [nodesView_set a _ u n' hlt rfl j, huv]
      by_cases hj : j = idx.val <;> simp [hj, hn']


/-! ## `Index` / `BranchChild` packing

A `BranchChild` is a `u32`: a revealed child is its arena index (below `2^31`); a blinded one is
`2^31 + slot`. -/

theorem nat_and_tag (x : Nat) (hx : x < 2 ^ 32) :
    x &&& 2147483648 = if TAG ≤ x then 2147483648 else 0 := by
  have h := Nat.and_two_pow x 31
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, show (2:Nat) ^ 31 = 2147483648 by norm_num] at h
  rw [h, Nat.testBit_eq_decide_div_mod_eq]
  by_cases hle : TAG ≤ x
  · have : x / 2147483648 = 1 := by omega
    simp [this, hle]
  · have : x / 2147483648 = 0 := by omega
    simp [this, hle]

theorem nat_or_tag (x : Nat) (hx : x < TAG) : x ||| 2147483648 = x + TAG := by
  have := Nat.two_pow_add_eq_or_of_lt (i := 31) (b := x) (by norm_num; omega) 1
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, show (2:Nat) ^ 31 = 2147483648 by norm_num, mul_one] at this
  rw [Nat.lor_comm, ← this]; omega

theorem nat_and_low (x : Nat) (hx : x < 2 ^ 32) (hgeq : TAG ≤ x) : x &&& 2147483647 = x - TAG := by
  have := Nat.and_two_pow_sub_one_eq_mod x 31
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, show (2:Nat) ^ 31 - 1 = 2147483647 by norm_num, show (2:Nat) ^ 31 = 2147483648 by norm_num] at this
  rw [this]; omega

theorem u32_and_val (x y : U32) : (x &&& y).val = x.val &&& y.val := by
  simp

theorem u32_or_val (x y : U32) : (x ||| y).val = x.val ||| y.val := by
  simp

theorem u32_not_tag : (~~~ (2147483648#u32 : U32)).val = 2147483647 := by
  decide


theorem u32_lt (x : U32) : x.val < 2 ^ 32 := by
  have := x.hBounds; simpa [U32.numBits] using this

theorem is_blinded_spec (c : arena.node_arena.BranchChild) :
    arena.node_arena.BranchChild.is_blinded c = ok (decide (TAG ≤ c.val)) := by
  unfold arena.node_arena.BranchChild.is_blinded
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, BLINDED_eq, bind_ok, lift]
  congr 1
  have h := nat_and_tag c.val (u32_lt c)
  have hv : (c &&& 2147483648#u32).val = if TAG ≤ c.val then 2147483648 else 0 := by
    rw [u32_and_val]; simpa using h
  by_cases hle : TAG ≤ c.val
  · simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hle, decide_true]
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hle, ite_true] at hv
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, bne_iff_ne, ne_eq]
    intro he; rw [he] at hv; simp at hv
  · simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hle, decide_false]
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hle, ite_false] at hv
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, bne_eq_false_iff_eq]
    apply UScalar.eq_of_val_eq; simpa using hv

theorem blinded_slot_spec (c : arena.node_arena.BranchChild) :
    ∃ r, arena.node_arena.BranchChild.blinded_slot c = ok r ∧
      (∀ s, r = some s ↔ TAG ≤ c.val ∧ s.val = c.val - TAG) ∧ (r = none ↔ c.val < TAG) := by
  unfold arena.node_arena.BranchChild.blinded_slot
  rw [is_blinded_spec]
  by_cases hle : TAG ≤ c.val
  · simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hle, decide_true, bind_ok, ite_true, BLINDED_eq, lift]
    refine ⟨_, rfl, ?_, by simp; omega⟩
    intro s
    have : (c &&& ~~~(2147483648#u32 : U32)).val = c.val - TAG := by
      rw [u32_and_val, u32_not_tag]; exact nat_and_low _ (u32_lt c) hle
    constructor
    · rintro ⟨⟩; exact ⟨trivial, this⟩
    · rintro ⟨_, hs⟩; congr 1; apply UScalar.eq_of_val_eq; rw [this, hs]
  · simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hle, decide_false, bind_ok, Bool.false_eq_true, ite_false]
    refine ⟨_, rfl, by simp [hle], by simp; omega⟩

theorem revealed_index_spec (c : arena.node_arena.BranchChild) :
    arena.node_arena.BranchChild.revealed_index c = ok (if TAG ≤ c.val then none else some c) := by
  unfold arena.node_arena.BranchChild.revealed_index
  rw [is_blinded_spec]
  by_cases hle : TAG ≤ c.val <;> simp [hle]

theorem revealed_spec (idx : arena.node_arena.Index) (h : idx.val < TAG) :
    arena.node_arena.BranchChild.revealed idx = ok idx := by
  unfold arena.node_arena.BranchChild.revealed
  have hv : (idx &&& 2147483648#u32).val = 0 := by
    rw [u32_and_val]; have := nat_and_tag idx.val (u32_lt idx); simp at this ⊢; rw [this]; simp; omega
  have : (idx &&& 2147483648#u32) = 0#u32 := UScalar.eq_of_val_eq (by simpa using hv)
  simp [BLINDED_eq, lift, massert, this]

theorem blinded_spec (slot : U32) (h : slot.val < TAG) :
    ∃ c, arena.node_arena.BranchChild.blinded slot = ok c ∧ c.val = slot.val + TAG := by
  unfold arena.node_arena.BranchChild.blinded
  have hv : (slot &&& 2147483648#u32).val = 0 := by
    rw [u32_and_val]; have := nat_and_tag slot.val (u32_lt slot); simp at this ⊢; rw [this]; simp; omega
  have : (slot &&& 2147483648#u32) = 0#u32 := UScalar.eq_of_val_eq (by simpa using hv)
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, BLINDED_eq, lift, bind_ok, massert, this, ite_true]
  refine ⟨_, rfl, ?_⟩
  rw [u32_or_val]; simpa using nat_or_tag slot.val h


/-! ## The side table of blinded children -/

theorem blindedView_some {a : Arena} {s : Nat} {r : RlpNode} :
    blindedView a s = some r ↔ s ∉ a.blinded_free.val.map (·.val) ∧ a.blinded.val[s]? = some r := by
  unfold blindedView; split <;> simp_all

theorem cast_usize_u32 (x : U32) : ∃ u, (lift (UScalar.cast .Usize x) : Result Usize) = ok u ∧ u.val = x.val := by
  simp [lift]

theorem insert_blinded_sizes (a : Arena) (rlp : RlpNode) (hwf : Wf a)
    (hcap : a.blinded_free.val ≠ [] ∨ a.blinded.val.length < TAG) :
    ∃ c a', arena.node_arena.NodeArena.insert_blinded a rlp = ok (c, a') ∧ Wf a' ∧
      TAG ≤ c.val ∧ blindedView a (c.val - TAG) = none ∧
      blindedView a' = Function.update (blindedView a) (c.val - TAG) (some rlp) ∧
      nodesView a' = nodesView a ∧
      a'.nodes = a.nodes ∧ a'.blinded.val.length ≤ a.blinded.val.length + 1 := by
  unfold arena.node_arena.NodeArena.insert_blinded
  rcases List.eq_nil_or_concat a.blinded_free.val with hnil | ⟨l, x, hlx⟩
  · have hlt : a.blinded.val.length < TAG := by simp_all
    obtain ⟨v2, hpush, hv2⟩ := push_ex a.blinded rlp (by simp [U32.max, U32.numBits]; omega)
    have hcast : (UScalar.cast .Usize (2147483648#u32 : U32)).val = 2147483648 := by
      simp [UScalar.cast_val_eq]; rcases System.Platform.numBits_eq with h | h <;> simp [h]
    have hm : a.blinded.len < UScalar.cast .Usize (2147483648#u32 : U32) := by
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, UScalar.lt_equiv, hcast]; simpa using hlt
    set slot : U32 := UScalar.cast .U32 a.blinded.len with hslot
    have hslotv : slot.val = a.blinded.val.length := by
      simp [hslot, UScalar.cast_val_eq]; omega
    obtain ⟨c, hc, hcv⟩ := blinded_spec slot (by omega)
    refine ⟨c, (arena.node_arena.NodeArena.mk (a.nodes) (a.free) (v2) (a.blinded_free)), ?_, ?_, by omega, ?_, ?_, rfl, rfl, by simp [hv2]⟩
    · simp [pop_nil _ hnil, BLINDED_eq, lift, massert, hm, hpush, ← hslot, hc, hlt]
    · obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
      exact ⟨h1, by simp [hv2]; omega, h3, h4, h5, by simp [hnil]⟩
    · rw [hcv, show slot.val + TAG - TAG = slot.val by omega, hslotv]
      simp [blindedView, hnil]
    · funext j
      rw [hcv, show slot.val + TAG - TAG = slot.val by omega, hslotv]
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, blindedView, hnil, hv2, Function.update, List.map_nil, List.not_mem_nil, ite_false]
      by_cases hj : j = a.blinded.val.length
      · subst hj; simp
      · have happ : (a.blinded.val ++ [rlp])[j]? = a.blinded.val[j]? := by
          rcases Nat.lt_or_gt_of_ne hj with hlt' | hgt
          · exact List.getElem?_append_left hlt'
          · rw [List.getElem?_eq_none (by simp; omega), List.getElem?_eq_none (by omega)]
        simp [hj, happ]
  · obtain ⟨hl, hpop⟩ := pop_concat _ _ _ (by simpa using hlx)
    have hxmem : x ∈ a.blinded_free.val := by simp [hlx]
    have hxlt := hwf.blinded_free_lt x hxmem
    obtain ⟨u, hu, huv⟩ := cast_usize_u32 x
    have hult : u.val < a.blinded.val.length := by omega
    obtain ⟨c, hc, hcv⟩ := blinded_spec x (by have := hwf.blinded_le; omega)
    have hnd : ((l ++ [x]).map (·.val)).Nodup := by simpa [hlx] using hwf.blinded_free_nodup
    have hxl : x.val ∉ l.map (·.val) := by
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.map_append, List.map_cons, List.map_nil, List.nodup_append] at hnd
      intro hm; simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.mem_map] at hm
      obtain ⟨y, hy, hyv⟩ := hm
      exact hnd.2.2 y.val (by simp; exact ⟨y, hy, rfl⟩) x.val (by simp) hyv
    refine ⟨c, (arena.node_arena.NodeArena.mk (a.nodes) (a.free) (alloc.vec.Vec.set a.blinded u rlp) (alloc.vec.Vec.from l hl)),
      ?_, ?_, by omega, ?_, ?_, rfl, rfl, by simp⟩
    · simp [hpop, hu, index_mut_usize_eq' _ _ hult, hc]
    · obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
      refine ⟨h1, by simpa using h2, h3, h4, ?_, ?_⟩
      · simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.from_val]; exact List.Nodup.sublist (by simp) hnd
      · intro s hs; simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.from_val] at hs
        simpa using h6 s (by simp [hlx, hs])
    · rw [hcv, show x.val + TAG - TAG = x.val by omega]
      simp [blindedView, hlx]
    · funext j
      rw [hcv, show x.val + TAG - TAG = x.val by omega]
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, blindedView, Function.update, alloc.vec.Vec.from_val, alloc.vec.Vec.set_val_eq, hlx]
      by_cases hj : j = x.val
      · subst hj; simp [hxl, huv, hxlt]
      · have hne : j ≠ u.val := by omega
        simp [hj, List.getElem?_set_ne (Ne.symm hne), List.concat_eq_append]

theorem insert_blinded_spec (a : Arena) (rlp : RlpNode) (hwf : Wf a)
    (hcap : a.blinded_free.val ≠ [] ∨ a.blinded.val.length < TAG) :
    ∃ c a', arena.node_arena.NodeArena.insert_blinded a rlp = ok (c, a') ∧ Wf a' ∧
      TAG ≤ c.val ∧ blindedView a (c.val - TAG) = none ∧
      blindedView a' = Function.update (blindedView a) (c.val - TAG) (some rlp) ∧
      nodesView a' = nodesView a := by
  obtain ⟨c, b, he, hw, ht, hn, hb, hv, -⟩ := insert_blinded_sizes a rlp hwf hcap
  exact ⟨c, b, he, hw, ht, hn, hb, hv⟩

theorem impl_blinded_spec (a : Arena) (c : arena.node_arena.BranchChild) (r : RlpNode)
    (hb : TAG ≤ c.val) (h : blindedView a (c.val - TAG) = some r) :
    arena.node_arena.NodeArena.impl.blinded a c = ok r := by
  obtain ⟨_, hget⟩ := blindedView_some.mp h
  obtain ⟨o, ho, hos, hnone⟩ := blinded_slot_spec c
  obtain ⟨s, rfl⟩ : ∃ s, o = some s := by
    cases o with
    | none => exact absurd (hnone.mp rfl) (by omega)
    | some s => exact ⟨s, rfl⟩
  have hsv := ((hos s).mp rfl).2
  obtain ⟨u, hu, huv⟩ := cast_usize_u32 s
  have hg : a.blinded.val[u.val]? = some r := by rw [huv, hsv]; exact hget
  unfold arena.node_arena.NodeArena.impl.blinded
  simp [ho, core.option.Option.expect, Result.ofOption, hu, alloc.vec.Vec.index_usize, hg]

theorem take_blinded_sizes (a : Arena) (c : arena.node_arena.BranchChild) (r : RlpNode)
    (hwf : Wf a) (hb : TAG ≤ c.val) (h : blindedView a (c.val - TAG) = some r) :
    ∃ a', arena.node_arena.NodeArena.take_blinded a c = ok (r, a') ∧ Wf a' ∧
      blindedView a' = Function.update (blindedView a) (c.val - TAG) none ∧
      nodesView a' = nodesView a ∧
      a'.nodes = a.nodes ∧ a'.blinded.val.length = a.blinded.val.length := by
  obtain ⟨hnot, hget⟩ := blindedView_some.mp h
  obtain ⟨o, ho, hos, hnone⟩ := blinded_slot_spec c
  obtain ⟨s, rfl⟩ : ∃ s, o = some s := by
    cases o with
    | none => exact absurd (hnone.mp rfl) (by omega)
    | some s => exact ⟨s, rfl⟩
  have hsv := ((hos s).mp rfl).2
  obtain ⟨u, hu, huv⟩ := cast_usize_u32 s
  have hlt : u.val < a.blinded.val.length := by
    rw [huv, hsv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.blinded.val[u.val] = r := by
    have := (List.getElem?_eq_some_iff.mp hget).2; simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, huv, hsv]; exact this
  have hbl := hwf.blinded_free_length_le
  have hble := hwf.blinded_le
  obtain ⟨v, hpush, hvv⟩ := push_ex a.blinded_free s (by simp [U32.max, U32.numBits]; omega)
  refine ⟨(arena.node_arena.NodeArena.mk (a.nodes) (a.free) (alloc.vec.Vec.set a.blinded u ⟨[], by simp⟩) (v)), ?_, ?_, ?_, rfl, rfl, by simp⟩
  · unfold arena.node_arena.NodeArena.take_blinded
    simp [ho, core.option.Option.expect, Result.ofOption, hpush, hu, index_mut_usize_eq' _ _ hlt, hel,
      core.mem.take, alloy_trie.nodes.rlp.RlpNode.Insts.CoreDefaultDefault,
      alloy_trie.nodes.rlp.RlpNode.Insts.CoreDefaultDefault.default]
  · obtain ⟨h1, h2, h3, h4, h5, h6⟩ := hwf
    refine ⟨h1, by simpa using h2, h3, h4, ?_, ?_⟩
    · (try simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free] at *); rw [hvv, List.map_append, List.nodup_append]
      refine ⟨h5, by simp, ?_⟩
      intro x hx y hy; simp at hy; subst hy; intro he; rw [he, hsv] at hx; exact hnot hx
    · intro t ht; (try simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free] at *); rw [hvv] at ht
      rcases List.mem_append.mp ht with ht | ht
      · simpa using h6 t ht
      · simp at ht; subst ht; simp; omega
  · funext j
    by_cases hj : j = c.val - TAG
    · rw [hj, Function.update_self]
      have hm : c.val - TAG ∈ (a.blinded_free.val ++ [s]).map (·.val) := by
        rw [List.map_append, List.mem_append]; right; simp [hsv]
      unfold blindedView
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hvv, hm, ite_true]
    · rw [Function.update_of_ne hj]
      have hne : j ≠ u.val := by omega
      have hjs : j ≠ s.val := by omega
      have hm : (j ∈ (a.blinded_free.val ++ [s]).map (·.val)) ↔ j ∈ a.blinded_free.val.map (·.val) := by
        simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.map_append, List.mem_append, List.map_cons, List.map_nil, List.mem_singleton, hjs,
          or_false]
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, blindedView, hvv, hm, alloc.vec.Vec.set_val_eq, List.getElem?_set_ne (Ne.symm hne)]

theorem take_blinded_spec (a : Arena) (c : arena.node_arena.BranchChild) (r : RlpNode)
    (hwf : Wf a) (hb : TAG ≤ c.val) (h : blindedView a (c.val - TAG) = some r) :
    ∃ a', arena.node_arena.NodeArena.take_blinded a c = ok (r, a') ∧ Wf a' ∧
      blindedView a' = Function.update (blindedView a) (c.val - TAG) none ∧
      nodesView a' = nodesView a := by
  obtain ⟨b, he, hw, hb, hv, -⟩ := take_blinded_sizes a c r hwf hb h
  exact ⟨b, he, hw, hb, hv⟩

theorem with_capacity_spec (cap : Usize) :
    ∃ a, arena.node_arena.NodeArena.with_capacity cap = ok a ∧ Wf a ∧
      nodesView a = (fun _ => none) ∧ blindedView a = (fun _ => none) := by
  refine ⟨⟨alloc.vec.Vec.new Node, alloc.vec.Vec.new _, alloc.vec.Vec.new RlpNode, alloc.vec.Vec.new U32⟩, ?_, ⟨by simp, by simp, by simp, by simp, by simp, by simp⟩, ?_, ?_⟩
  · simp [arena.node_arena.NodeArena.with_capacity, arena.node_arena.NodeArena.new, alloc.vec.Vec.with_capacity]
  all_goals funext i; simp [nodesView, blindedView]

theorem default_spec :
    ∃ a, arena.node_arena.NodeArena.Insts.CoreDefaultDefault.default = ok a ∧ Wf a ∧
      nodesView a = (fun _ => none) ∧ blindedView a = (fun _ => none) := by
  refine ⟨⟨alloc.vec.Vec.new Node, alloc.vec.Vec.new _, alloc.vec.Vec.new RlpNode, alloc.vec.Vec.new U32⟩, ?_, ⟨by simp, by simp, by simp, by simp, by simp, by simp⟩, ?_, ?_⟩
  · simp [arena.node_arena.NodeArena.Insts.CoreDefaultDefault.default, alloc.vec.Vec.Insts.CoreDefaultDefault.default]
  all_goals funext i; simp [nodesView, blindedView]

theorem shrink_nodes_to_fit_spec (a : Arena) :
    arena.node_arena.NodeArena.shrink_nodes_to_fit a = ok a := by
  simp [arena.node_arena.NodeArena.shrink_nodes_to_fit, alloc.vec.Vec.shrink_to_fit]


/-! ## Exact counting

`Wf` allows free slots that are not on the free list: `drain_node` leaves them behind on purpose,
when an arena is emptied into a fresh one. Arenas built only with `insert`, `remove` and
`arena[idx] = …` keep every free slot on the free list, and then `len` is exact. -/


/-- The number of occupied slots. -/
def occupied (a : Arena) : Nat :=
  ((Finset.range a.nodes.val.length).filter (fun i => (nodesView a i).isSome)).card

theorem new_tight : ∃ a, arena.node_arena.NodeArena.new = ok a ∧ Tight a :=
  ⟨_, rfl, by intro i h; simp at h⟩

theorem len_exact (a : Arena) (hwf : Wf a) (ht : Tight a) :
    ∃ r, arena.node_arena.NodeArena.len a = ok r ∧ r.val = occupied a := by
  obtain ⟨r, hr, hrv, hle⟩ := len_spec a hwf
  refine ⟨r, hr, ?_⟩
  rw [hrv]
  unfold occupied
  set n := a.nodes.val.length
  have hfree : (Finset.range n).filter (fun i => ¬ (nodesView a i).isSome) =
      (a.free.val.map (·.val)).toFinset := by
    ext i
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, Finset.mem_filter, Finset.mem_range, List.mem_toFinset, Option.isSome_iff_ne_none,
      not_not]
    constructor
    · rintro ⟨hi, hv⟩
      rcases nodesView_none.mp hv with h | h
      · exact absurd h (by simp; omega)
      · exact ht i h
    · intro hm
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.mem_map] at hm
      obtain ⟨j, hj, rfl⟩ := hm
      have := hwf.free_slot j hj
      exact ⟨(List.getElem?_eq_some_iff.mp this).1, nodesView_none.mpr (Or.inr this)⟩
  have hcard := Finset.card_filter_add_card_filter_not
    (s := Finset.range n) (p := fun i => (nodesView a i).isSome)
  rw [hfree, List.toFinset_card_of_nodup hwf.free_nodup, Finset.card_range] at hcard
  simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.length_map] at hcard
  omega

theorem insert_tight (a : Arena) (node : Node) (hwf : Wf a) (ht : Tight a) (hnf : isFree node = false)
    (hcap : a.free.val ≠ [] ∨ a.nodes.val.length < TAG) :
    ∃ idx a', arena.node_arena.NodeArena.insert a node = ok (idx, a') ∧ Tight a' := by
  unfold arena.node_arena.NodeArena.insert
  rcases List.eq_nil_or_concat a.free.val with hnil | ⟨l, x, hlx⟩
  · have hlt : a.nodes.val.length < TAG := by simp_all
    obtain ⟨idx, hidx, hidxv⟩ := Index.new_spec a.nodes.len (by simpa using hlt)
    obtain ⟨v1, hpush, hv1⟩ := push_ex a.nodes node (by simp [U32.max, U32.numBits]; omega)
    refine ⟨idx, (arena.node_arena.NodeArena.mk (v1) (a.free) (a.blinded) (a.blinded_free)), by simp [pop_nil _ hnil, hidx, hpush], ?_⟩
    intro i hi
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hv1] at hi
    rcases Nat.lt_or_ge i a.nodes.val.length with hlt' | hgeq
    · rw [List.getElem?_append_left hlt'] at hi; exact ht i hi
    · rw [List.getElem?_append_right hgeq] at hi
      rcases Nat.lt_or_ge (i - a.nodes.val.length) 1 with h1 | h1
      · have : i - a.nodes.val.length = 0 := by omega
        rw [this] at hi; simp at hi; subst hi; simp [isFree] at hnf
      · rw [List.getElem?_eq_none (by simp; omega)] at hi; cases hi
  · obtain ⟨hl, hpop⟩ := pop_concat _ _ _ (by simpa using hlx)
    obtain ⟨u, hu, huv⟩ := Index.get_spec x
    have hxfree := hwf.free_slot x (by simp [hlx])
    have hxlt : u.val < a.nodes.val.length := by
      rw [huv]; exact (List.getElem?_eq_some_iff.mp hxfree).1
    refine ⟨x, (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u node) (alloc.vec.Vec.from l hl) (a.blinded) (a.blinded_free)),
      by simp [hpop, hu, index_mut_usize_eq' _ _ hxlt], ?_⟩
    intro i hi
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq, alloc.vec.Vec.from_val] at hi ⊢
    by_cases he : i = u.val
    · subst he; simp [hxlt] at hi; subst hi; simp [isFree] at hnf
    · rw [List.getElem?_set_ne (Ne.symm he)] at hi
      have := ht i hi
      rw [hlx] at this
      simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, List.concat_eq_append, List.map_append, List.mem_append, List.map_cons, List.map_nil,
        List.mem_singleton] at this
      rcases this with h | h
      · exact h
      · exact absurd (h.trans huv.symm) he

theorem remove_tight (a : Arena) (idx : arena.node_arena.Index) (hwf : Wf a) (ht : Tight a) :
    ∃ a', arena.node_arena.NodeArena.remove a idx = ok (nodesView a idx.val, a') ∧ Tight a' := by
  obtain ⟨a', hrem, _, _, _, htight⟩ := remove_spec a idx hwf
  exact ⟨a', hrem, htight ht⟩

theorem index_mut_tight (a : Arena) (idx : arena.node_arena.Index) (n : Node)
    (h : nodesView a idx.val = some n) (ht : Tight a) :
    ∃ back, arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
        ok (n, back) ∧ ∀ n', isFree n' = false → Tight (back n') := by
  obtain ⟨hget, hnf⟩ := nodesView_some.mp h
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hlt : u.val < a.nodes.val.length := by rw [huv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.nodes.val[u.val] = n := by
    have := (List.getElem?_eq_some_iff.mp hget).2; simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, huv]; exact this
  refine ⟨fun n' => (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u n') (a.free) (a.blinded) (a.blinded_free)), ?_, ?_⟩
  · unfold arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, hu, bind_ok, index_mut_usize_eq _ _ hlt, hel]
    cases n <;> simp_all [isFree, massert]
  · intro n' hn' i hi
    simp only [mk_nodes, mk_free, mk_blinded, mk_blinded_free, alloc.vec.Vec.set_val_eq] at hi
    by_cases he : i = u.val
    · subst he; simp [hlt] at hi; subst hi; simp [isFree] at hn'
    · rw [List.getElem?_set_ne (Ne.symm he)] at hi; exact ht i hi

theorem insert_sizes (a : Arena) (hwf : Wf a) (node : Node) (idx : arena.node_arena.Index) (a' : Arena)
    (h : arena.node_arena.NodeArena.insert a node = ok (idx, a')) :
    a'.nodes.val.length ≤ a.nodes.val.length + 1 ∧
      a'.blinded = a.blinded := by
  unfold arena.node_arena.NodeArena.insert at h
  rcases List.eq_nil_or_concat a.free.val with hnil | ⟨l, x, hlx⟩
  · simp only [pop_nil _ hnil, bind_ok] at h
    revert h
    cases arena.node_arena.Index.new a.nodes.len <;> simp
    cases hp : alloc.vec.Vec.push a.nodes node <;> simp
    intro _ h; subst h
    unfold alloc.vec.Vec.push at hp
    dsimp only at hp
    split_ifs at hp
    · simp at hp; subst hp; simp
    · simp at hp
  · obtain ⟨hl, hpop⟩ := pop_concat _ _ _ (by simpa using hlx)
    obtain ⟨u, hu, huv⟩ := Index.get_spec x
    have hxmem : x ∈ a.free.val := by simp [hlx]
    have hxfree := hwf.free_slot x hxmem
    have hxlt : u.val < a.nodes.val.length := by
      rw [huv]; exact (List.getElem?_eq_some_iff.mp hxfree).1
    simp [hpop, hu, index_mut_usize_eq' _ _ hxlt] at h
    obtain ⟨-, rfl⟩ := h
    simp

theorem insert_len (a : Arena) (hwf : Wf a) (node : Node) (idx : arena.node_arena.Index) (a' : Arena)
    (h : arena.node_arena.NodeArena.insert a node = ok (idx, a')) :
    a'.nodes.val.length ≤ a.nodes.val.length + 1 := by
  exact (insert_sizes a hwf node idx a' h).1

theorem index_mut_sizes (a : Arena) (idx : arena.node_arena.Index) (n : Node) (h0 : nodesView a idx.val = some n)
    (m : Node) (back : Node → Arena)
    (h : arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx = ok (m, back))
    (n' : Node) : (back n').nodes.val.length = a.nodes.val.length ∧
      (back n').blinded = a.blinded := by
  obtain ⟨hget, hnf⟩ := nodesView_some.mp h0
  obtain ⟨u, hu, huv⟩ := Index.get_spec idx
  have hlt : u.val < a.nodes.val.length := by rw [huv]; exact (List.getElem?_eq_some_iff.mp hget).1
  have hel : a.nodes.val[u.val] = n := by
    have := (List.getElem?_eq_some_iff.mp hget).2; simp only [huv]; exact this
  have heq : arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx =
      ok (n, fun n' => (arena.node_arena.NodeArena.mk (alloc.vec.Vec.set a.nodes u n') (a.free) (a.blinded) (a.blinded_free))) := by
    unfold arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut
    simp only [hu, bind_ok, index_mut_usize_eq _ _ hlt, hel]
    cases n <;> simp_all [isFree, massert]
  rw [heq] at h; simp at h; obtain ⟨-, rfl⟩ := h; simp

theorem index_mut_len (a : Arena) (idx : arena.node_arena.Index) (n : Node) (h0 : nodesView a idx.val = some n)
    (m : Node) (back : Node → Arena)
    (h : arena.node_arena.NodeArena.Insts.CoreOpsIndexIndexMutIndexArenaSparseNode.index_mut a idx = ok (m, back))
    (n' : Node) : (back n').nodes.val.length = a.nodes.val.length := by
  exact (index_mut_sizes a idx n h0 m back h n').1

end reth_trie_sparse.spec
