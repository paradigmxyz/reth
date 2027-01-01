import RethTrieSparse.Spec.UpdRequest

/-! # The other child of a binary branch -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

/-- Both the dense sibling index and the iterator used for requesting a proof
select this same nibble. -/
structure Sibling (B : BranchData) (x z : Fin 16) (leaf c : Idx) : Prop where
  bit : (maskOf B).testBit x.val = true
  other : (maskOf B).testBit z.val = true
  ne : z ≠ x
  choices : ∀ n, n < 16 → (maskOf B).testBit n = true → n = x.val ∨ n = z.val
  child : (childrenOf B)[rank (maskOf B) z.val]? = some c
  rest : ∀ y ∈ childrenOf B, y ≠ leaf → y = c

theorem sibling_child_spec {B : BranchData} (hlen : (childrenOf B).length = popcount16 (maskOf B))
    {x : Fin 16} (hx : (maskOf B).testBit x.val = true) (h2 : popcount16 (maskOf B) = 2)
    {leaf} (hch : (childrenOf B)[rank (maskOf B) x.val]? = some leaf) :
    ∃ z c, arena.nodes.ArenaSparseNodeBranch.sibling_child B (model.nibbleU8 x) = ok c ∧ Sibling B x z leaf c := by
  have hv : (model.nibbleU8 x).val = x.val := u8OfNat_val _ _
  obtain ⟨r, hr, hnew⟩ := branch_child_idx_new_spec B.state_mask (model.nibbleU8 x) (by rw [hv]; exact x.isLt)
  rw [hv] at hr hnew
  have hbit : B.state_mask.bits.val.testBit x.val = true := hx
  have hbits := (setBits_length (maskOf B)).trans h2
  have hr2 := rank_lt_of_testBit x.isLt hx
  rw [hbits] at hr2
  let d := Usize.wrapping_sub 1#usize (UScalar.cast .Usize r)
  have hd : d.val = 1 - rank (maskOf B) x.val := by
    have hs := seek_usize_size_ge
    have h1 : (1#usize : Usize).val = 1 := by simp
    unfold d
    rw [Usize.wrapping_sub_val_eq, u8_cast_usize_val, h1, hr]
    change (1 + (UScalar.size .Usize - rank (maskOf B) x.val)) % UScalar.size .Usize = _
    rw [show 1 + (UScalar.size .Usize - rank (maskOf B) x.val) =
        1 - rank (maskOf B) x.val + UScalar.size .Usize by omega, Nat.add_mod_right, Nat.mod_eq_of_lt (by omega)]
  have hlt : d.val < (childrenOf B).length := by omega
  have hm : d.val < (setBits (maskOf B)).length := by omega
  let z : Fin 16 := ⟨_, setBits_get_lt hm⟩
  have hz : (maskOf B).testBit z.val = true := testBit_setBits_get hm
  have hrz : rank (maskOf B) z.val = d.val := rank_setBits_get hm
  have hget := List.getElem?_eq_getElem hlt
  refine ⟨z, (childrenOf B)[d.val], ?_, hx, hz, ?_, ?_, by rw [hrz]; exact hget, ?_⟩
  · unfold arena.nodes.ArenaSparseNodeBranch.sibling_child
    simp only [hnew, hbit, ite_true, bind_ok, lift, core.option.Option.expect, Result.ofOption,
      arena.branch_child_idx.BranchChildIdx.get]
    exact child_at_index hget
  · intro he; rw [he] at hrz; omega
  · intro n hn hb
    have hnr := rank_lt_of_testBit hn hb
    have hv := setBits_getElem_rank hn hb
    by_cases he : rank (maskOf B) n = rank (maskOf B) x.val
    · left
      exact hv.symm.trans (by simp only [he, setBits_getElem_rank x.isLt hx])
    · right; exact eq_of_rank_eq hn hb hm (by omega)
  · intro y hy hn
    obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hy
    have hl := (List.getElem?_eq_some_iff.mp hi).1
    by_cases he : i = rank (maskOf B) x.val
    · rw [he, hch] at hi; exact absurd (Option.some.inj hi).symm hn
    · rw [show i = d.val by omega, hget] at hi; exact (Option.some.inj hi).symm

theorem next_bit {it : alloy_trie.mask.TrieMaskIter} {x : Fin 16} (hx : it.mask.val.testBit x.val = true)
    (hlo : ∀ n < x.val, it.mask.val.testBit n = false) :
    ∃ it', alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.next it =
        ok (some (model.nibbleU8 x), it') ∧
      ∀ n, it'.mask.val.testBit n = (it.mask.val.testBit n && decide (n ≠ x.val)) := by
  have hne : it.mask.val ≠ 0 := by intro he; rw [he] at hx; simp at hx
  have hl : lowestBit it.mask.val = x.val := by
    unfold lowestBit; rw [find_range_eq hx hlo 16 x.isLt]; rfl
  unfold alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8.next
  rw [ite_eq_right hne]
  have heq : ∀ hp, u8OfNat (lowestBit it.mask.val) hp = model.nibbleU8 x := by
    intro hp; apply UScalar.eq_of_val_eq; rw [u8OfNat_val, hl, model.nibbleU8, u8OfNat_val]
  simp only [heq]
  refine ⟨_, rfl, ?_⟩
  intro n; simp only [u16OfNat_val]
  exact testBit_and_pred hx hlo n

theorem Sibling.find {B x z leaf c} (h : Sibling B x z leaf c) :
    ∃ it, core.iter.traits.iterator.Iterator.find.default
      alloy_trie.mask.TrieMaskIter.Insts.CoreIterTraitsIteratorIteratorU8
      arena.ArenaParallelSparseTrie.remove_leaf.closure.Insts.CoreOpsFunctionFnMutTupleShared6U8Bool
      ⟨B.state_mask.bits⟩ (model.nibbleU8 x) = ok (some (model.nibbleU8 z), it) := by
  have hother : B.state_mask.bits.val.testBit z.val = true := h.other
  have hne : z.val ≠ x.val := fun he => h.ne (Fin.ext he)
  have hneq : model.nibbleU8 z ≠ model.nibbleU8 x := by
    intro he; apply hne; simpa [model.nibbleU8, u8OfNat_val] using congrArg UScalar.val he
  have low : ∀ n, n < x.val → n < z.val → (maskOf B).testBit n = false := by
    intro n hn hn'
    by_contra! hb
    rcases h.choices n (by omega) (Bool.eq_true_of_not_eq_false hb) with he | he <;> omega
  unfold core.iter.traits.iterator.Iterator.find.default
  rw [show 2 ^ 16 = (65534 + 1 + 1 : Nat) by decide, model.findFuel]
  rcases Nat.lt_or_gt_of_ne hne with hz | hx
  · obtain ⟨it, hn, -⟩ := next_bit (it := ⟨B.state_mask.bits⟩) (x := z) h.other (fun n hl => low n (by omega) hl)
    simp only [hn, bind_ok, uncurry_apply_pair,
      arena.ArenaParallelSparseTrie.remove_leaf.closure.Insts.CoreOpsFunctionFnMutTupleShared6U8Bool.call_mut]
    simp [hneq]
  · obtain ⟨it, hn, hmask⟩ := next_bit (it := ⟨B.state_mask.bits⟩) (x := x) h.bit (fun n hl => low n hl (by omega))
    have hz : it.mask.val.testBit z.val = true := by rw [hmask]; simp [hother, hne]
    have hlo : ∀ n < z.val, it.mask.val.testBit n = false := by
      intro n hl
      rw [hmask]
      by_cases he : n = x.val
      · simp [he]
      · have hf : (maskOf B).testBit n = false := by
          by_contra! hb
          rcases h.choices n (by omega) (Bool.eq_true_of_not_eq_false hb) with h0 | h0 <;> omega
        unfold maskOf at hf; simp [hf]
    obtain ⟨it', hn', -⟩ := next_bit (x := z) hz hlo
    simp only [hn, bind_ok, uncurry_apply_pair,
      arena.ArenaParallelSparseTrie.remove_leaf.closure.Insts.CoreOpsFunctionFnMutTupleShared6U8Bool.call_mut,
      bne_self_eq_false, Bool.false_eq_true, ↓reduceIte]
    rw [model.findFuel]
    simp only [hn', bind_ok, uncurry_apply_pair,
      arena.ArenaParallelSparseTrie.remove_leaf.closure.Insts.CoreOpsFunctionFnMutTupleShared6U8Bool.call_mut]
    simp [hneq]

/-- The sibling is known well enough for the collapse (the condition is
vacuous if deleting this leaf would leave at least two children). -/
def OthersReady (a : Arena) (p leaf : Idx) : Prop :=
  ∀ j n B, BranchAt a p j n B → popcount16 (maskOf B) = 2 →
    ∀ c ∈ childrenOf B, c ≠ leaf → CanPromote a c

theorem OthersReady.sameShape {a b i leaf} (h : OthersReady a i leaf) (hs : SameShape a b) :
    OthersReady b i leaf := by
  intro j n B hb h2 c hm hn
  obtain ⟨n', hn', he⟩ := hs.nodesView_some hb.node
  obtain ⟨m, hm', he'⟩ := hs.nodesView_some hb.branch
  obtain ⟨C, rfl, hch, hmask⟩ := erase_branch_inv he'
  have hA : BranchAt a i j n' C := ⟨hn', by rw [← erase_branchIdxOf he]; exact hb.idx, hm'⟩
  obtain ⟨hlt, hsafe⟩ := h _ _ _ hA (by rwa [← hmask]) c (by rwa [← hch]) hn
  refine ⟨hlt, ?_⟩
  intro k r s hv
  obtain ⟨_, hm, he⟩ := hs.nodesView_some hv
  obtain ⟨_, rfl⟩ := erase_ext_inv he
  exact hsafe _ _ _ hm

theorem Sibling.ready {a : Arena} {p j n B x z leaf c} (h : Sibling B x z leaf c)
    (hat : BranchAt a p j n B) (hp : CanPromote a c) : OthersReady a p leaf := by
  intro j' n' B' hb _ y hy hn
  have he := hat.node; rw [hb.node] at he; cases he
  have he := hat.idx; rw [hb.idx] at he; cases he
  have he := hat.branch; rw [hb.branch] at he; cases he
  rw [h.rest y hy hn]; exact hp

theorem promotion_test {a c} (hok : SeekOK a) (h : CanPromote a c)
    (ho : ∃ n, nodesView a c.val = some n) : arena.child_needs_collapse_proof a c = ok false := by
  obtain ⟨n, hn⟩ := ho
  have hh := has_blinded_false hn (hok _ _ hn).2.1 (fun k r s he => h.2 k r s (he ▸ hn))
  simp [arena.child_needs_collapse_proof, revealed_index_spec, Nat.not_le_of_gt h.1,
    core.option.Option.is_none_or,
    arena.child_needs_collapse_proof.closure.Insts.CoreOpsFunctionFnOnceTupleIndexBool.call_once, hh]

/-- If the sibling cannot be promoted, the hidden node is either that sibling
or the backing branch of its extension. The extra path segment fits. -/
theorem Sibling.classify {a : Arena} {B x z leaf c} (h : Sibling B x z leaf c)
    {f ts} (hs : LiveSlots a B f ts) (hok : SeekOK a) {K : Path} {T : ATrie}
    (hv : Hides (abstract.wrap K (.branch ts)) T) (hc : Canonical T)
    {m L : Nat} (hk : KeysLen T (L - m)) (hb : L ≤ 64) :
    (arena.child_needs_collapse_proof a c = ok false ∧ CanPromote a c) ∨
    (arena.child_needs_collapse_proof a c = ok true ∧
      ∃ q r, Route (abstract.wrap K (.branch ts)) (K ++ z :: q) (.blinded r) ∧
        ∀ p : nybbles.nibbles.Nibbles, p.nibbles.length = m + K.length + 1 →
          ∃ p', arena.extend_blinded_branch_path a c p = ok p' ∧ p'.nibbles = p.nibbles ++ q) := by
  obtain ⟨c', t, hy, hslot, hne, hsub, hstub⟩ := hs.at_bit h.other
  rw [h.child] at hy; cases hy
  by_cases hT : c.val < TAG
  · have ht := hsub hT
    by_cases hh : ∀ k r s, nodesView a c.val ≠ some (.Extension k (.Blinded r) s)
    · exact .inl ⟨promotion_test hok ⟨hT, hh⟩ (subtreeAt_occ ht), hT, hh⟩
    push Not at hh
    obtain ⟨k, r, s, hn⟩ := hh
    have hkey := ((hok _ _ hn).2.2.1 _ _ _ rfl).1
    have hext := subtreeAt_extBlinded hn ht
    subst t
    have hguard : arena.has_blinded_branch a c = ok true := by
      unfold arena.has_blinded_branch; rw [index_spec _ _ _ hn, bind_ok]
    refine .inr ⟨?_, k.nibbles, model.toBytes r.bytes, route_wrap (.slot hslot hne ?_), ?_⟩
    · simp [arena.child_needs_collapse_proof, revealed_index_spec, Nat.not_le_of_gt hT,
        core.option.Option.is_none_or,
        arena.child_needs_collapse_proof.closure.Insts.CoreOpsFunctionFnOnceTupleIndexBool.call_once, hguard]
    · simpa [blindedTree] using Route.ext hkey (.here (blindedTree r))
    · intro p hl
      obtain ⟨ds, rfl, hds, hcd⟩ := hv.unwrap hc
      obtain ⟨d, hd, hrel⟩ := ViewRel.slot (sparse := true) ⟨hds, by simp⟩ hslot
      obtain ⟨d', rfl, -⟩ := Hides.ext_iff.mp hrel.hides
      have hbound : p.nibbles.length + k.nibbles.length ≤ 64 := by
        cases hcd with
        | branch h16 _ hall =>
          have hce := hall _ (List.mem_of_getElem? hd) (by simp)
          obtain ⟨u, w, hu⟩ := canonical_entry hce
          have hm := hk _ w ((abstract.mem_wrap_iff _ _ _ _).mpr ⟨z :: u, rfl,
            (abstract.mem_branch_iff h16 _ _).mpr ⟨z, _, u, hd, rfl, hu⟩⟩)
          obtain ⟨q, rfl, -⟩ := (abstract.mem_ext_iff _ _ _ _).mp hu
          simp only [List.length_append, List.length_cons] at hm; omega
      unfold arena.extend_blinded_branch_path
      simp [revealed_index_spec, Nat.not_le_of_gt hT, index_spec _ _ _ hn, nybbles.nibbles.Nibbles.extend, hbound]
  · obtain ⟨r, rfl⟩ := hstub (by omega)
    have hTagged := Nat.le_of_not_gt hT
    refine .inr ⟨?_, [], r, route_wrap (.slot hslot hne (.here _)), ?_⟩
    · simp [arena.child_needs_collapse_proof, revealed_index_spec, hTagged, core.option.Option.is_none_or]
    · intro p _
      simp [arena.extend_blinded_branch_path, revealed_index_spec, hTagged]

end reth_trie_sparse.spec
