import RethTrieSparse.Spec.UpdDiverged

/-! # Leaf updates on the arena: key depth

If the trie is canonical and every key has the same length, the subtree at the seek's head is too,
so a leaf sits at full key depth and a branch or extension ends above it: the two depth facts
upsert_diverged_root assumes. Both facts carry over to the updated trie (upsert_diverged_canon). -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

/-- Every key under t has length n. -/
def KeysLen (t : ATrie) (n : Nat) : Prop := ∀ p w, (p, w) ∈ t.entries → p.length = n

theorem keysLen_upd {t t' : ATrie} {k : List (Fin 16)} {v : ByteArray} {n : Nat} (h : KeysLen t n)
    (hu : Upd t t' k v) (hk : k.length = n) : KeysLen t' n := by
  intro p w hp
  rcases (hu p w).mp hp with ⟨rfl, -⟩ | ⟨-, hp⟩
  · exact hk
  · exact h p w hp

theorem canonical_entry {t : ATrie} (h : Canonical t) : ∃ p w, (p, w) ∈ t.entries := by
  induction h with
  | @leaf k v _ => exact ⟨k, v, by simp [ATrie.entries]⟩
  | @ext k c _ _ _ ih =>
    obtain ⟨p, w, hp⟩ := ih
    exact ⟨_, w, (abstract.mem_ext_iff _ _ _ _).mpr ⟨p, rfl, hp⟩⟩
  | @branch cs _ h2 _ ih =>
    obtain ⟨c, hc⟩ := List.exists_mem_of_length_pos (Nat.lt_of_lt_of_le (by decide) h2)
    obtain ⟨hcs, hck⟩ := List.mem_filter.mp hc
    have hne : c ≠ .empty := by rintro rfl; simp at hck
    obtain ⟨p, w, hp⟩ := ih c hcs hne
    obtain ⟨m, hm⟩ := List.mem_iff_getElem?.mp hcs
    exact ⟨_, w, by rw [abstract.entries_branch, abstract.mem_entriesFrom_iff]; exact ⟨m, c, p, hm, rfl, hp⟩⟩

theorem branch_entry_ne_nil {ts : List ATrie} {p : List (Fin 16)} {w : ByteArray}
    (h : (p, w) ∈ (ATrie.branch ts).entries) : p ≠ [] := by
  rw [abstract.entries_branch, abstract.mem_entriesFrom_iff] at h
  obtain ⟨m, c, r, -, rfl, -⟩ := h; simp

theorem slots_entries {a : Arena} {F : Nat} {i j : arena.node_arena.Index} {nod : Node} {B : BranchData}
    {ts : List ATrie} {tr : ATrie} (ht : subtreeAt (F + 1) a i = some tr) (hn : nodesView a i.val = some nod)
    (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B))
    (hts : slotsTree F a B 16 0 = some ts) {x : Fin 16} {c : ATrie} (hc : ts[x.val]? = some c)
    {r : List (Fin 16)} {w : ByteArray} (hr : (r, w) ∈ c.entries) :
    (shortKeyOf nod ++ x :: r, w) ∈ tr.entries := by
  have hl16 := (slotsTree_get hts).1
  have hbr : (x :: r, w) ∈ (ATrie.branch ts).entries :=
    (abstract.mem_branch_iff hl16 _ _).mpr ⟨x, c, r, hc, rfl, hr⟩
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k0, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
    rw [hn] at hB; cases hB
    unfold subtreeAt at ht; rw [hn] at ht
    simp only [branchTree, hts, Option.map_some, Option.some.injEq] at ht
    subst ht; simpa [shortKeyOf] using hbr
  · cases ch with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j0 =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      unfold subtreeAt at ht; rw [hn] at ht; simp only [hB, branchTree, hts, Option.map_some,
        Option.some.injEq] at ht
      subst ht
      exact (abstract.mem_ext_iff _ _ _ _).mpr ⟨_, rfl, hbr⟩

theorem SLink.down {a : Arena} (hok : SeekOK a) {P : List (Fin 16)} {r y : Entry} (hl : SLink a P r y)
    (hne : ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    {f : Nat} {tr : ATrie} (ht : subtreeAt f a r.index = some tr) (hcan : Canonical tr)
    (hkl : KeysLen tr (P.length - r.path_len.val)) :
    ∃ g ty, subtreeAt g a y.index = some ty ∧ Canonical ty ∧ KeysLen ty (P.length - y.path_len.val) := by
  have hple := hl.pl_le
  obtain ⟨nod, j, B, x, hn, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht hn hj
  rw [hB] at hB0; cases hB0
  obtain ⟨c, hc, hslot⟩ := slot_of_dense hts (rank_lt_of_testBit x.isLt htb)
  rw [hch] at hc; cases hc
  rw [setBits_getElem_rank x.isLt htb] at hslot
  simp only [show ¬ TAG ≤ y.index.val by omega, ↓reduceIte] at hslot
  obtain ⟨hl16, -⟩ := slotsTree_get hts
  have hx16 : x.val < ts.length := by omega
  rw [List.getElem?_eq_getElem hx16] at hslot
  have hty := hslot.symm
  refine ⟨F, _, hty, ?_, ?_⟩
  · obtain ⟨m, hm⟩ := ((hok _ _ hB).2.2.2 B rfl).2 _ (List.mem_of_getElem? hch) hlt
    exact canonical_slots ht hn hj hB hts hcan _ (List.getElem_mem _)
      (subtreeAt_ne_empty hm (fun st h => hne st (h ▸ hm)) (hok _ _ hm).2.1 hty)
  · intro p w hp
    have := hkl _ _ (slots_entries ht hn hj hB hts (List.getElem?_eq_getElem hx16) hp)
    simp only [List.length_append, List.length_cons] at this
    omega

theorem SChain.down {a : Arena} (hok : SeekOK a) {P : List (Fin 16)} {e : Entry} :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [e]) →
      (∀ y ∈ l ++ [e], ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st)) →
      ∀ {f tr}, subtreeAt f a r.index = some tr → Canonical tr → KeysLen tr (P.length - r.path_len.val) →
      ∃ g te, subtreeAt g a e.index = some te ∧ Canonical te ∧ KeysLen te (P.length - e.path_len.val)
  | [], _, hc, hne, _, _, ht, hcan, hkl => hc.1.down hok (hne e (by simp)) ht hcan hkl
  | y :: l, _, hc, hne, _, _, ht, hcan, hkl => by
    obtain ⟨g, ty, h1, h2, h3⟩ := hc.1.down hok (hne y (by simp)) ht hcan hkl
    exact SChain.down hok l y hc.2 (fun z hz => hne z (List.mem_cons_of_mem _ hz)) h1 h2 h3


theorem head_depth {a : Arena} (hok : SeekOK a) {root : arena.node_arena.Index} {base : Nat} {P : List (Fin 16)}
    {st : List Entry} (hinv : SInv a root base P st) {e : Entry} (hl : st.getLast? = some e)
    (hnoE : ∀ y ∈ st.tail, ∀ s, nodesView a y.index.val ≠ some (.EmptyRoot s))
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (hcan : Canonical t) (hkl : KeysLen t (P.length - base)) :
    ∃ g te, subtreeAt g a e.index = some te ∧ Canonical te ∧ KeysLen te (P.length - e.path_len.val) := by
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
  obtain ⟨es, hes⟩ : ∃ es, st = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  have hc := hinv.chain
  cases es with
  | nil =>
    simp only [List.nil_append] at hes
    rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    exact ⟨f, t, h0i ▸ ht, hcan, h0p ▸ hkl⟩
  | cons r l =>
    rw [hes] at h0 hc hnoE; simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    exact SChain.down hok l r hc (fun y hy => hnoE y (by simpa using hy)) (h0i ▸ ht) hcan (h0p ▸ hkl)

theorem diverged_depth {a : Arena} {e : Entry} {L g : Nat} {te : ATrie}
    (hsubE : subtreeAt g a e.index = some te) (hcan : Canonical te) (hkl : KeysLen te (L - e.path_len.val))
    (hple : e.path_len.val ≤ L) :
    (∀ s v k, nodesView a e.index.val = some (.Leaf s v k) → e.path_len.val + k.nibbles.length = L) ∧
    (∀ nod, nodesView a e.index.val = some nod → (nod matches .Branch _ | .Extension ..) →
      (∀ k r s, nod ≠ .Extension k (.Blinded r) s) → e.path_len.val + (shortKeyOf nod).length < L) := by
  obtain ⟨G, rfl⟩ := subtreeAt_pos hsubE
  obtain ⟨p, w, hp⟩ := canonical_entry hcan
  have hpl := hkl p w hp
  unfold subtreeAt at hsubE
  refine ⟨fun s v k hn => ?_, fun nod hn hk hnb => ?_⟩
  · rw [hn] at hsubE; simp only [Option.some.injEq] at hsubE; subst hsubE
    simp only [ATrie.entries, List.mem_singleton, Prod.mk.injEq] at hp
    obtain ⟨rfl, -⟩ := hp; omega
  · rw [hn] at hsubE
    cases nod with
    | Branch B =>
      simp only [branchTree] at hsubE
      obtain ⟨ts, -, rfl⟩ := Option.map_eq_some_iff.mp hsubE
      have := branch_entry_ne_nil hp
      have : p.length ≠ 0 := by simpa using this
      simp only [shortKeyOf, List.length_nil]; omega
    | Extension k ch s =>
      cases ch with
      | Blinded r => exact absurd rfl (hnb k r s)
      | Revealed j =>
        simp only at hsubE
        split at hsubE
        · obtain ⟨tb, htb, rfl⟩ := Option.map_eq_some_iff.mp hsubE
          simp only [branchTree] at htb
          obtain ⟨ts, -, rfl⟩ := Option.map_eq_some_iff.mp htb
          obtain ⟨q, rfl, hq⟩ := (abstract.mem_ext_iff _ _ _ _).mp hp
          have := branch_entry_ne_nil hq
          have : q.length ≠ 0 := by simpa using this
          simp only [shortKeyOf, List.length_append] at hpl ⊢; omega
        · cases hsubE
    | _ => simp at hk


theorem upsert_diverged_canon (a : Arena) (hwf : Wf a) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor) (fp : nybbles.nibbles.Nibbles)
    (hinv : SInv a root base fp.nibbles c.stack.val) (hpath : c.path = fp) (e : Entry)
    (hl : c.stack.val.getLast? = some e) (hout : SeekOut a fp.nibbles .Diverged e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    (hguard : ∀ k r s, nodesView a e.index.val ≠ some (.Extension k (.Blinded r) s))
    (hcap : a.nodes.val.length + 3 ≤ TAG) (hroot : ∀ p, ¬ ChildOf a p root.val)
    (hneA : ∀ w s, nodesView a w ≠ some (.EmptyRoot s))
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (hcan : Canonical t)
    (hkl : KeysLen t (fp.nibbles.length - base)) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .Diverged ⦃ r =>
      (Wf r.2.1 ∧ ∃ g t', subtreeAt g r.2.1 r.2.2.2 = some t' ∧
        Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧ Canonical t' ∧
        KeysLen t' (fp.nibbles.length - base)) ∧
      SeekOK r.2.1 ∧ UniqParent r.2.1 ∧ ChildNodup r.2.1 ∧ (∀ p, ¬ ChildOf r.2.1 p r.2.2.2.val) ∧
      SInv r.2.1 r.2.2.2 base fp.nibbles r.2.2.1.stack.val ∧ r.2.2.1.path = fp ∧
      r.2.1.nodes.val.length ≤ a.nodes.val.length + 3 ∧ (∀ w s, nodesView r.2.1 w ≠ some (.EmptyRoot s)) ∧
      (CacheInv a c.stack.val → value.val.length < 2 ^ 30 → CacheInv r.2.1 r.2.2.1.stack.val) ⦄ := by
  have hple : e.path_len.val ≤ fp.nibbles.length := by
    obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
    have := hinv.base_le
    obtain ⟨e0, rest, h0, -, h0p⟩ := hinv.bottom
    have hc := hinv.chain
    rw [hes] at h0 hc
    cases es with
    | nil => simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0; omega
    | cons r l => exact SChain.last_pl_le l r hc
  obtain ⟨g, te, hsubE, hcte, hkte⟩ := head_depth hok hinv hl hnoE ht hcan hkl
  obtain ⟨hleafD, hinnerD⟩ := diverged_depth hsubE hcte hkte hple
  apply spec_mono (upsert_diverged_root a hwf hok hU hnd root base c fp hinv hpath e hl hout hnoE hleafD
    (fun nod hn hk => hinnerD nod hn hk (fun k r s h => hguard k r s (h ▸ hn))) hguard hcap hroot hneA ht value hv)
  rintro r ⟨⟨hwf', g', t', h1, h2, h3⟩, hi⟩
  refine ⟨⟨hwf', g', t', h1, h2, h3 hcan, keysLen_upd hkl h2 (by simp)⟩, hi⟩

end reth_trie_sparse.spec
