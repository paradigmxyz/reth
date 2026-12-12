import RethTrieSparse.Spec.RevealLayout

/-! # Decoding a proof node and allocating fresh blinded children -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

abbrev ProofNode := reth_trie_common.trie.ProofTrieNode
abbrev ProofBranch := alloy_trie.nodes.branch.BranchNode

/-- The mask and RLP stack of an incoming branch describe the given sixteen children.
Only the prefix used by the decoder matters. -/
structure BranchProof (B : ProofBranch) (ts : List ATrie) : Prop where
  len : ts.length = 16
  room : (setBits B.state_mask.bits.val).length ≤ B.stack.val.length
  present : ∀ i, i < 16 → B.state_mask.bits.val.testBit i = true →
    ∃ r t, B.stack.val[rank B.state_mask.bits.val i]? = some r ∧ ts[i]? = some t ∧ MatchesRef r t
  absent : ∀ i, i < 16 → B.state_mask.bits.val.testBit i = false → ts[i]? = some .empty

/-- An individual proof node, before considering any adjacent extension child. -/
inductive Describes : alloy_trie.nodes.TrieNode → ATrie → Prop where
  | leaf (l : alloy_trie.nodes.leaf.LeafNode) (small : l.value.val.length < 2 ^ 30) :
      Describes (.Leaf l) (.leaf l.key.nibbles (model.toBytes l.value.val))
  | branch {B ts} (proof : BranchProof B ts) : Describes (.Branch B) (.branch ts)
  | ext (e : alloy_trie.nodes.extension.ExtensionNode) {t}
      (key : e.key.nibbles ≠ []) (ref : MatchesRef e.child t) : Describes (.Extension e) (.ext e.key.nibbles t)

/-- The only recursive call decodes the supplied branch below an extension. -/
def Paired (p : ProofNode) (q : Option ProofNode) (t : ATrie) : Prop :=
  Describes p.node t ∧ ∀ child, q = some child →
    ∃ e B ts, p.node = .Extension e ∧ child.node = .Branch B ∧ t = .ext e.key.nibbles (.branch ts) ∧
      BranchProof B ts

/-- Loop invariant for pushing the first `i` proof references into the side table.
Every issued handle was free before this loop, and is now live and unique. -/
structure Collected (a : Arena) (rs : List RlpNode) (b : Arena) (cs : List Child) (i : Nat) : Prop where
  wf : Wf b
  nodes : b.nodes = a.nodes
  blind : BlindedLe a b
  bound : b.blinded.val.length ≤ a.blinded.val.length + i
  len : cs.length = i
  nodup : cs.Nodup
  entry : ∀ (d : Nat) (c : Child), cs[d]? = some c → TAG ≤ c.val ∧ blindedView a (c.val - TAG) = none ∧
    ∃ r, rs[d]? = some r ∧ blindedView b (c.val - TAG) = some r

theorem blind_extends {a b i r} (hn : blindedView a i = none)
    (he : blindedView b = Function.update (blindedView a) i (some r)) : BlindedLe a b := by
  intro j s hs
  have hne : j ≠ i := by rintro rfl; rw [hn] at hs; contradiction
  rw [he, Function.update_of_ne hne, hs]

theorem Collected.push {a b b' rs cs i r} {c : Child} (h : Collected a rs b cs i) (hr : rs[i]? = some r)
    (hw : Wf b') (ht : TAG ≤ c.val) (hn : blindedView b (c.val - TAG) = none)
    (he : blindedView b' = Function.update (blindedView b) (c.val - TAG) (some r))
    (hv : b'.nodes = b.nodes) (hl : b'.blinded.val.length ≤ b.blinded.val.length + 1) :
    Collected a rs b' (cs ++ [c]) (i + 1) := by
  have hb := blind_extends hn he
  have fresh : blindedView a (c.val - TAG) = none := by
    cases hh : blindedView a (c.val - TAG) with
    | none => rfl
    | some x => rw [h.blind _ _ hh] at hn; contradiction
  have hc : c ∉ cs := by
    intro hm
    obtain ⟨_, hd⟩ := List.mem_iff_getElem?.mp hm
    obtain ⟨-, -, _, -, hh⟩ := h.entry _ _ hd
    rw [hh] at hn; contradiction
  refine ⟨hw, hv.trans h.nodes, fun _ _ hx => hb _ _ (h.blind _ _ hx),
    by have := h.bound; omega, by simp [h.len], ?_, ?_⟩
  · exact List.nodup_append.mpr ⟨h.nodup, by simp, by rintro x hx y hy he; simp only [List.mem_singleton] at hy; exact hc ((he.trans hy) ▸ hx)⟩
  · intro d x hx
    by_cases hd : d < cs.length
    · rw [List.getElem?_append_left hd] at hx
      obtain ⟨ht', hn', y, hy, hy'⟩ := h.entry d x hx
      exact ⟨ht', hn', y, hy, hb _ _ hy'⟩
    · have := (List.getElem?_eq_some_iff.mp hx).1
      simp only [List.length_append, List.length_singleton] at this
      have heq : d = cs.length := by omega
      rw [heq, List.getElem?_append_right (le_refl _), Nat.sub_self] at hx
      simp only [List.getElem?_cons_zero, Option.some.injEq] at hx
      subst x
      exact ⟨ht, fresh, r, by rw [heq, h.len, hr], by rw [he, Function.update_self]⟩

theorem collect_spec (a : Arena) (hw : Wf a) (rs : Slice RlpNode)
    (cap : a.blinded.val.length + rs.val.length ≤ TAG) (cs : ChildVec) (empty : cs.items.val = []) :
    arena.nodes.ArenaSparseNode.from_proof_node_loop a rs cs 0#usize ⦃ x =>
      Collected a rs.val x.1 x.2.items.val rs.val.length ⦄ := by
  unfold arena.nodes.ArenaSparseNode.from_proof_node_loop
  apply loop.spec_decr_nat (fun x => rs.val.length - x.2.2.val)
    (fun x => x.2.2.val ≤ rs.val.length ∧ Collected a rs.val x.1 x.2.1.items.val x.2.2.val)
  · rintro ⟨b, xs, i⟩ ⟨hle, h⟩
    dsimp only at hle h ⊢
    unfold arena.nodes.ArenaSparseNode.from_proof_node_loop.body
    dsimp only
    by_cases hi : i.val < rs.val.length
    · rw [ite_eq_left (by rw [UScalar.lt_equiv, Slice.len_val]; exact hi)]
      rw [slice_index_ok _ _ hi, bind_ok, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, bind_ok]
      obtain ⟨c, b', he, hw', ht, hn, hb, -, hv, hl⟩ :=
        insert_blinded_sizes b rs.val[i.val] h.wf (.inr (by have := h.bound; omega))
      obtain ⟨j, hj, hjv⟩ := usize_add_one i (by have := rs.property; have := usize_max_lt_size; omega)
      have hlt : xs.items.val.length < Usize.max := by rw [h.len]; have := rs.property; omega
      simp only [he, bind_ok, uncurry_apply_pair, smallvec.SmallVec.push, hlt, ↓reduceDIte,
        hj, spec_ok, Slice.from_val, hjv]
      exact ⟨⟨by omega, h.push (List.getElem?_eq_getElem hi) hw' ht hn hb hv hl⟩, by omega⟩
    · rw [ite_eq_right (by rw [UScalar.lt_equiv, Slice.len_val]; exact hi), spec_ok]
      exact (show i.val = rs.val.length by omega) ▸ h
  · simp only [empty]
    exact ⟨Nat.zero_le _, hw, rfl, fun _ _ h => h, by simp, rfl, by simp, by simp⟩


theorem proof_stack (B : ProofBranch) {ts} (hp : BranchProof B ts) :
    ∃ n rs, alloy_trie.mask.TrieMask.count_bits B.state_mask = ok n ∧
      alloc.vec.Vec.index (core.slice.index.SliceIndexRangeToUsizeSlice RlpNode) B.stack
        ⟨UScalar.cast .Usize n⟩ = ok rs ∧
      rs.val = B.stack.val.take (setBits B.state_mask.bits.val).length ∧
      rs.val.length = (setBits B.state_mask.bits.val).length := by
  obtain ⟨n, hn, hv⟩ : ∃ n, alloy_trie.mask.TrieMask.count_bits B.state_mask = ok n ∧
      (UScalar.cast .Usize n).val = (setBits B.state_mask.bits.val).length := by
    unfold alloy_trie.mask.TrieMask.count_bits
    refine ⟨_, rfl, ?_⟩
    rw [u8_cast_usize_val, u8OfNat_val, setBits_length]
  have hle : (UScalar.cast .Usize n).val ≤ B.stack.slice.length := by rw [hv]; exact hp.room
  have hx : ∃ rs, alloc.vec.Vec.index (core.slice.index.SliceIndexRangeToUsizeSlice RlpNode)
      B.stack ⟨UScalar.cast .Usize n⟩ = ok rs ∧
      rs.val = B.stack.val.take (setBits B.state_mask.bits.val).length := by
    simp only [alloc.vec.Vec.index, core.slice.index.SliceIndexRangeToUsizeSlice.index, hle, ↓reduceIte]
    exact ⟨_, rfl, by simp [List.slice, hv, alloc.vec.Vec.val]⟩
  obtain ⟨rs, he, hr⟩ := hx
  exact ⟨n, rs, hn, he, hr, by rw [hr, List.length_take, min_eq_left hp.room]⟩

theorem Collected.branch {a b σ rs ts} {B : BranchData} (h : Sound a σ) (P : ProofBranch)
    (hp : BranchProof P ts) (hm : B.state_mask = P.state_mask)
    (hr : rs = P.stack.val.take (setBits P.state_mask.bits.val).length)
    (hc : Collected a rs b (childrenOf B) (setBits P.state_mask.bits.val).length) :
    Sound b σ ∧ Grows a σ b σ ∧ BranchImage b σ B ts ∧ FreshRefs b (.Branch B) := by
  have hv : nodesView b = nodesView a := by unfold nodesView; rw [hc.nodes]
  have hm' : maskOf B = P.state_mask.bits.val := by rw [maskOf, hm]
  refine ⟨h.extendTable hc.wf hv hc.blind, ⟨fun _ _ hn => ⟨by rwa [hv], rfl⟩, hc.blind⟩,
    ⟨hp.len, by rw [hm']; exact hc.len, ?_, ?_⟩, ?_⟩
  · intro i hi hbit
    rw [hm'] at hbit ⊢
    obtain ⟨r, t, hr', ht, hm⟩ := hp.present _ hi hbit
    have hd := rank_lt_of_testBit hi hbit
    have hdc := hd
    rw [← hc.len] at hdc
    have he := List.getElem?_eq_getElem hdc
    obtain ⟨htag, -, s, hs, hv⟩ := hc.entry _ _ he
    rw [hr, List.getElem?_take_of_lt hd, hr'] at hs
    cases hs
    exact ⟨_, _, he, ht, by rw [Target, ite_eq_left htag]; exact ⟨_, hv, hm⟩⟩
  · rw [hm']; exact hp.absent
  · rintro d c ⟨B', he, hd⟩ ht
    cases he
    obtain ⟨-, hnone, -⟩ := hc.entry _ _ hd
    refine ⟨?_, ?_⟩
    · rintro k ⟨_, he, hk⟩
      cases he
      obtain ⟨_, hd'⟩ := List.getElem?_eq_some_iff.mp hd
      obtain ⟨_, hk'⟩ := List.getElem?_eq_some_iff.mp hk
      exact hc.nodup.getElem_inj_iff.mp (hd'.trans hk'.symm)
    · intro i k hx
      obtain ⟨_, hr⟩ := h.real.live (hx.of_nodes (by rw [hv])) ht
      rw [hnone] at hr; contradiction

/-- Decoding may insert a branch below an extension but never changes an old node.
The caller still has to insert the returned node. -/
structure Built (a : Arena) (σ : Image) (t : ATrie) (n : Node) (b : Arena) (τ : Image) : Prop where
  sound : Sound b τ
  grows : Grows a σ b τ
  image : NodeImage b τ n t
  fresh : FreshRefs b n
  loose : Loose a b n
  state : stateOf n = some .Revealed
  size : b.nodes.val.length ≤ a.nodes.val.length + 1
  bound : b.blinded.val.length ≤ a.blinded.val.length + 16

theorem decode_branch (a : Arena) {σ} (h : Sound a σ) (p : ProofNode) {P : ProofBranch} {ts}
    (he : p.node = .Branch P) (hp : BranchProof P ts) (cap : a.blinded.val.length + 16 ≤ TAG) :
    arena.nodes.ArenaSparseNode.from_proof_node a p none ⦃ y =>
      ∃ B, y.1 = .Branch B ∧ Built a σ (.branch ts) y.1 y.2 σ ∧ y.2.nodes = a.nodes ⦄ := by
  rw [arena.nodes.ArenaSparseNode.from_proof_node, he]
  obtain ⟨n, rs, hn, hix, hr, hl⟩ := proof_stack _ hp
  have hle : rs.val.length ≤ 16 := hl.le.trans (setBits_length_le _)
  simp only [hn, lift, bind_ok, hix, smallvec.SmallVec.new]
  apply spec_bind (collect_spec a h.wf _ (by omega) _ rfl)
  rintro ⟨b, cs⟩ hc
  dsimp only at hc ⊢
  rw [hl] at hc
  obtain ⟨m, hm⟩ : ∃ m, core.option.Option.unwrap_or_default
      reth_trie_common.trie.BranchNodeMasks.Insts.CoreDefaultDefault p.masks = ok m := by
    cases p.masks <;> exact ⟨_, rfl⟩
  simp only [uncurry_apply_pair, hm, bind_ok, spec_ok]
  let B : BranchData := ⟨.Revealed, cs, P.state_mask, m⟩
  obtain ⟨hs, hg, hi, hf⟩ := Collected.branch (B := B) h P hp rfl hr hc
  have loose : Loose a b (.Branch B) := by
    refine ⟨.table hs.wf hs.real.seek (by unfold nodesView; rw [hc.nodes]), by simp, ?_, by simp⟩
    rintro d c ⟨D, heq, hd⟩; cases heq; exact (hc.entry _ _ hd).1
  exact ⟨B, rfl, ⟨hs, hg, .branch hi, hf, loose, rfl, by rw [hc.nodes]; omega, by have := hc.bound; omega⟩, hc.nodes⟩


theorem StateFits.revealed {n} (h : stateOf n = some .Revealed) (t : ATrie) : StateFits n t := by
  intro _ _ hs; simp [h] at hs

def HasPartner (n : Node) (q : Option ProofNode) : Prop :=
  ∀ p, q = some p → ∃ k j s, n = .Extension k (.Revealed j) s

/-- Handles in an input proof are validated locally against their completed children.
An extension may be decoded with or without its immediately following branch. -/
theorem from_proof_node_spec (a : Arena) {σ t} (h : Sound a σ) (p : ProofNode) (q : Option ProofNode)
    (hp : Paired p q t) (cap : a.blinded.val.length + 16 ≤ TAG) (room : a.nodes.val.length < TAG) :
    arena.nodes.ArenaSparseNode.from_proof_node a p q ⦃ y =>
      HasPartner y.1 q ∧ ∃ τ, Built a σ t y.1 y.2 τ ⦄ := by
  obtain ⟨hd, hpair⟩ := hp
  cases q with
  | none =>
    generalize he : p.node = z at hd
    cases hd with
    | leaf l hv =>
      rw [arena.nodes.ArenaSparseNode.from_proof_node, he, spec_ok]
      exact ⟨by simp [HasPartner], σ, h, .refl _ _, .leaf _ _ _ hv, by simp [FreshRefs, Uses],
        ⟨.refl _, by simp, by simp [Uses], by simp⟩, rfl, by simp, by simp⟩
    | ext e hk hr =>
      rw [arena.nodes.ArenaSparseNode.from_proof_node, he, spec_ok]
      exact ⟨by simp [HasPartner], σ, h, .refl _ _, .blinded _ _ _ hk hr, by simp [FreshRefs, Uses],
        ⟨.refl _, by simp, by simp [Uses], by simp⟩, rfl, by simp, by simp⟩
    | branch hb =>
      apply spec_mono (decode_branch a h p he hb cap)
      rintro _ ⟨-, -, hh, -⟩
      exact ⟨by simp [HasPartner], σ, hh⟩
  | some q =>
    obtain ⟨e, B, ts, he, hb, rfl, hh⟩ := hpair _ rfl
    rw [he] at hd
    have hk : e.key.nibbles ≠ [] := by cases hd; assumption
    rw [arena.nodes.ArenaSparseNode.from_proof_node, he]
    dsimp only
    apply spec_bind (decode_branch a h q hb hh cap)
    rintro ⟨node, b⟩ ⟨B', hn, hB, hv⟩
    dsimp only at hn hB hv ⊢
    subst node
    obtain ⟨j, z, τ, hrun, hz, hg, hfree, hj, ht, -, hl, hc⟩ :=
      hB.sound.allocate hB.image hB.fresh (.revealed hB.state _) (by rw [hv]; exact room)
    simp only [uncurry_apply_pair, hrun, bind_ok, spec_ok]
    have hview := insert_view hB.sound.wf hB.image.occupied (by rw [hv]; exact room) hrun
    obtain ⟨keep, free⟩ := hB.loose.place hB.sound.real.seek hz hfree hview
    have loose : Loose a z (.Extension e.key (.Revealed j) .Revealed) := by
      refine ⟨keep, by simp, by simp [Uses], ?_⟩
      intro k i s heq; cases heq; exact ⟨free, by rw [hj]; simp⟩
    refine ⟨by simp [HasPartner], τ, hz, hB.grows.trans hg, ?_, by simp [FreshRefs, Uses], loose, rfl,
      by rwa [hv] at hl, by rw [hc]; exact hB.bound⟩
    rw [← ht]
    exact .ext _ _ _ hk ⟨B', hj⟩

end reth_trie_sparse.spec
