import RethTrieSparse.Spec.CopyMove

/-! # The pruning stack: physical branches and pending dense slots -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

namespace pruning

abbrev Frame := arena.ArenaSparseSubtrie.prune.CopyFrame
abbrev Mask := alloy_trie.mask.TrieMask
abbrev Nibs := nybbles.nibbles.Nibbles

/-- After visiting d dense slots, the remaining mask contains the set nibbles
at ranks d and higher, not necessarily nibbles d and higher. -/
structure Scan (m : Nat) (remaining : Mask) (d : Nat) : Prop where
  le : d ≤ (setBits m).length
  bit : ∀ i, i < 16 → (remaining.bits.val.testBit i = true ↔ m.testBit i = true ∧ d ≤ rank m i)

theorem Scan.start (m : Mask) : Scan m.bits.val m 0 := ⟨Nat.zero_le _, by simp⟩

theorem Scan.zero {m r d} (h : Scan m r d) (hd : d = (setBits m).length) :
    alloy_trie.mask.TrieMask.first_set_bit_index r = ok none := by
  have hz : r.bits.val = 0 := by
    apply Nat.eq_of_testBit_eq; intro i
    rw [Nat.zero_testBit]
    by_cases hi : i < 16
    · cases he : r.bits.val.testBit i with
      | false => rfl
      | true =>
        obtain ⟨hb, hr⟩ := (h.bit i hi).mp he
        have := rank_lt_length hi hb; omega
    · exact Nat.testBit_lt_two_pow (lt_of_lt_of_le r.bits.hBounds (Nat.pow_le_pow_right (by omega) (by
        change 16 ≤ i; omega)))
  simp [alloy_trie.mask.TrieMask.first_set_bit_index, hz]

theorem Scan.next {m r d} (h : Scan m r d) (hd : d < (setBits m).length) :
    ∃ (x : Fin 16) (r' : Mask),
      alloy_trie.mask.TrieMask.first_set_bit_index r = ok (some (model.nibbleU8 x)) ∧
      alloy_trie.mask.TrieMask.unset_bit r (model.nibbleU8 x) = ok r' ∧
      m.testBit x.val = true ∧ rank m x.val = d ∧ Scan m r' (d + 1) := by
  let x : Fin 16 := ⟨(setBits m)[d], setBits_get_lt hd⟩
  have hx : m.testBit x.val = true := testBit_setBits_get hd
  have hr : rank m x.val = d := rank_setBits_get hd
  have hb := (h.bit _ x.isLt).mpr ⟨hx, hr.ge⟩
  have hne : r.bits.val ≠ 0 := by intro he; rw [he] at hb; simp at hb
  have hlow : ∀ i, i < x.val → r.bits.val.testBit i = false := by
    intro i hi
    cases he : r.bits.val.testBit i with
    | false => rfl
    | true =>
      obtain ⟨ht, hle⟩ := (h.bit i (hi.trans x.isLt)).mp he
      have := rank_lt_rank hi ht; omega
  have hfirst : lowestBit r.bits.val = x.val := by
    unfold lowestBit; rw [find_range_eq hb hlow 16 x.isLt]; rfl
  obtain ⟨r', he, hoff, hor⟩ := unset_bit_spec r x hb
  refine ⟨x, r', ?_, he, hx, hr, hd, ?_⟩
  · simp only [alloy_trie.mask.TrieMask.first_set_bit_index, hne, ↓reduceIte, model.nibbleU8]
    congr 2
    apply UScalar.eq_of_val_eq
    rw [u8OfNat_val, u8OfNat_val, hfirst]
  · intro i hi
    by_cases hix : i = x.val
    · subst i; simp [hoff, hr]
    · have hri := congrArg (fun z : Nat => z.testBit i) hor
      simp only [testBit_or_pow, hix, decide_false, Bool.or_false] at hri
      rw [← hri, h.bit i hi]
      by_cases hbit : m.testBit i = true
      · have hdiff : rank m i ≠ d := by
          intro h'
          have hh := setBits_get_rank hi hbit
          rw [h', ← hr, setBits_get_rank x.isLt hx] at hh
          exact hix (Option.some.inj hh.symm)
        simp [hbit]; omega
      · simp [hbit]

/-- The ghost fields recover the backing index when a frame names an extension,
and its progress through the dense children. -/
structure Job where
  frame : Frame
  branch : Idx
  pos : Nat

def Job.mask (u : Job) := u.frame.state_mask.bits.val

def Job.weight (u : Job) := (setBits u.mask).length - u.pos + 1

def work (us : List Job) := (us.map Job.weight).sum

theorem Job.weight_le (u : Job) : u.weight ≤ 17 := by
  unfold Job.weight
  have := setBits_length_le u.mask; omega

def Todo (us : List Job) (i d : Nat) := ∃ u ∈ us, u.branch.val = i ∧ u.pos ≤ d

def locations (us : List Job) := us.map (fun u => u.branch.val)

structure FrameOK (b : Arena) (σ : Image) (ρ : Origin) (u : Job) : Prop where
  data : ∃ n B, BranchAt b u.frame.new_idx u.branch n B ∧ B.state_mask = u.frame.state_mask ∧
    (childrenOf B).length = (setBits u.mask).length
  progress : Scan u.mask u.frame.remaining_child_mask u.pos
  path : u.frame.branch_logical_path.nibbles.length + height (σ (ρ u.branch.val)) ≤ 64

structure StackOK (b : Arena) (σ : Image) (ρ : Origin) (us : List Job) : Prop where
  unique : (locations us).Nodup
  frames : ∀ u ∈ us, FrameOK b σ ρ u

theorem FrameOK.live {b σ ρ u} (h : FrameOK b σ ρ u) : Live b u.branch.val := by
  obtain ⟨_, _, ha, -⟩ := h.data
  exact ⟨_, ha.branch⟩

theorem StackOK.length {b σ ρ us} (h : StackOK b σ ρ us) : us.length ≤ b.nodes.val.length := by
  have hlt : ∀ i ∈ locations us, i < b.nodes.val.length := by
    intro i hi
    obtain ⟨u, hu, rfl⟩ := List.mem_map.mp hi
    exact (h.frames _ hu).live.lt
  simpa [locations] using nodup_length_le h.unique _ hlt

theorem StackOK.prefix {b σ ρ us u} (h : StackOK b σ ρ (us ++ [u])) : StackOK b σ ρ us := by
  refine ⟨?_, fun z hz => h.frames _ (List.mem_append_left _ hz)⟩
  have hn := h.unique
  simp only [locations, List.map_append, List.nodup_append] at hn
  exact hn.1

theorem StackOK.fresh {b σ ρ us u} (h : StackOK b σ ρ (us ++ [u])) :
    ∀ v ∈ us, v.branch.val ≠ u.branch.val := by
  have hn := h.unique
  simp only [locations, List.map_append, List.nodup_append] at hn
  intro v hv
  exact hn.2.2 _ (List.mem_map_of_mem hv) _ (by simp)

structure Stepped (u v : Job) : Prop where
  logical : v.frame.new_idx = u.frame.new_idx
  path : v.frame.branch_logical_path = u.frame.branch_logical_path
  mask : v.frame.state_mask = u.frame.state_mask
  branch : v.branch = u.branch
  pos : v.pos = u.pos + 1

theorem FrameOK.advance {b σ ρ u v} (h : FrameOK b σ ρ u) (step : Stepped u v)
    (hr : Scan u.mask v.frame.remaining_child_mask (u.pos + 1)) : FrameOK b σ ρ v := by
  have hm : v.mask = u.mask := by rw [Job.mask, step.mask]; rfl
  refine ⟨?_, by rw [hm, step.pos]; exact hr, by rw [step.path, step.branch]; exact h.path⟩
  rw [step.logical, step.branch, step.mask, hm]
  exact h.data

theorem StackOK.advance {b σ ρ us u v} (h : StackOK b σ ρ (us ++ [u])) (step : Stepped u v)
    (hv : FrameOK b σ ρ v) : StackOK b σ ρ (us ++ [v]) := by
  refine ⟨by simpa [locations, step.branch] using h.unique, ?_⟩
  intro w hw
  rcases List.mem_append.mp hw with hw | hw
  · exact h.prefix.frames _ hw
  · simp at hw; subst w; exact hv


theorem Stepped.decreases {u v : Job} (h : Stepped u v) (hl : u.pos < (setBits u.mask).length) :
    v.weight + 1 = u.weight := by
  have hm : v.mask = u.mask := by rw [Job.mask, h.mask]; rfl
  rw [Job.weight, Job.weight, h.pos, hm]
  omega

theorem Todo.last (us : List Job) (u : Job) (i d : Nat) :
    Todo (us ++ [u]) i d ↔ Todo us i d ∨ u.branch.val = i ∧ u.pos ≤ d := by
  simp only [Todo, List.mem_append, List.mem_singleton]
  constructor
  · rintro ⟨w, hm | rfl, hw⟩
    · exact .inl ⟨_, hm, hw⟩
    · exact .inr hw
  · rintro (⟨_, hm, he⟩ | he)
    · exact ⟨_, .inl hm, he⟩
    · exact ⟨_, .inr rfl, he⟩

theorem Stepped.todo {b σ ρ us u v} (h : Stepped u v) (hs : StackOK b σ ρ (us ++ [u])) (i d : Nat) :
    Todo (us ++ [v]) i d ↔ Todo (us ++ [u]) i d ∧ ¬ (i = u.branch.val ∧ d = u.pos) := by
  rw [Todo.last, Todo.last, h.branch, h.pos]
  by_cases hi : i = u.branch.val
  · subst i
    have hne : ¬ Todo us u.branch.val d := by
      rintro ⟨w, hw, he, -⟩
      exact hs.fresh _ hw he
    simp [hne]; omega
  · simp [hi, Ne.symm hi]

theorem next_none {b σ ρ u} (h : FrameOK b σ ρ u) (hd : u.pos = (setBits u.mask).length) :
    arena.ArenaSparseSubtrie.prune.CopyFrame.next_child u.frame b = ok (none, u.frame) := by
  obtain ⟨_, _, ha, -⟩ := h.data
  simp [arena.ArenaSparseSubtrie.prune.CopyFrame.next_child,
    branch_data_spec _ _ _ _ _ ha.node ha.idx ha.branch, h.progress.zero hd,
    core.option.Option.Insts.CoreOpsTry_traitTry.branch,
    core.option.Option.Insts.CoreOpsTry_traitFromResidualOptionNever.from_residual]

theorem next_some {b σ ρ u} (h : FrameOK b σ ρ u) (hd : u.pos < (setBits u.mask).length) :
    ∃ (v : Job) (i : Usize) (x : Fin 16) (c : Child) (n : Node) (B : BranchData),
      arena.ArenaSparseSubtrie.prune.CopyFrame.next_child u.frame b =
        ok (some (i, model.nibbleU8 x, c), v.frame) ∧
      Stepped u v ∧ FrameOK b σ ρ v ∧ i.val = u.pos ∧
      BranchAt b v.frame.new_idx u.branch n B ∧ (childrenOf B)[u.pos]? = some c ∧
      rank (maskOf B) x.val = u.pos ∧ (maskOf B).testBit x.val = true := by
  obtain ⟨n, B, ha, hm, hl⟩ := h.data
  obtain ⟨x, r', hnext, hclear, hbit, hrank, hscan⟩ := h.progress.next hd
  have hm' : maskOf B = u.mask := by rw [maskOf, hm]; rfl
  obtain ⟨d, hnew, hdv⟩ := dense_pos (B := B) (x := x) (by rwa [hm'])
  rw [hm] at hnew
  rw [hm', hrank] at hdv
  have hlt : u.pos < (childrenOf B).length := by rwa [hl]
  have hc := List.getElem?_eq_getElem hlt
  let c := (childrenOf B)[u.pos]
  have hread := smallvec_index_spec B.children d c (by rw [hdv]; exact hc)
  let v : Job := ⟨{ u.frame with remaining_child_mask := r' }, u.branch, u.pos + 1⟩
  have step : Stepped u v := ⟨rfl, rfl, rfl, rfl, rfl⟩
  refine ⟨v, UScalar.cast .Usize d, x, c, n, B, ?_, step, h.advance step hscan,
    by rw [u8_cast_usize_val, hdv], ha, hc, by rwa [hm'], by rwa [hm']⟩
  simp [arena.ArenaSparseSubtrie.prune.CopyFrame.next_child,
    branch_data_spec _ _ _ _ _ ha.node ha.idx ha.branch, hnext, hclear, hnew, hread,
    core.option.Option.Insts.CoreOpsTry_traitTry.branch, core.option.Option.expect, Result.ofOption,
    arena.branch_child_idx.BranchChildIdx.get, v]

/-- The frame names the logical node; the backing index is tracked separately.
The incoming key-length bound gives the concrete push one free nibble. -/
theorem push_path (p : Nibs) (x : Fin 16) (h : p.nibbles.length < 64) :
    ∃ p', nybbles.nibbles.Nibbles.push p (model.nibbleU8 x) = ok p' ∧
      p'.nibbles.length = p.nibbles.length + 1 := by
  have hv : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  simp [nybbles.nibbles.Nibbles.push, hv, x.isLt, nybbles.nibbles.Nibbles.push_unchecked, h]


def countLeaf (n : Node) (num : U64) : U64 :=
  match n with
  | .Leaf .. => num.wrapping_add 1#u64
  | _ => num

/-- Either no new work, or exactly one fresh branch with every slot pending. -/
structure Prepared (b d : Arena) (σ : Image) (η : Origin) (us : List Job) : Prop where
  valid : StackOK d σ η us
  fresh : ∀ u ∈ us, ¬ Live b u.branch.val
  pending : ∀ i B, nodesView d i = some (.Branch B) → ¬ Live b i → ∀ k, Todo us i k
  small : us.length ≤ 1

theorem Prepared.weight {b d σ η us} (h : Prepared b d σ η us) : work us ≤ 17 := by
  have := h.small
  cases us with
  | nil => simp [work]
  | cons u us =>
    cases us with
    | nil => simpa [work] using u.weight_le
    | cons => simp at this

theorem Prepared.not_old {b d σ η us} (h : Prepared b d σ η us) {i} (hi : Live b i) (k : Nat) :
    ¬ Todo us i k := by
  rintro ⟨u, hu, rfl, -⟩
  exact h.fresh u hu hi

theorem one_job {b d : Arena} {σ : Image} {η : Origin} {z j n B} (hat : BranchAt d z j n B)
    (hf : ¬ Live b j.val) (path : Nibs) (hpath : path.nibbles.length + height (σ (η j.val)) ≤ 64)
    (hl : (childrenOf B).length = (setBits (maskOf B)).length)
    (hall : ∀ i C, nodesView d i = some (.Branch C) → ¬ Live b i → i = j.val) :
    Prepared b d σ η [⟨⟨z, path, B.state_mask, B.state_mask⟩, j, 0⟩] := by
  refine ⟨⟨by simp [locations], ?_⟩, ?_, ?_, by simp⟩
  · intro u hu; simp only [List.mem_singleton] at hu; subst u
    exact ⟨⟨_, _, hat, rfl, hl⟩, Scan.start _, hpath⟩
  · intro u hu; simp only [List.mem_singleton] at hu; subst u; exact hf
  · intro i C hi hne k
    exact ⟨_, .head _, (hall _ _ hi hne).symm, Nat.zero_le _⟩

theorem Placed.no_branch {A a a' b d ρ η y z n m} (h : Placed A a a' b d ρ η y z n m) (σ : Image)
    (he : branchIdxOf m z = none) : Prepared b d σ η [] := by
  refine ⟨⟨by simp [locations], by simp⟩, by simp, ?_, by simp⟩
  intro i B hi hne k
  rcases h.span i ⟨_, hi⟩ hne with rfl | ⟨j, hj, -⟩
  · rw [h.here] at hi; cases hi; contradiction
  · obtain ⟨_, _, rfl⟩ := extSlot_some hj; contradiction

theorem prepare_none {d : Arena} {z : Idx} {n} (hn : nodesView d z.val = some n)
    (he : branchIdxOf n z = none) (path : Nibs) (num : U64) :
    arena.ArenaSparseSubtrie.prune.prepare_retained_node d z path num = ok (none, countLeaf n num) := by
  simp only [arena.ArenaSparseSubtrie.prune.prepare_retained_node, branch_idx_spec d z n hn,
    he, bind_ok, core.option.Option.is_none, Option.isNone_none, ↓reduceIte, index_spec d z n hn]
  cases n <;> simp [countLeaf, lift]

theorem Placed.prepare {A a a' b d ρ η y z n m} (h : Placed A a a' b d ρ η y z n m)
    {σ} (hr : Realizes A σ) (src : Source A a) (path : Nibs) (num : U64)
    (ht : path.nibbles.length + height (σ y.val) ≤ 64) :
    ∃ (o : Option Frame) (us : List Job),
      arena.ArenaSparseSubtrie.prune.prepare_retained_node d z path num = ok (o, countLeaf m num) ∧
      us.map Job.frame = o.toList ∧ Prepared b d σ η us := by
  have hy := src.old _ _ h.pull.head
  cases hi : branchIdxOf m z with
  | none => exact ⟨none, [], prepare_none h.here hi path num, rfl, h.no_branch _ hi⟩
  | some j =>
    have hkind := h.move
    cases hkind with
    | same hnone =>
      rcases branchIdxOf_kind hi with ⟨B, rfl⟩ | ⟨k, ch, s, rfl⟩
      · simp only [branchIdxOf, Option.some.injEq] at hi; subst j
        have hat : BranchAt d z z (.Branch B) B := ⟨h.here, rfl, h.here⟩
        have hl := ((hr.seek _ _ hy).2.2.2 B rfl).1
        refine ⟨some ⟨z, path, B.state_mask, B.state_mask⟩, [⟨_, z, 0⟩], ?_, rfl,
          one_job hat h.fresh path (by rw [h.root]; exact ht) hl ?_⟩
        · simp [arena.ArenaSparseSubtrie.prune.prepare_retained_node,
            branch_idx_spec _ _ _ h.here, branchIdxOf, core.option.Option.is_none,
            branch_data_spec d z _ z B h.here rfl h.here, index_spec d z _ h.here,
            extension_key_spec, countLeaf]
        · intro i C hi hne
          simpa [Within, extSlot] using h.span _ ⟨_, hi⟩ hne
      · cases ch <;> contradiction
    | @backed k s old q B hb hf hnew hor =>
      simp only [branchIdxOf, Option.some.injEq] at hi; subst j
      have hat : BranchAt d z q (.Extension k (.Revealed q) s) B := ⟨h.here, rfl, hnew⟩
      have hl := ((hr.seek _ _ hb).2.2.2 B rfl).1
      rw [hr.ext hy, height] at ht
      have hlen : path.nibbles.length + k.nibbles.length ≤ 64 := by omega
      let path' : Nibs := ⟨path.nibbles ++ k.nibbles, by rw [List.length_append]; exact hlen⟩
      have hpath : path'.nibbles.length + height (σ (η q.val)) ≤ 64 := by
        rw [hor]; simp only [path', List.length_append]; omega
      refine ⟨some ⟨z, path', B.state_mask, B.state_mask⟩, [⟨_, q, 0⟩], ?_, rfl,
        one_job hat hf path' hpath hl ?_⟩
      · simp [arena.ArenaSparseSubtrie.prune.prepare_retained_node, branch_idx_spec _ _ _ h.here,
          branchIdxOf, core.option.Option.is_none, branch_data_spec d z _ q B h.here rfl hnew,
          index_spec d z _ h.here, extension_key_spec, nybbles.nibbles.Nibbles.extend, hlen, countLeaf, path']
      · intro i C hi hne
        rcases h.span _ ⟨_, hi⟩ hne with rfl | ⟨j, hj, he⟩
        · rw [h.here] at hi; cases hi
        · simp only [extSlot, Option.some.injEq] at hj; subst j; exact he

end pruning
end reth_trie_sparse.spec
