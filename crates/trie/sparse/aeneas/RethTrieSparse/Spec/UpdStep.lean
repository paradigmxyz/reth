import RethTrieSparse.Spec.UpdDepth

/-! # Leaf updates on the arena: the cursor after an upsert

After each of the four upsert cases the cursor is again a seek chain from the root towards the
updated path. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

theorem upsert_revealed_sinv (a : Arena) (hwf : Wf a) (root : arena.node_arena.Index) (base : Nat)
    (c : Cursor) (fp : nybbles.nibbles.Nibbles) (hinv : SInv a root base fp.nibbles c.stack.val)
    (hpath : c.path = fp) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hout : SeekOut a fp.nibbles .RevealedLeaf e) (value : Slice U8) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .RevealedLeaf ⦃ r =>
      SInv r.2.1 r.2.2.2 base fp.nibbles r.2.2.1.stack.val ∧ r.2.2.1.path = fp ∧
      r.2.1.nodes.val.length = a.nodes.val.length ⦄ := by
  obtain ⟨s, v, k, hn, -⟩ := hout
  apply spec_mono (upsert_leaf_revealed_spec a hwf c e hl hn root fp value)
  rintro ⟨res, a', c', root'⟩ ⟨hc', hr', -, -, hlen, v2, -, hview⟩
  simp only at hc' hr' hview ⊢
  subst hc' hr'
  exact ⟨SInv.update_flat hn (fun B h => by cases h) (fun i => rfl) hview hinv, hpath, hlen⟩

theorem upsert_empty_sinv (a : Arena) (hwf : Wf a) (root : arena.node_arena.Index) (base : Nat)
    (c : Cursor) (fp : nybbles.nibbles.Nibbles) (hinv : SInv a root base fp.nibbles c.stack.val)
    (hpath : c.path = fp) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hout : SeekOut a fp.nibbles .EmptyRoot e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .EmptyRoot ⦃ r =>
      SInv r.2.1 r.2.2.2 base fp.nibbles r.2.2.1.stack.val ∧ r.2.2.1.path = fp ∧
      r.2.1.nodes.val.length = a.nodes.val.length ⦄ := by
  have hroot : ∃ s, nodesView a root.val = some (.EmptyRoot s) := by
    obtain ⟨s, hn⟩ := hout
    obtain ⟨e0, rest, h0, h0i, -⟩ := hinv.bottom
    obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
    cases es with
    | nil =>
      simp only [List.nil_append] at hes
      rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
      exact ⟨s, h0i ▸ hn⟩
    | cons r l => exact absurd hn (hnoE e (by rw [hes]; simp) s)
  obtain ⟨s, hn⟩ := hroot
  apply spec_mono (upsert_empty_root a hwf root base c fp hinv e hl hout hnoE ht value hv)
  rintro ⟨res, a', c', root'⟩ ⟨hc', hr', -, -, hlen, ⟨v2, k, -, -, hview⟩, -⟩
  simp only at hc' hr' hview ⊢
  subst hc' hr'
  exact ⟨SInv.update_flat hn (fun B h => by cases h) (fun i => rfl) hview hinv, hpath, hlen⟩

end reth_trie_sparse.spec
