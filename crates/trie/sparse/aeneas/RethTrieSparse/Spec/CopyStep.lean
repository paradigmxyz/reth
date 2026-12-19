import RethTrieSparse.Spec.CopyRows

/-! # One child of a retained branch: mark, cut or move -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

/-- A successful `CopyFrame::next_child` picks one outstanding edge. -/
structure Visit (b : Arena) (σ : Image) (ρ : Origin) (u v : Job) (i : Usize) (x : Fin 16)
    (c : Child) (n : Node) (B : BranchData) : Prop where
  lt : u.pos < (setBits u.mask).length
  step : Stepped u v
  frame : FrameOK b σ ρ v
  idx : i.val = u.pos
  branch : BranchAt b v.frame.new_idx u.branch n B
  get : (childrenOf B)[u.pos]? = some c
  rankEq : rank (maskOf B) x.val = u.pos
  bit : (maskOf B).testBit x.val = true

theorem Visit.refAt {b σ ρ u v i x c n B} (h : Visit b σ ρ u v i x c n B) :
    RefAt b u.branch.val u.pos c := ⟨_, h.branch.branch, _, rfl, h.get⟩

theorem todo_head (us : List Job) (u : Job) : Todo (us ++ [u]) u.branch.val u.pos :=
  ⟨u, by simp, rfl, le_rfl⟩

namespace Copying

variable {A a b : Arena} {σ : Image} {ρ : Origin} {root newRoot : Idx} {cutoff : Epoch}
  {m : Marks} {κ : Owners} {us : List Job} {u v : Job} {i : Usize} {x : Fin 16} {c : Child} {n : Node}
  {B : BranchData}
  (h : Copying A σ root cutoff newRoot a b ρ m κ (us ++ [u]))
  (input : Input A σ root)
  (visit : Visit b σ ρ u v i x c n B)

include h in
theorem pop (hd : u.pos = (setBits u.mask).length) :
    Copying A σ root cutoff newRoot a b ρ m κ us ∧ budget a us < budget a (us ++ [u]) := by
  refine ⟨⟨h.layout, h.table, h.stack.prefix, h.rows.pop (h.stack.frames _ (by simp)) hd, h.live, h.rootEq⟩, ?_⟩
  rw [budget, budget, work_last, Job.weight]; omega

include h visit in
theorem pending :
    RefAt A (ρ u.branch.val) u.pos c ∧ (c.val < TAG → Live a c.val) :=
  h.rows.pending visit.refAt (todo_head _ _)

include h input visit in
theorem hidden (ht : TAG ≤ c.val) :
    ∃ m', arena.node_arena.BlindedMarks.mark m c = ok m' ∧
      Copying A σ root cutoff newRoot a b ρ m' κ (us ++ [v]) ∧
      budget a (us ++ [v]) < budget a (us ++ [u]) := by
  obtain ⟨m', he, hl, hm⟩ := mark_spec m c ht h.table.size
  have hr := h.table.live input.sound.real (h.pending visit).1 ht
  exact ⟨m', he, ⟨h.layout, h.table.mark hr hl hm, h.stack.advance visit.step visit.frame,
    h.rows.mark (visit.step.todo h.stack) visit.refAt (todo_head _ _) ht hm, h.live, h.rootEq⟩,
    visit.step.less visit.lt le_rfl⟩

include h input visit in
theorem read (ht : c.val < TAG) :
    ∃ path node r ep, nybbles.nibbles.Nibbles.push v.frame.branch_logical_path (model.nibbleU8 x) = ok path ∧
      nodesView a c.val = some node ∧ stateOf node = some (.Cached r ep) ∧
      arena.node_state_ref a c = ok (some (.Cached r ep)) ∧ Detached A a c.val ∧
      path.nibbles.length + height (σ c.val) ≤ 64 := by
  obtain ⟨href, hl⟩ := h.pending visit
  have child := ref_child href ht
  have hbound := visit.frame.path
  rw [visit.step.branch] at hbound
  have hlt := input.sound.real.lower child
  obtain ⟨path, hp, hlen⟩ := push_path v.frame.branch_logical_path x (by omega)
  obtain ⟨node, r, ep, hn, hs⟩ := input.cached _ _ _ href ht
  have hx := h.layout.src.read (hl ht) hn
  have hns := (input.forest.seek _ _ hn).2.1
  refine ⟨path, node, r, ep, hp, hx, hs, by rw [node_state_ref_plain _ _ _ hx hns, hs], ?_, by omega⟩
  intro j hj hchild
  have he := input.forest.uniq _ _ _ hchild child
  exact h.layout.origins.disjoint _ (RefAt_live visit.refAt) (he ▸ hj)

include h input visit in
theorem prune {node r ep} (ht : c.val < TAG) (hn : nodesView a c.val = some node)
    (hs : stateOf node = some (.Cached r ep)) (hold : ep < cutoff) (hdet : Detached A a c.val) :
    ∃ (z : Child) (b1 : Arena) (m' : Marks) (write : BranchData → Arena) (put : Child → ChildVec)
      (a1 a' : Arena) (κ' : Owners),
      arena.node_arena.NodeArena.insert_blinded b r = ok (z, b1) ∧
      arena.node_arena.BlindedMarks.mark m z = ok m' ∧
      arena.branch_data_mut b1 v.frame.new_idx = ok (B, write) ∧
      smallvec.SmallVec.Insts.CoreOpsIndexIndexMut.index_mut (Array.Insts.SmallvecArray Child 16#usize)
        (core.slice.index.SliceIndexUsizeSlice Child) B.children i = ok (c, put) ∧
      arena.node_arena.NodeArena.drain_node a c = ok (node, a1) ∧
      (match extSlot node with
       | none => a' = a1
       | some j => ∃ x, arena.node_arena.NodeArena.drain_node a1 j = ok (x, a')) ∧
      Copying A σ root cutoff newRoot a' (write { B with children := put z }) ρ m' κ' (us ++ [v]) ∧
      budget a' (us ++ [v]) < budget a (us ++ [u]) := by
  have hsrc := h.layout.src
  have hpos := Live.pos (a := a) (i := c.val) ⟨_, hn⟩
  obtain ⟨z, b1, hins, hw, hz, hnone, htable, hv, hnodes, hsize⟩ :=
    insert_blinded_sizes b r h.layout.wf (.inr (by have := h.layout.room.trans h.layout.capSide; omega))
  obtain ⟨m', hmark, hlen, hbits⟩ := mark_spec m z hz h.table.size
  have hat : BranchAt b1 v.frame.new_idx u.branch n B :=
    ⟨by rw [hv]; exact visit.branch.node, visit.branch.idx, by rw [hv]; exact visit.branch.branch⟩
  obtain ⟨write, put, hwrite, hput, patch⟩ := patch_spec hw hat i (y := c) (by rw [visit.idx]; exact visit.get) z
  rw [visit.idx] at patch
  obtain ⟨a1, a', hdrain, hchild, hpull⟩ := discard_spec hsrc input.forest.seek input.forest.uniq hn hdet
  let κ' := Function.update κ (z.val - TAG) (ρ u.branch.val, u.pos)
  obtain ⟨hreg, hlater⟩ := h.table.insert input.sound.real hv hnone htable hlen hbits ρ (ρ u.branch.val) u.pos
  have lay := h.layout.drop hpull hw hv hnodes hsize
  have rows := h.rows.table hv hlater
  have hdone : Finished A cutoff b1 ρ m' κ' (ρ u.branch.val) u.pos c z :=
    .pruned ht (hsrc.old _ _ hn) hs hold hz (by rw [htable, Function.update_self])
      ((hbits _).mpr (.inr rfl)) (Function.update_self _ _ _)
  have hrows := rows.repair input hsrc lay.origins (visit.step.todo h.stack) hpull (h.pending visit).1
    (RefAt_live (show RefAt b1 u.branch.val u.pos c from ⟨_, hat.branch, _, rfl, visit.get⟩)) patch hdone
  have hstack := (h.stack.advance visit.step visit.frame).later (d := b1) (η := ρ)
    (fun _ _ => ⟨by rw [hv], rfl⟩)
  refine ⟨z, b1, m', write, put, a1, a', κ', hins, hmark, hwrite, hput, hdrain, hchild,
    ⟨patch.layout lay, hreg.same patch.view, patch.stack hstack, hrows, ?_, h.rootEq⟩,
    visit.step.less visit.lt (by have := hpull.count; omega)⟩
  exact (patch.live _).mpr (by rw [Live, hv]; exact h.live)


include h input visit in
theorem keep {node r ep} (ht : c.val < TAG) (hn : nodesView a c.val = some node)
    (hs : stateOf node = some (.Cached r ep)) (hkeep : ¬ ep < cutoff) (hdet : Detached A a c.val)
    (path : Nibs) (hpath : path.nibbles.length + height (σ c.val) ≤ 64) (num : U64) :
    ∃ (z : Idx) (d a' : Arena) (o : Option Frame) (num' : U64) (more : List Job) (η : Origin)
      (write : BranchData → Arena) (put : Child → ChildVec),
      arena.move_node b a c = ok (z, d, a') ∧
      arena.ArenaSparseSubtrie.prune.prepare_retained_node d z path num = ok (o, num') ∧
      more.map Job.frame = o.toList ∧ arena.node_arena.BranchChild.revealed z = ok z ∧
      arena.branch_data_mut d v.frame.new_idx = ok (B, write) ∧
      smallvec.SmallVec.Insts.CoreOpsIndexIndexMut.index_mut (Array.Insts.SmallvecArray Child 16#usize)
        (core.slice.index.SliceIndexUsizeSlice Child) B.children i = ok (c, put) ∧
      Copying A σ root cutoff newRoot a' (write { B with children := put z }) η m κ ((us ++ [v]) ++ more) ∧
      budget a' ((us ++ [v]) ++ more) < budget a (us ++ [u]) := by
  have hsrc := h.layout.src
  obtain ⟨z, d, a', η, moved, hmove, e⟩ := move_node_spec hsrc input.forest.seek input.forest.uniq
    h.layout.wf h.layout.dense h.layout.origins hn hdet (h.layout.cap input.sound.wf)
  obtain ⟨o, more, hprep, hframes, hp⟩ := e.prepare input.sound.real hsrc path num hpath
  have hat : BranchAt d v.frame.new_idx u.branch n B :=
    ⟨e.kept visit.branch.node, visit.branch.idx, e.kept visit.branch.branch⟩
  obtain ⟨write, put, hwrite, hput, patch⟩ := patch_spec e.wf hat i (y := c) (by rw [visit.idx]; exact visit.get) z
  rw [visit.idx] at patch
  have lay := h.layout.place e
  have hreg := h.table.same e.blind
  have adv := visit.step.add h.stack hp
  have hold := (h.pending visit).1
  have href : RefAt A (η u.branch.val) u.pos c := by
    rw [(e.old _ (RefAt_live visit.refAt)).2]; exact hold
  have hdone : Finished A cutoff d η m κ (η u.branch.val) u.pos c z :=
    .copied ht (hsrc.old _ _ hn) hs hkeep e.tag ⟨_, e.here⟩ e.root
  have hrows := (h.rows.place hsrc e hp).repair input hsrc lay.origins adv e.pull href
    ⟨_, hat.branch⟩ patch hdone
  have hstack := (h.stack.advance visit.step visit.frame).add e.old hp
  obtain ⟨hroot, hη⟩ := e.old _ h.live
  refine ⟨z, d, a', o, countLeaf moved num, more, η, write, put, hmove, hprep, hframes, revealed_spec z e.tag,
    hwrite, hput, ⟨patch.layout lay, hreg.same patch.view, patch.stack hstack, hrows, ?_, hη.trans h.rootEq⟩,
    visit.step.more visit.lt e.pull hp⟩
  exact (patch.live _).mpr (by rw [Live, hroot]; exact h.live)

end Copying
end pruning
end reth_trie_sparse.spec
