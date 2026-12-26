import RethTrieSparse.Spec.Address
import RethTrieSparse.Spec.DelLast

/-! # Requests for an unrevealed edge -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Canonical)

abbrev LeafKey := alloy_primitives.bits.fixed.FixedBytes 32#usize
abbrev ParentDepth := reth_trie_common.target_v2.ProofV2TargetParent

/-- An address below a cursor entry is also an address below the arena root. -/
def Anchored (a : Arena) (P : Path) (base : Nat) (u : ATrie) (e : Entry) : Prop :=
  ∃ f t q, subtreeAt f a e.index = some t ∧ P.take base ++ q = P.take e.path_len.val ∧
    ∀ p w, Route t p w → Route u (q ++ p) w

theorem Anchored.step {a P base u e y} (h : Anchored a P base u e) (hok : SeekOK a) (hl : SLink a P e y)
    (hne : ∀ s, nodesView a y.index.val ≠ some (.EmptyRoot s)) : Anchored a P base u y := by
  obtain ⟨f, t, q, ht, hq, hr⟩ := h
  obtain ⟨n, j, B, x, hn, hj, hB, hpre, hx, hb, hd, hT, hy⟩ := hl
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht hn hj
  rw [hB] at hB0; cases hB0
  have hat : BranchAt a e.index j n B := ⟨hn, hj, hB⟩
  rw [subtreeAt_det ht (hat.denote hok hts)] at hr
  obtain ⟨c, hc, hslot⟩ := slot_of_dense hts (rank_lt_of_testBit x.isLt hb)
  rw [hd] at hc; cases hc
  rw [setBits_getElem_rank x.isLt hb, ite_eq_right (Nat.not_le_of_gt hT)] at hslot
  have hl16 := (slotsTree_get hts).1
  rw [List.getElem?_eq_getElem (by omega)] at hslot
  obtain ⟨m, hm⟩ := ((hok _ _ hB).2.2.2 B rfl).2 _ (List.mem_of_getElem? hd) hT
  have hne' := subtreeAt_ne_empty hm (fun s he => hne s (he ▸ hm)) (hok _ _ hm).2.1 hslot.symm
  refine ⟨F, _, q ++ (shortKeyOf n ++ [x]), hslot.symm, ?_, ?_⟩
  · rw [← List.append_assoc, hq, hy, List.take_add_one, hx, List.take_add, hpre]
    simp
  · intro p w hp
    rw [List.append_assoc, List.append_assoc]
    exact hr _ _ (route_wrap (.slot (x := x) (List.getElem?_eq_getElem _) hne' hp))

theorem Anchored.last {a P base u e} (hok : SeekOK a) (hne : ∀ i s, nodesView a i ≠ some (.EmptyRoot s)) :
    ∀ {r l}, Anchored a P base u r → SChain a P (r :: l) → (r :: l).getLast? = some e → Anchored a P base u e
  | _, [], h, _, hl => by simp at hl; exact hl ▸ h
  | _, y :: l, h, hc, hl => Anchored.last hok hne (r := y) (l := l)
      (h.step hok hc.1 (hne _)) hc.2 (by simpa using hl)

/-- A generated target is either the supplied key on its original path or a path
packed from the high nibble and zero-padded to 32 bytes. -/
def Padded (k : LeafKey) (p : Path) : Prop :=
  k.val = model.packNibbles p ++ List.replicate (32 - (p.length + 1) / 2) 0#u8

def AimsAt (P : Path) (key : LeafKey) (req : arena.ArenaRequiredProof) (path : Path) : Prop :=
  ((req.key = key ∧ path <+: P) ∨ Padded req.key path) ∧
    ∀ d, req.parent.len = some d → d.val < path.length

/-- A request targets an actual hidden node of the current view, and any
reported parent is strictly above it. -/
def Blocked (u : ATrie) (base P : Path) (key : LeafKey) (req : arena.ArenaRequiredProof) : Prop :=
  ∃ q r, Route u q (.blinded r) ∧ AimsAt P key req (base ++ q)

def Waiting (a : Arena) (root : Idx) (base P : Path) (key : LeafKey) (req : arena.ArenaRequiredProof) : Prop :=
  ∃ u, Denotes a root u ∧ Blocked u base P key req

theorem Waiting.before {a b i j base P key req} (h : Waiting b j base P key req) (hp : Protects a i b j) :
    Waiting a i base P key req := by
  obtain ⟨v, hv, q, r, hr, ha⟩ := h
  obtain ⟨u, hu, hkeep⟩ := hp v hv
  exact ⟨_, hu, q, r, hkeep _ _ hr, ha⟩

theorem Waiting.sameShape {a b root base P key req} (h : Waiting a root base P key req) (hs : SameShape a b) :
    Waiting b root base P key req := by
  obtain ⟨u, ⟨f, hu⟩, h⟩ := h
  exact ⟨_, ⟨f, by rw [hs.subtreeAt_eq]; exact hu⟩, h⟩

theorem Blocked.not_full {u base P key req} (h : Blocked u base P key req) (hc : u = .empty ∨ Canonical u) :
    False := by
  obtain ⟨q, r, hr, -⟩ := h
  rcases hc with rfl | hc
  · cases hr
  · cases hr.canon hc

theorem LInv.waiting {a root base L P0 c t sparse} (h : LInv a root base L P0 c t sparse)
    {st e} (hi : SInv a root base c.path.nibbles st) (hl : st.getLast? = some e)
    (hc : Canonical t) {f v p r} (ht : subtreeAt f a e.index = some v) (hr : Route v p (.blinded r))
    {key req} (ha : AimsAt c.path.nibbles key req (c.path.nibbles.take e.path_len.val ++ p)) :
    Waiting a root P0 c.path.nibbles key req := by
  obtain ⟨g, u, hu, -⟩ := h.den.unpack
  obtain ⟨e0, rest, hs, hi0, hp⟩ := hi.bottom
  subst st
  have h0 : Anchored a c.path.nibbles base u e0 :=
    ⟨g, u, [], hi0 ▸ hu, by simp [hp], fun _ _ h => h⟩
  obtain ⟨_, _, q, hv, hq, hr'⟩ := h0.last h.seekok (h.noE hc) hi.chain hl
  rw [subtreeAt_det hv ht] at hr'
  exact ⟨u, ⟨g, hu⟩, q ++ p, r, hr' _ _ hr, by rw [← h.pre, ← List.append_assoc, hq]; exact ha⟩

theorem padded_spec (p : nybbles.nibbles.Nibbles) :
    ∃ k, arena.ArenaParallelSparseTrie.nibbles_to_padded_b256 p = ok k ∧ Padded k p.nibbles := by
  have h := p.length_le
  unfold arena.ArenaParallelSparseTrie.nibbles_to_padded_b256
  simp only [Array.to_slice_mut, lift, bind_ok, uncurry_apply_pair, nybbles.nibbles.Nibbles.pack_to]
  have h0 : (Array.repeat 32#usize 0#u8).to_slice.val = List.replicate 32 0#u8 := rfl
  rw [dite_eq_left (by rw [h0, List.length_replicate]; omega)]
  simp only [bind_ok, alloy_primitives.bits.fixed.FixedBytes.Insts.CoreConvertFromArrayU8N.from]
  refine ⟨_, rfl, ?_⟩
  unfold Padded Array.from_slice
  have hd : ((Array.repeat 32#usize 0#u8).to_slice.val.drop ((p.nibbles.length + 1) / 2)) =
      List.replicate (32 - (p.nibbles.length + 1) / 2) 0#u8 := by
    rw [h0, List.drop_replicate]
  rw [dite_eq_left (by
    rw [show (32#usize : Usize).val = 32 by simp]
    simp only [Slice.from_val]
    rw [hd, List.length_append, List.length_replicate, model.packNibbles_length]; omega)]
  simp only [Array.from_val, Slice.from_val, hd]

theorem logical_entry {a : Arena} {ac : Cursor} {e : Entry} {n}
    (hn : nodesView a e.index.val = some n) (hpl : e.path_len.val ≤ ac.path.nibbles.length)
    (h64 : e.path_len.val + (shortKeyOf n).length ≤ 64)
    (hk : (∃ B, n = .Branch B) ∨ (∃ k c s, n = .Extension k c s)) :
    ∃ p, arena.cursor.ArenaCursor.logical_branch_path ac a e = ok p ∧
      p.nibbles = ac.path.nibbles.take e.path_len.val ++ shortKeyOf n := by
  unfold arena.cursor.ArenaCursor.logical_branch_path arena.cursor.ArenaCursor.entry_path
  simp only [lift, bind_ok, nybbles.nibbles.Nibbles.slice_unchecked, u8_cast_usize_val, index_spec a _ _ hn]
  rcases hk with ⟨B, rfl⟩ | ⟨k, ch, s, rfl⟩
  · simp [arena.nodes.ArenaSparseNode.extension_key, shortKeyOf, hpl]
  · simp only [shortKeyOf] at h64
    simp [arena.nodes.ArenaSparseNode.extension_key, shortKeyOf, hpl, nybbles.nibbles.Nibbles.extend, h64]

end reth_trie_sparse.spec
