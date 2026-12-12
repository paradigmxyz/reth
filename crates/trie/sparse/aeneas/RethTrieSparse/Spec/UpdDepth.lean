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

abbrev Idx := arena.node_arena.Index

/-- The physical branch, and the logical node that may include its extension. -/
structure BranchAt (a : Arena) (i j : Idx) (n : Node) (B : BranchData) : Prop where
  node : nodesView a i.val = some n
  idx : branchIdxOf n i = some j
  branch : nodesView a j.val = some (.Branch B)

theorem BranchAt.cases' {a : Arena} {i j : Idx} {n : Node} {B : BranchData} (h : BranchAt a i j n B) :
    (n = .Branch B ∧ i = j) ∨ (∃ k s, n = .Extension k (.Revealed j) s ∧ i.val ≠ j.val) := by
  obtain ⟨hn, hj, hB⟩ := h
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst j
    rw [hn] at hB; cases hB; exact .inl ⟨rfl, rfl⟩
  · cases ch with
    | Blinded => cases hj
    | Revealed y =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst j
      exact .inr ⟨k, s, rfl, by intro he; rw [he, hB] at hn; cases hn⟩

theorem BranchAt.denote {a : Arena} {i j : Idx} {n : Node} {B : BranchData} {f ts}
    (h : BranchAt a i j n B) (hok : SeekOK a) (hts : slotsTree f a B 16 0 = some ts) :
    subtreeAt (f + 1) a i = some (abstract.wrap (shortKeyOf n) (.branch ts)) := by
  have hn := h.node
  have hB := h.branch
  rcases h.cases' with ⟨rfl, rfl⟩ | ⟨k, s, rfl, -⟩
  · simp [subtreeAt, hn, branchTree, hts, shortKeyOf, abstract.wrap]
  · have hne := ((hok _ _ hn).2.2.1 k _ s rfl).1
    simp [subtreeAt, hn, hB, branchTree, hts, shortKeyOf, abstract.wrap, hne]

/-- With sparse mode off the view is the whole tree. With it on, any locally
authenticated completion will do. The same proofs handle both modes. -/
structure ViewRel (sparse : Bool) (u t : ATrie) : Prop where
  hides : Hides u t
  exactView : sparse = false → u = t

def Presented : Bool → Arena → Idx → ATrie → Prop
  | false, a, i, t => Denotes a i t
  | true, a, i, t => ∃ u, Denotes a i u ∧ Hides u t

theorem Presented.unpack {sparse a i t} (h : Presented sparse a i t) :
    ∃ f u, subtreeAt f a i = some u ∧ ViewRel sparse u t := by
  cases sparse with
  | true =>
    obtain ⟨u, ⟨f, hu⟩, h⟩ := h
    exact ⟨f, u, hu, h, by simp⟩
  | false =>
    obtain ⟨f, ht⟩ := h
    exact ⟨f, t, ht, .refl _, fun _ => rfl⟩

theorem ViewRel.present {sparse u t} (h : ViewRel sparse u t) {a i f} (hu : subtreeAt f a i = some u) :
    Presented sparse a i t := by
  cases sparse
  · exact ⟨f, (h.exactView rfl) ▸ hu⟩
  · exact ⟨_, ⟨_, hu⟩, h.hides⟩

theorem Presented.sameShape {sparse a b i t} (h : Presented sparse a i t) (hs : SameShape a b) :
    Presented sparse b i t := by
  obtain ⟨f, u, hu, hr⟩ := h.unpack
  exact hr.present (f := f) (by rw [hs.subtreeAt_eq]; exact hu)

theorem ViewRel.apply {sparse u t} (hr : ViewRel sparse u t) (hc : Canonical t)
    {u' k v} (h : Patch u u' k v) :
    ∃ t', ViewRel sparse u' t' ∧ Canonical t' ∧ abstract.Change t t' k v ∧ NoNew u u' := by
  obtain ⟨t', ht', he, hc', hch, hkeep⟩ := h t hr.hides (.inr hc)
  exact ⟨t', ⟨ht', he ∘ hr.exactView⟩, hc', hch, hkeep⟩

/-- Pull any outstanding hidden address back to an earlier version of
the arena, even if its root slot changed. -/
def Protects (a : Arena) (i : Idx) (b : Arena) (j : Idx) : Prop :=
  ∀ v, Denotes b j v → ∃ u, Denotes a i u ∧ NoNew u v

theorem Protects.refl (a i) : Protects a i a i := fun u hu => ⟨u, hu, .refl _⟩

theorem Protects.trans {a i b j c k} (h : Protects a i b j) (h' : Protects b j c k) : Protects a i c k := by
  intro w hw
  obtain ⟨v, hv, hvw⟩ := h' _ hw
  obtain ⟨u, hu, huv⟩ := h _ hv
  exact ⟨_, hu, huv.trans hvw⟩

theorem Protects.of_view {a i b j f g u v} (hu : subtreeAt f a i = some u)
    (hv : subtreeAt g b j = some v) (hh : NoNew u v) : Protects a i b j := by
  rintro w ⟨_, hw⟩
  rw [subtreeAt_det hw hv]; exact ⟨_, ⟨_, hu⟩, hh⟩

theorem SameShape.protects {a b} (hs : SameShape a b) (i) : Protects a i b i := by
  rintro v ⟨f, hv⟩
  rw [hs.subtreeAt_eq] at hv
  exact ⟨_, ⟨_, hv⟩, .refl _⟩

theorem Hides.unwrap {K cs t} (h : Hides (abstract.wrap K (.branch cs)) t) (hc : Canonical t) :
    ∃ ds, t = abstract.wrap K (.branch ds) ∧ Hides (.branch cs) (.branch ds) ∧ Canonical (.branch ds) := by
  unfold abstract.wrap at *
  split at h
  · rename_i he
    obtain ⟨_, rfl, -⟩ := Hides.branch_iff.mp h
    exact ⟨_, by rw [ite_eq_left he], h, hc⟩
  · rename_i he
    obtain ⟨d, rfl, hd⟩ := Hides.ext_iff.mp h
    obtain ⟨_, rfl, -⟩ := Hides.branch_iff.mp hd
    exact ⟨_, by rw [ite_eq_right he], hd, by cases hc; assumption⟩

theorem ViewRel.unwrap {sparse K cs t} (h : ViewRel sparse (abstract.wrap K (.branch cs)) t)
    (hc : Canonical t) :
    ∃ ds, t = abstract.wrap K (.branch ds) ∧ ViewRel sparse (.branch cs) (.branch ds) ∧ Canonical (.branch ds) := by
  obtain ⟨ds, rfl, hd, hc'⟩ := h.hides.unwrap hc
  refine ⟨ds, rfl, ⟨hd, ?_⟩, hc'⟩
  intro h0
  have he := h.exactView h0
  unfold abstract.wrap at he; split at he
  · exact he
  · exact (ATrie.ext.inj he).2

theorem ViewRel.slot {sparse cs ds} (h : ViewRel sparse (.branch cs) (.branch ds))
    {i : Nat} {c} (hc : cs[i]? = some c) :
    ∃ d, ds[i]? = some d ∧ ViewRel sparse c d := by
  obtain ⟨_, he, hl, hs⟩ := Hides.branch_iff.mp h.hides
  cases he
  have hlt : i < ds.length := by rw [← hl]; exact (List.getElem?_eq_some_iff.mp hc).1
  have hd := List.getElem?_eq_getElem hlt
  refine ⟨_, hd, hs _ _ _ hc hd, ?_⟩
  intro h0
  have he := h.exactView h0
  cases he; rw [hc] at hd; exact Option.some.inj hd

/-- Following the selected nibble in the arena follows the same nibble in the
completion. In particular membership of the sought key descends with the cursor. -/
def AtHead (sparse : Bool) (a : Arena) (P : List (Fin 16)) (base : Nat) (t : ATrie) (e : Entry) : Prop :=
  ∃ g u te, subtreeAt g a e.index = some u ∧ ViewRel sparse u te ∧ Canonical te ∧
    KeysLen te (P.length - e.path_len.val) ∧
    ∀ w, (P.drop base, w) ∈ t.entries → (P.drop e.path_len.val, w) ∈ te.entries

theorem SLink.down {a : Arena} (hok : SeekOK a) {P : List (Fin 16)} {r y : Entry} (hl : SLink a P r y)
    (hne : ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    {f sparse u t} (ht : subtreeAt f a r.index = some u) (hr : ViewRel sparse u t) (hcan : Canonical t)
    (hkl : KeysLen t (P.length - r.path_len.val)) : AtHead sparse a P r.path_len.val t y := by
  have hple := hl.pl_le
  obtain ⟨nod, j, B, x, hn, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht hn hj
  rw [hB] at hB0; cases hB0
  have hat : BranchAt a r.index j nod B := ⟨hn, hj, hB⟩
  rw [subtreeAt_det ht (hat.denote hok hts)] at hr
  obtain ⟨ds, rfl, hv, hcd⟩ := hr.unwrap hcan
  obtain ⟨c, hc, hslot⟩ := slot_of_dense hts (rank_lt_of_testBit x.isLt htb)
  rw [hch] at hc; cases hc
  rw [setBits_getElem_rank x.isLt htb, ite_eq_right (show ¬ TAG ≤ y.index.val by omega)] at hslot
  have hl16 := (slotsTree_get hts).1
  rw [List.getElem?_eq_getElem (by omega)] at hslot
  obtain ⟨d, hd, hrel⟩ := hv.slot (List.getElem?_eq_getElem (by omega : x.val < ts.length))
  cases hcd with
  | branch h16 _ hall =>
    refine ⟨F, _, d, hslot.symm, hrel, hall _ (List.mem_of_getElem? hd) ?_, ?_, ?_⟩
    · obtain ⟨m, hm⟩ := ((hok _ _ hB).2.2.2 B rfl).2 _ (List.mem_of_getElem? hch) hlt
      exact mt hrel.hides.empty_iff.mpr (subtreeAt_ne_empty hm (fun st h => hne st (h ▸ hm))
        (hok _ _ hm).2.1 hslot.symm)
    · intro p w hp
      have hmem : (x :: p, w) ∈ (ATrie.branch ds).entries :=
        (abstract.mem_branch_iff h16 _ _).mpr ⟨x, d, p, hd, rfl, hp⟩
      have := hkl _ _ ((abstract.mem_wrap_iff _ _ _ _).mpr ⟨x :: p, rfl, hmem⟩)
      simp only [List.length_append, List.length_cons] at this; omega
    · intro w hm
      rw [abstract.mem_wrap_iff, drop_split hpre hx, ← hpl] at hm
      obtain ⟨q, he, hq⟩ := hm
      obtain ⟨z, b, l, hz, heq, hmem⟩ := (abstract.mem_branch_iff h16 _ _).mp hq
      have hcons := (List.append_cancel_left he).trans heq
      obtain ⟨rfl, rfl⟩ := List.cons.inj hcons
      rw [hd] at hz; cases hz; exact hmem

theorem SChain.down {a : Arena} (hok : SeekOK a) {P : List (Fin 16)} {e : Entry} :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [e]) →
      (∀ y ∈ l ++ [e], ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st)) →
      ∀ {f sparse u t}, subtreeAt f a r.index = some u → ViewRel sparse u t → Canonical t →
        KeysLen t (P.length - r.path_len.val) → AtHead sparse a P r.path_len.val t e
  | [], _, hc, hne, _, _, _, _, ht, hv, hcan, hkl => hc.1.down hok (hne e (by simp)) ht hv hcan hkl
  | y :: l, _, hc, hne, _, _, _, _, ht, hv, hcan, hkl => by
    obtain ⟨g, u, ty, h1, h2, h3, h4, h5⟩ := hc.1.down hok (hne y (by simp)) ht hv hcan hkl
    obtain ⟨g', u', te, h1', h2', h3', h4', h5'⟩ :=
      SChain.down hok l y hc.2 (fun z hz => hne z (List.mem_cons_of_mem _ hz)) h1 h2 h3 h4
    exact ⟨_, _, _, h1', h2', h3', h4', fun w => h5' w ∘ h5 w⟩

theorem view_depth {a : Arena} (hok : SeekOK a) {root : Idx} {base : Nat} {P : List (Fin 16)}
    {st : List Entry} (hinv : SInv a root base P st) {e : Entry} (hl : st.getLast? = some e)
    (hnoE : ∀ y ∈ st.tail, ∀ s, nodesView a y.index.val ≠ some (.EmptyRoot s))
    {f sparse u t} (ht : subtreeAt f a root = some u) (hv : ViewRel sparse u t) (hcan : Canonical t)
    (hkl : KeysLen t (P.length - base)) : AtHead sparse a P base t e := by
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
  obtain ⟨es, hes⟩ : ∃ es, st = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  have hc := hinv.chain
  cases es with
  | nil =>
    simp only [List.nil_append] at hes
    rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    exact ⟨f, u, t, h0i ▸ ht, hv, hcan, h0p ▸ hkl, by rw [h0p]; simp⟩
  | cons r l =>
    rw [hes] at h0 hc hnoE; simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    rw [← h0p] at hkl ⊢
    exact SChain.down hok l r hc (fun y hy => hnoE y (by simpa using hy)) (h0i ▸ ht) hv hcan hkl

theorem head_depth {a : Arena} (hok : SeekOK a) {root : Idx} {base : Nat} {P : List (Fin 16)}
    {st : List Entry} (hinv : SInv a root base P st) {e : Entry} (hl : st.getLast? = some e)
    (hnoE : ∀ y ∈ st.tail, ∀ s, nodesView a y.index.val ≠ some (.EmptyRoot s))
    {f t} (ht : subtreeAt f a root = some t) (hcan : Canonical t) (hkl : KeysLen t (P.length - base)) :
    ∃ g te, subtreeAt g a e.index = some te ∧ Canonical te ∧ KeysLen te (P.length - e.path_len.val) := by
  obtain ⟨g, u, te, hg, hv, hc, hk, -⟩ := view_depth hok hinv hl hnoE ht
    (sparse := false) ⟨.refl _, fun _ => rfl⟩ hcan hkl
  exact ⟨g, te, hv.exactView rfl ▸ hg, hc, hk⟩

theorem Hides.extension_node {a : Arena} {i : Idx} {f k ch s u t}
    (hv : Hides u t) (ht : subtreeAt f a i = some u) (hc : Canonical t)
    (hn : nodesView a i.val = some (.Extension k ch s)) : ∃ ds, t = .ext k.nibbles (.branch ds) := by
  have hx : ∃ c, u = .ext k.nibbles c := by
    cases ch with
    | Blinded =>
      obtain ⟨g, rfl⟩ := subtreeAt_pos ht
      simp [subtreeAt, hn] at ht; exact ⟨_, ht.symm⟩
    | Revealed => obtain ⟨_, _, _, -, -, -, he⟩ := ext_tree hn ht; exact ⟨_, he⟩
  obtain ⟨c, rfl⟩ := hx
  obtain ⟨d, rfl, -⟩ := Hides.ext_iff.mp hv
  cases hc with
  | ext _ hb _ => cases d <;> simp [ATrie.isBranch] at hb ⊢

theorem diverged_depth {a : Arena} {e : Entry} {L g : Nat} {u te : ATrie}
    (hsubE : subtreeAt g a e.index = some u) (hv : Hides u te)
    (hcan : Canonical te) (hkl : KeysLen te (L - e.path_len.val)) (hple : e.path_len.val ≤ L) :
    (∀ s v k, nodesView a e.index.val = some (.Leaf s v k) → e.path_len.val + k.nibbles.length = L) ∧
    (∀ nod, nodesView a e.index.val = some nod → (nod matches .Branch _ | .Extension ..) →
      e.path_len.val + (shortKeyOf nod).length < L) := by
  obtain ⟨p, w, hp⟩ := canonical_entry hcan
  have hpl := hkl p w hp
  refine ⟨fun s v k hn => ?_, fun nod hn hk => ?_⟩
  · rw [subtreeAt_leaf hn hsubE] at hv; cases hv
    simp only [ATrie.entries, List.mem_singleton, Prod.mk.injEq] at hp
    obtain ⟨rfl, -⟩ := hp; omega
  · cases nod with
    | Branch B =>
      obtain ⟨G, rfl⟩ := subtreeAt_pos hsubE
      simp only [subtreeAt, hn, branchTree] at hsubE
      obtain ⟨ts, -, rfl⟩ := Option.map_eq_some_iff.mp hsubE
      obtain ⟨_, rfl, -⟩ := Hides.branch_iff.mp hv
      have : p.length ≠ 0 := by simpa using branch_entry_ne_nil hp
      simp only [shortKeyOf, List.length_nil]; omega
    | Extension k ch s =>
      obtain ⟨_, rfl⟩ := hv.extension_node hsubE hcan hn
      obtain ⟨q, rfl, hq⟩ := (abstract.mem_ext_iff _ _ _ _).mp hp
      have : q.length ≠ 0 := by simpa using branch_entry_ne_nil hq
      simp only [shortKeyOf, List.length_append] at hpl ⊢; omega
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
  obtain ⟨hleafD, hinnerD⟩ := diverged_depth hsubE (.refl _) hcte hkte hple
  apply spec_mono (upsert_diverged_root a hwf hok hU hnd root base c fp hinv hpath e hl hout hnoE hleafD
    hinnerD hguard hcap hroot hneA ht value hv)
  rintro r ⟨⟨hwf', g', t', h1, h2, h3⟩, hi⟩
  refine ⟨⟨hwf', g', t', h1, h2, h3.canonical hcan, keysLen_upd hkl h2 (by simp)⟩, hi⟩

end reth_trie_sparse.spec
