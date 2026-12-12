import RethTrieSparse.Spec.UpdSplit

/-! # Leaf updates on the arena: a diverged key

replace_lift: once the head's subtree is rebuilt at a new node, `replace_head_index` points the
parent's child slot (or the root) at it, and the update lifts to the root.
upsert_diverged_root: `upsert_leaf` after a seek that left a leaf's or an extension's key part way. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Upd Canonical)

theorem slots_replace {a a' : Arena} (hb : BlindedLe a a') {f f' : Nat} {B B' : BranchData}
    (hm : maskOf B' = maskOf B) {x : Fin 16} (hx : (maskOf B).testBit x.val = true)
    {nb : arena.node_arena.BranchChild}
    (hch : childrenOf B' = (childrenOf B).set (rank (maskOf B) x.val) nb)
    {ts : List ATrie} (hts : slotsTree f a B 16 0 = some ts)
    (hlen : rank (maskOf B) x.val < (childrenOf B).length) (hnbT : nb.val < TAG)
    {tc' : ATrie} (htc' : subtreeAt f' a' nb = some tc')
    (hsib : ∀ y : Nat, y < 16 → y ≠ x.val → (maskOf B).testBit y = true → ∀ c2,
      (childrenOf B)[rank (maskOf B) y]? = some c2 → c2.val < TAG → AgreeFrom a a' c2.val) :
    slotsTree (max f f') a' B' 16 0 = some (ts.set x.val tc') := by
  obtain ⟨hl, hget⟩ := slotsTree_get hts
  apply slotsTree_of_get (by simp [hl])
  intro i hi
  simp only [Nat.zero_add]
  by_cases hix : i = x.val
  · subst hix
    rw [List.getElem?_set_self (by omega)]
    unfold slotTree
    rw [hm, if_pos hx, hch, List.getElem?_set_self hlen]
    simp only
    rw [if_neg (show ¬ TAG ≤ nb.val by omega)]
    exact subtreeAt_mono (Nat.le_max_right _ _) htc'
  · rw [List.getElem?_set_ne (Ne.symm hix)]
    have hg := hget i hi
    simp only [Nat.zero_add] at hg
    rw [← hg]
    unfold slotTree
    rw [hm, hch]
    by_cases hbit : (maskOf B).testBit i = true
    · simp only [hbit, ite_true]
      have hrne : rank (maskOf B) x.val ≠ rank (maskOf B) i := by
        rcases Nat.lt_or_gt_of_ne hix with h | h
        · have := rank_lt_rank h hbit; omega
        · have := rank_lt_rank h hx; omega
      rw [List.getElem?_set_ne hrne]
      cases hc2 : (childrenOf B)[rank (maskOf B) i]? with
      | none => rfl
      | some c2 =>
        simp only
        by_cases hT : TAG ≤ c2.val
        · simp only [hT, ite_true]
          cases hv : blindedView a (c2.val - TAG) with
          | none =>
            exfalso
            have : slotTree f a B i = none := by unfold slotTree; simp [hbit, hc2, hT, hv]
            rw [hg] at this
            rw [List.getElem?_eq_getElem (by omega)] at this
            simp at this
          | some r => rw [hb _ _ hv]
        · simp only [hT, ite_false]
          have hs : slotTree f a B i = subtreeAt f a c2 := by unfold slotTree; simp [hbit, hc2, hT]
          rw [hg] at hs
          rw [List.getElem?_eq_getElem (by omega)] at hs
          have h1 := subtreeAt_frame hb hs.symm (hsib i hi hix hbit c2 hc2 (by omega))
          rw [subtreeAt_mono (Nat.le_max_left _ _) h1]
          exact hs
    · simp only [hbit, Bool.false_eq_true, ite_false]

theorem node_replace {a a' : Arena} (hb : BlindedLe a a') {i j : arena.node_arena.Index} {nod : Node}
    {B B' : BranchData} (hn : nodesView a i.val = some nod)
    (hn' : ∀ k ch s, nod = .Extension k ch s → ∃ s', nodesView a' i.val = some (.Extension k ch s')) (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B))
    (hB' : nodesView a' j.val = some (.Branch B')) (hm : maskOf B' = maskOf B)
    {f : Nat} {t : ATrie} (ht : subtreeAt (f + 1) a i = some t)
    {x : Fin 16} (hx : (maskOf B).testBit x.val = true) {c nb : arena.node_arena.BranchChild}
    (hc : (childrenOf B)[rank (maskOf B) x.val]? = some c) (hcT : c.val < TAG) (hnbT : nb.val < TAG)
    (hch : childrenOf B' = (childrenOf B).set (rank (maskOf B) x.val) nb)
    {tc tc' : ATrie} (htc : subtreeAt f a c = some tc) {f' : Nat} (htc' : subtreeAt f' a' nb = some tc')
    {k : List (Fin 16)} {v : ByteArray} (hu : Upd tc tc' k v)
    (hsib : ∀ y : Nat, y < 16 → y ≠ x.val → (maskOf B).testBit y = true → ∀ c2,
      (childrenOf B)[rank (maskOf B) y]? = some c2 → c2.val < TAG → AgreeFrom a a' c2.val) :
    ∃ g t', subtreeAt g a' i = some t' ∧ Upd t t' (shortKeyOf nod ++ x :: k) v ∧
      (Canonical t → Canonical tc' → Canonical t') := by
  have hlen : rank (maskOf B) x.val < (childrenOf B).length := (List.getElem?_eq_some_iff.mp hc).1
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k0, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
    rw [hn] at hB; cases hB
    unfold subtreeAt at ht; rw [hn] at ht
    simp only [branchTree, Option.map_eq_some_iff] at ht
    obtain ⟨ts, hts, rfl⟩ := ht
    have hl := (slotsTree_get hts).1
    have hs := slots_replace hb hm hx hch hts hlen hnbT htc' hsib
    have hx' := slot_child hts hx hc hcT htc
    refine ⟨max f f' + 1, .branch (ts.set x.val tc'), ?_, ?_, ?_⟩
    · unfold subtreeAt; rw [hB']; simp [branchTree, hs]
    · simpa [shortKeyOf] using abstract.upd_branch hl hx' hu
    · intro h1 h2; exact abstract.canonical_set h1 _ h2
  · cases ch with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j0 =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      obtain ⟨s', hn2⟩ := hn' _ _ _ rfl
      unfold subtreeAt at ht; rw [hn] at ht; simp only [hB] at ht
      simp only [branchTree, Option.map_map, Option.map_eq_some_iff] at ht
      obtain ⟨ts, hts, rfl⟩ := ht
      have hl := (slotsTree_get hts).1
      have hs := slots_replace hb hm hx hch hts hlen hnbT htc' hsib
      have hx' := slot_child hts hx hc hcT htc
      refine ⟨max f f' + 1, .ext k0.nibbles (.branch (ts.set x.val tc')), ?_, ?_, ?_⟩
      · unfold subtreeAt; rw [hn2]; simp [hB', branchTree, hs]
      · simpa [shortKeyOf] using abstract.upd_ext (abstract.upd_branch hl hx' hu) k0.nibbles
      · intro h1 h2
        cases h1 with
        | ext hk hbr hcb => exact abstract.canonical_ext_set (.ext hk hbr hcb) (abstract.canonical_set hcb _ h2) rfl


theorem lift_step_replace {a a' : Arena} (hb : BlindedLe a a') (hok : SeekOK a) (hnd : ChildNodup a)
    {P : List (Fin 16)} {v : ByteArray} {r y : Entry} (hl : SLink a P r y)
    {nb : arena.node_arena.Index} (hnbT : nb.val < TAG)
    (hkept : ∀ nod j B, nodesView a r.index.val = some nod → branchIdxOf nod r.index = some j →
      nodesView a j.val = some (.Branch B) →
      (∀ k ch s, nod = .Extension k ch s → ∃ s', nodesView a' r.index.val = some (.Extension k ch s')) ∧
      ∃ B', nodesView a' j.val = some (.Branch B') ∧ maskOf B' = maskOf B ∧
      ∀ d, (childrenOf B)[d]? = some y.index → childrenOf B' = (childrenOf B).set d nb)
    (hsib : SibAgree a a' P r y) (hne : ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    (hy : ∀ fy ty, subtreeAt fy a y.index = some ty → ∃ g ty', subtreeAt g a' nb = some ty' ∧
      Upd ty ty' (P.drop y.path_len.val) v ∧ (Canonical ty → Canonical ty')) :
    ∀ f tr, subtreeAt f a r.index = some tr → ∃ g tr', subtreeAt g a' r.index = some tr' ∧
      Upd tr tr' (P.drop r.path_len.val) v ∧ (Canonical tr → Canonical tr') := by
  intro f tr ht
  obtain ⟨nod, j, B, x, hn, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  obtain ⟨hn', B', hB', hmB, hchB⟩ := hkept nod j B hn hj hB
  have hchB' := hchB _ hch
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht hn hj
  rw [hB] at hB0; cases hB0
  have hd := rank_lt_of_testBit x.isLt htb
  obtain ⟨c, hc, hslot⟩ := slot_of_dense hts hd
  rw [hch] at hc; cases hc
  rw [setBits_getElem_rank x.isLt htb, if_neg (show ¬ TAG ≤ y.index.val by omega)] at hslot
  obtain ⟨hl16, -⟩ := slotsTree_get hts
  rw [List.getElem?_eq_getElem (by omega)] at hslot
  have hty := hslot.symm
  obtain ⟨g, ty', hty', hu, hcan⟩ := hy F _ hty
  have hsib' : ∀ z : Nat, z < 16 → z ≠ x.val → (maskOf B).testBit z = true → ∀ c2,
      (childrenOf B)[rank (maskOf B) z]? = some c2 → c2.val < TAG → AgreeFrom a a' c2.val := by
    intro z hz hzx hzb c2 hc2 hc2T
    refine hsib nod j B hn hj hB z hz hzb c2 hc2 hc2T (fun heq => hzx ?_)
    subst heq
    have := hnd _ _ hB _ _ _ hc2 hch hc2T
    rcases Nat.lt_or_gt_of_ne hzx with h | h
    · have := rank_lt_rank h hzb; omega
    · have := rank_lt_rank h htb; omega
  obtain ⟨g', tr', h1, h2, h3⟩ := node_replace hb hn hn' hj hB hB' hmB ht htb hch hlt hnbT hchB' hty hty' hu hsib'
  refine ⟨g', tr', h1, ?_, fun hc => h3 hc (hcan ?_)⟩
  · rw [drop_split hpre hx, ← hpl]; exact h2
  · obtain ⟨m, hm⟩ := ((hok _ _ hB).2.2.2 B rfl).2 _ (List.mem_of_getElem? hch) hlt
    have hs := (hok _ _ hm).2.1
    exact canonical_slots ht hn hj hB hts hc _ (List.getElem_mem _)
      (subtreeAt_ne_empty hm (fun st h => hne st (h ▸ hm)) hs hty)


theorem subtreeAt_det {a : Arena} {f f' : Nat} {i : arena.node_arena.Index} {t t' : ATrie}
    (h : subtreeAt f a i = some t) (h' : subtreeAt f' a i = some t') : t = t' := by
  have h1 := subtreeAt_mono (Nat.le_max_left f f') h
  have h2 := subtreeAt_mono (Nat.le_max_right f f') h'
  rw [h1] at h2; exact Option.some.inj h2

theorem SChain.split2 {a : Arena} {P : List (Fin 16)} {p e : Entry} :
    ∀ l : List Entry, SChain a P (l ++ [p, e]) → SLink a P p e ∧ SChain a P (l ++ [p])
  | [], h => ⟨h.1, trivial⟩
  | [_], h => ⟨h.2.1, ⟨h.1, trivial⟩⟩
  | _ :: y :: l, h => by
    have ih := SChain.split2 (y :: l) h.2
    exact ⟨ih.1, ⟨h.1, ih.2⟩⟩

theorem SChain.last_denotes {a : Arena} {P : List (Fin 16)} {y : Entry} :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [y]) → ∀ {f t}, subtreeAt f a r.index = some t →
      ∃ f' t', subtreeAt f' a y.index = some t'
  | [], _, h, _, _, ht => h.1.child_denotes ht
  | z :: l, _, h, _, _, ht => by
    obtain ⟨f', tz, hz⟩ := h.1.child_denotes ht
    exact SChain.last_denotes l z h.2 hz

/-- After the head's subtree is rebuilt at a new index nb, pointing the cursor (and the parent's
child slot, or the root) at nb lifts the update to the root. -/
theorem replace_lift (a : Arena) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor)
    (hinv : SInv a root base c.path.nibbles c.stack.val) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) {v : ByteArray}
    {fe : Nat} {te : ATrie} (hsubE : subtreeAt fe a e.index = some te)
    (a4 : Arena) (nb : arena.node_arena.Index) (tn : ATrie) (hwf4 : Wf a4) (hbl4 : blindedView a4 = blindedView a)
    (hnbT : nb.val < TAG)
    (hchg4 : ∀ w, nodesView a4 w ≠ nodesView a w → Reach a e.index.val w ∨ nodesView a w = none)
    (hsub : ∀ a'', BlindedLe a a'' → (∀ w, (Reach a e.index.val w ∨ nodesView a w = none) →
          nodesView a'' w = nodesView a4 w) → ∃ g, subtreeAt g a'' nb = some tn)
    (hu : Upd te tn (c.path.nibbles.drop e.path_len.val) v) (hcan : Canonical te → Canonical tn) :
    spec (arena.cursor.ArenaCursor.replace_head_index c a4 root nb) (fun x => Wf x.2.1 ∧
      ∃ g t', subtreeAt g x.2.1 x.2.2 = some t' ∧ Upd t t' (c.path.nibbles.drop base) v ∧
        (Canonical t → Canonical t')) := by
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
  obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  rcases List.eq_nil_or_concat' es with rfl | ⟨l, p, rfl⟩
  · simp only [List.nil_append] at hes
    rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    have hp : e.path_len.val ≤ c.path.nibbles.length := h0p ▸ hinv.base_le
    obtain ⟨c', hr, -, -⟩ := replace_head_root c a4 root nb e hes hp
    rw [hr, spec_ok]
    obtain ⟨g, hg⟩ := hsub a4 (fun s r h => by rw [hbl4]; exact h) (fun w _ => rfl)
    rw [h0i] at hsubE
    have := subtreeAt_det ht hsubE; subst this
    exact ⟨hwf4, g, tn, hg, h0p ▸ hu, hcan⟩
  · have hst : c.stack.val = l ++ [p, e] := by rw [hes]; simp
    have hc := hinv.chain; rw [hst] at hc
    obtain ⟨hlA, hcp⟩ := SChain.split2 l hc
    have hneE : ∀ st, nodesView a e.index.val ≠ some (.EmptyRoot st) :=
      hnoE e (by rw [hst]; cases l <;> simp)
    rw [hst] at h0
    obtain ⟨fp, tp, htp⟩ : ∃ fp tp, subtreeAt fp a p.index = some tp := by
      cases l with
      | nil =>
        simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
        exact ⟨f, t, h0i ▸ ht⟩
      | cons r l' =>
        simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
        exact SChain.last_denotes l' r hcp (h0i ▸ ht)
    have hkp : ShapeKept a a4 p := shapeKept_of hok hlA .refl htp hchg4
    have hl4 : SLink a4 c.path.nibbles p e := SLink.kept hlA hkp
    obtain ⟨c', a', nod, j, B, x, sv, hr, -, -, hn4, hj4, hB4, hx4, htb4, hch4, hsv, hwf', hv', hbl'⟩ :=
      replace_head_parent c a4 hwf4 root nb l p e hst hl4 hnbT
    rw [hr, spec_ok]
    refine ⟨hwf', ?_⟩
    obtain ⟨nodA, jA, BA, xA, hnA, hjA, hBA, hpreA, hxA, htbA, hchA, hltA, hplA⟩ := id hlA
    obtain ⟨nod4, B4, hn4', he4, hB4', hcB4, hmB4⟩ := hkp nodA jA BA hnA hjA hBA
    have hnn : nod = nod4 := by rw [hn4] at hn4'; exact Option.some.inj hn4'
    subst hnn
    have hjj : j = jA := by rw [erase_branchIdxOf he4, hjA] at hj4; exact (Option.some.inj hj4).symm
    subst hjj
    have hBB : B = B4 := by rw [hB4] at hB4'; exact Option.some.inj (by simpa using hB4')
    subst hBB
    have hxx : x = xA := by
      rw [erase_shortKeyOf he4, hxA] at hx4; exact (Option.some.inj hx4).symm
    subst hxx
    have hb' : BlindedLe a a' := fun s r h => by rw [hbl', hbl4]; exact h
    have hother : ∀ w, w ≠ j.val → nodesView a' w = nodesView a4 w := by
      intro w hw; rw [hv', Function.update_of_ne hw]
    obtain ⟨gj, tj, htj⟩ := branchIdx_denotes htp hnA hjA hBA
    have hje : ChildOf a j.val e.index.val := Or.inr ⟨BA, e.index, hBA, List.mem_of_getElem? hchA, hltA, rfl⟩
    have hjr : ¬ Reach a e.index.val j.val := fun h => no_cycle hok _ htj (Relation.TransGen.head' hje h)
    have hjocc : nodesView a j.val ≠ none := by rw [hBA]; simp
    have hy : ∀ fy ty, subtreeAt fy a e.index = some ty → ∃ g ty', subtreeAt g a' nb = some ty' ∧
        Upd ty ty' (c.path.nibbles.drop e.path_len.val) v ∧ (Canonical ty → Canonical ty') := by
      intro fy ty hty
      have := subtreeAt_det hsubE hty; subst this
      obtain ⟨g, hg⟩ := hsub a' hb' (fun w hw => by
        by_cases hwj : w = j.val
        · subst hwj; exfalso
          rcases hw with h | h
          · exact hjr h
          · exact hjocc h
        · exact hother w hwj)
      exact ⟨g, tn, hg, hu, hcan⟩
    have hkept : ∀ nod0 j0 B0, nodesView a p.index.val = some nod0 → branchIdxOf nod0 p.index = some j0 →
        nodesView a j0.val = some (.Branch B0) →
        (∀ k ch s, nod0 = .Extension k ch s → ∃ s', nodesView a' p.index.val = some (.Extension k ch s')) ∧
        ∃ B', nodesView a' j0.val = some (.Branch B') ∧ maskOf B' = maskOf B0 ∧
        ∀ d, (childrenOf B0)[d]? = some e.index → childrenOf B' = (childrenOf B0).set d nb := by
      intro nod0 j0 B0 hn0 hj0 hB0
      rw [hnA] at hn0; cases hn0; rw [hjA] at hj0; cases hj0; rw [hBA] at hB0; cases hB0
      refine ⟨?_, { B with children := sv }, by rw [hv', Function.update_self], hmB4, ?_⟩
      · intro k ch s hks
        subst hks
        have hpj : p.index.val ≠ j.val := by intro h; rw [h, hBA] at hnA; cases hnA
        rw [hother _ hpj, hn4]
        cases nod with
        | Extension k1 ch1 s1 =>
          simp only [erase, arena.nodes.ArenaSparseNode.Extension.injEq, and_true] at he4
          obtain ⟨rfl, rfl⟩ := he4
          exact ⟨s1, rfl⟩
        | _ => simp [erase] at he4
      · intro d hd
        have hdr := hnd _ _ hBA _ _ _ hd hchA hltA
        show sv.items.val = _
        rw [hsv, hcB4, hmB4, hdr]
    have hs4 := sibAgree_of' hok hU hnd hlA htp hchg4
    have hsib : SibAgree a a' c.path.nibbles p e := by
      intro nod0 j0 B0 hn0 hj0 hB0 z hz hzb c2 hc2 hc2T hne w hw
      rw [hnA] at hn0; cases hn0; rw [hjA] at hj0; cases hj0; rw [hBA] at hB0; cases hB0
      by_cases hwj : w = j.val
      · subst hwj; exfalso
        have hc2c : ChildOf a j.val c2.val := Or.inr ⟨BA, c2, hBA, List.mem_of_getElem? hc2, hc2T, rfl⟩
        exact no_cycle hok _ htj (Relation.TransGen.head' hc2c hw)
      · rw [hother w hwj]; exact hs4 nodA j BA hnA hjA hBA z hz hzb c2 hc2 hc2T hne w hw
    have hhead := lift_step_replace hb' hok hnd hlA hnbT hkept hsib hneE hy
    cases l with
    | nil =>
      simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
      rw [← h0i] at ht
      obtain ⟨g, tr', h1, h2, h3⟩ := hhead f t ht
      exact ⟨g, tr', h0i ▸ h1, h0p ▸ h2, h3⟩
    | cons r l' =>
      simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
      rw [← h0i] at ht
      have hrp : Reach a p.index.val e.index.val := hlA.reach
      have hchg' : ∀ z, nodesView a' z ≠ nodesView a z → Reach a p.index.val z ∨ nodesView a z = none := by
        intro z hz
        by_cases hzj : z = j.val
        · subst hzj; left
          rcases branchIdx_step hnA hjA with h | h
          · rw [← h]; exact .refl
          · exact .single h
        · rw [hother z hzj] at hz
          rcases hchg4 z hz with h | h
          · exact Or.inl (hrp.trans h)
          · exact Or.inr h
      have hka := keptAlong_of_below (a' := a') hok hU hnd hchg' l' r hcp f t ht
      have hne : ∀ y ∈ l' ++ [p], ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st) := by
        intro y hy; apply hnoE; rw [hst]; simp at hy ⊢; tauto
      obtain ⟨g, tr', h1, h2, h3⟩ := lift_chain hb' hok hnd hhead l' r hcp hka hne f t ht
      exact ⟨g, tr', h0i ▸ h1, h0p ▸ h2, h3⟩


theorem diverged_kind {a : Arena} {P : List (Fin 16)} {e : Entry} (hout : SeekOut a P .Diverged e)
    (hleafD : ∀ s v k, nodesView a e.index.val = some (.Leaf s v k) → e.path_len.val + k.nibbles.length = P.length)
    (hinnerD : ∀ nod, nodesView a e.index.val = some nod → (nod matches .Branch _ | .Extension ..) →
      e.path_len.val + (shortKeyOf nod).length < P.length)
    (hguard : ∀ k r s, nodesView a e.index.val ≠ some (.Extension k (.Blinded r) s)) :
    ∃ nod k, nodesView a e.index.val = some nod ∧
      ((∃ s v0, nod = .Leaf s v0 k) ∨ (∃ ch s, nod = .Extension k (.Revealed ch) s)) ∧
      model.commonPrefix (P.drop e.path_len.val) k.nibbles < (P.drop e.path_len.val).length ∧
      model.commonPrefix (P.drop e.path_len.val) k.nibbles < k.nibbles.length := by
  obtain ⟨nod, hn, hcase⟩ := hout
  rcases hcase with ⟨s, v, k, rfl, hk⟩ | ⟨k, ch, s, rfl, hk⟩ | ⟨hm, hle⟩
  · have hlen := hleafD s v k hn
    obtain ⟨h1, h2, h3⟩ := commonPrefix_spec (P.drop e.path_len.val) k.nibbles
    obtain ⟨d, hd⟩ : ∃ d, model.commonPrefix (P.drop e.path_len.val) k.nibbles = d := ⟨_, rfl⟩
    rw [hd] at h1 h2 h3
    have hQ : (P.drop e.path_len.val).length = k.nibbles.length := by simp; omega
    have hlt : d < k.nibbles.length := by
      by_contra hc
      have hdk : d = k.nibbles.length := by omega
      rw [hdk, List.take_length] at h1
      rw [← hQ, List.take_length] at h1
      exact hk h1.symm
    exact ⟨_, k, hn, Or.inl ⟨s, v, rfl⟩, by rw [hd]; omega, by rw [hd]; omega⟩
  · cases ch with
    | Blinded r => exact absurd hn (hguard k r s)
    | Revealed j =>
      have hin := hinnerD _ hn rfl
      simp only [shortKeyOf] at hin
      obtain ⟨h1, h2, h3⟩ := commonPrefix_spec (P.drop e.path_len.val) k.nibbles
      obtain ⟨d, hd⟩ : ∃ d, model.commonPrefix (P.drop e.path_len.val) k.nibbles = d := ⟨_, rfl⟩
      rw [hd] at h1 h2 h3
      have hlt : d < k.nibbles.length := by
        by_contra hc
        have hdk : d = k.nibbles.length := by omega
        rw [hdk, List.take_length] at h1
        exact hk h1
      refine ⟨_, k, hn, Or.inr ⟨j, s, rfl⟩, ?_, by rw [hd]; exact hlt⟩
      rw [hd]; simp only [List.length_drop]; omega
  · exfalso; have := hinnerD nod hn hm; omega

theorem SChain.last_pl_le {a : Arena} {P : List (Fin 16)} {y : Entry} :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [y]) → y.path_len.val ≤ P.length
  | [], _, h => h.1.pl_le.2
  | z :: l, _, h => SChain.last_pl_le l z h.2

theorem head_denotes {a : Arena} {root : arena.node_arena.Index} {base : Nat} {P : List (Fin 16)} {c : Cursor}
    (hinv : SInv a root base P c.stack.val) {e : Entry} (hl : c.stack.val.getLast? = some e)
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) : ∃ fe te, subtreeAt fe a e.index = some te := by
  obtain ⟨e0, rest, h0, h0i, -⟩ := hinv.bottom
  obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  have hc := hinv.chain
  rw [hes] at h0 hc
  cases es with
  | nil => simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0; exact ⟨f, t, h0i ▸ ht⟩
  | cons r l =>
    simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    exact SChain.last_denotes l r hc (h0i ▸ ht)

theorem replace_inv (a : Arena) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor)
    (hinv : SInv a root base c.path.nibbles c.stack.val) (e : Entry) (hl : c.stack.val.getLast? = some e)
    (hroot : ∀ p, ¬ ChildOf a p root.val) {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t)
    (hcap : a.nodes.val.length + 3 ≤ TAG)
    (a4 : Arena) (nb : arena.node_arena.Index) (hwf4 : Wf a4) (hsh : SplitShape a a4 e.index nb)
    (hnbT : nb.val < TAG)
    (hchg4 : ∀ w, nodesView a4 w ≠ nodesView a w → Reach a e.index.val w ∨ nodesView a w = none) :
    spec (arena.cursor.ArenaCursor.replace_head_index c a4 root nb) (fun x =>
      SeekOK x.2.1 ∧ UniqParent x.2.1 ∧ ChildNodup x.2.1 ∧ ∀ p, ¬ ChildOf x.2.1 p x.2.2.val) := by
  obtain ⟨a1, z1, z2, lf, NB, hA1, hz1, hz2, hz12, hz1T, hz2T, hlf, hNB, hpop, h4⟩ := hsh
  obtain ⟨hok1, hU1, hnd1, he1, hag1, hpar1⟩ := a1_inv hok hU hnd hA1
  have hea : ∃ m, nodesView a e.index.val = some m := by
    rcases hA1 with ⟨_, _, _, _, _, _, h, -⟩ | ⟨_, _, _, _, _, _, h, -⟩ | ⟨_, _, _, _, h, -⟩ <;> exact ⟨_, h⟩
  have heT : e.index.val < TAG := by
    obtain ⟨m, hm⟩ := hea
    have := (List.getElem?_eq_some_iff.mp (nodesView_some.mp hm).1).1; omega
  have hfree1 : ∀ w, (∀ p, ¬ ChildOf a p w) → ∀ p, ¬ ChildOf a1 p w := by
    intro w hw p hp; obtain ⟨p', h'⟩ := hpar1 p w hp; exact hw p' h'
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
  obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  rcases List.eq_nil_or_concat' es with rfl | ⟨l, p, rfl⟩
  · simp only [List.nil_append] at hes
    rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    have hp : e.path_len.val ≤ c.path.nibbles.length := h0p ▸ hinv.base_le
    obtain ⟨c', hr, -, -⟩ := replace_head_root c a4 root nb e hes hp
    rw [hr, spec_ok]
    exact split_root_inv hok1 hU1 hnd1 he1 heT hz1 hz2 hz12 hz1T hz2T hlf hNB hpop h4
      (hfree1 _ (by rw [h0i]; exact hroot))
  · have hst : c.stack.val = l ++ [p, e] := by rw [hes]; simp
    have hc := hinv.chain; rw [hst] at hc
    obtain ⟨hlA, hcp⟩ := SChain.split2 l hc
    rw [hst] at h0
    obtain ⟨fp, tp, htp⟩ : ∃ fp tp, subtreeAt fp a p.index = some tp := by
      cases l with
      | nil =>
        simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
        exact ⟨f, t, h0i ▸ ht⟩
      | cons r l' =>
        simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
        exact SChain.last_denotes l' r hcp (h0i ▸ ht)
    have hkp : ShapeKept a a4 p := shapeKept_of hok hlA .refl htp hchg4
    have hl4 : SLink a4 c.path.nibbles p e := SLink.kept hlA hkp
    obtain ⟨c', a', nod, j, B, x, sv, hr, -, -, hn4, hj4, hB4, hx4, htb4, hch4, hsv, hwf', hv', hbl'⟩ :=
      replace_head_parent c a4 hwf4 root nb l p e hst hl4 hnbT
    rw [hr, spec_ok]
    obtain ⟨nodA, jA, BA, xA, hnA, hjA, hBA, hpreA, hxA, htbA, hchA, hltA, hplA⟩ := id hlA
    obtain ⟨nod4, B4, hn4', he4, hB4', hcB4, hmB4⟩ := hkp nodA jA BA hnA hjA hBA
    have hnn : nod = nod4 := by rw [hn4] at hn4'; exact Option.some.inj hn4'
    subst hnn
    have hjj : j = jA := by rw [erase_branchIdxOf he4, hjA] at hj4; exact (Option.some.inj hj4).symm
    subst hjj
    obtain ⟨gj, tj, htj⟩ := branchIdx_denotes htp hnA hjA hBA
    have hje : ChildOf a j.val e.index.val := Or.inr ⟨BA, e.index, hBA, List.mem_of_getElem? hchA, hltA, rfl⟩
    have hjr : ¬ Reach a e.index.val j.val := fun h => no_cycle hok _ htj (Relation.TransGen.head' hje h)
    have hjA1 : nodesView a1 j.val = some (.Branch BA) := by
      by_cases h : nodesView a1 j.val = nodesView a j.val
      · rw [h, hBA]
      · exfalso
        rcases hag1 _ h with h' | h'
        · rw [h'] at hjr; exact hjr .refl
        · exact hjr (.single h')
    obtain ⟨-, -, -, -, -, hkeep, -⟩ := split4_inv hok1 hnd1 he1 heT hz1 hz2 hz12 hz1T hz2T hlf hNB hpop h4
    have hBB : B = BA := by
      have h := hkeep _ _ hjA1; rw [hB4] at h; simpa using h
    subst hBB
    obtain ⟨g1, g2, g3, g4⟩ := split_parent_inv hok1 hU1 hnd1 he1 heT hz1 hz2 hz12 hz1T hz2T hlf hNB hpop h4 hnbT
      (B'' := { B with children := sv }) hjA1 hch4 hsv rfl hv'
    have hre : root.val ≠ e.index.val := by intro h; rw [← h] at hje; exact hroot _ hje
    have hra : nodesView a1 root.val = nodesView a root.val := by
      by_contra h
      rcases hag1 _ h with h' | h'
      · exact hre h'
      · exact hroot _ h'
    refine ⟨g1, g2, g3, g4 root.val ?_ hre (hfree1 _ hroot)⟩
    rw [hra]; exact subtreeAt_ne_none ht

theorem spec_and {α : Type} {m : Result α} {P Q : α → Prop} (h1 : spec m P) (h2 : spec m Q) :
    spec m (fun x => P x ∧ Q x) := by
  obtain ⟨v, rfl, hp⟩ := spec_to_ok h1
  rw [spec_ok] at h2 ⊢; exact ⟨hp, h2⟩

theorem upsert_diverged_root (a : Arena) (hwf : Wf a) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor) (fp : nybbles.nibbles.Nibbles)
    (hinv : SInv a root base fp.nibbles c.stack.val) (hpath : c.path = fp) (e : Entry)
    (hl : c.stack.val.getLast? = some e) (hout : SeekOut a fp.nibbles .Diverged e)
    (hnoE : ∀ y ∈ c.stack.val.tail, ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    (hleafD : ∀ s v k, nodesView a e.index.val = some (.Leaf s v k) →
      e.path_len.val + k.nibbles.length = fp.nibbles.length)
    (hinnerD : ∀ nod, nodesView a e.index.val = some nod → (nod matches .Branch _ | .Extension ..) →
      e.path_len.val + (shortKeyOf nod).length < fp.nibbles.length)
    (hguard : ∀ k r s, nodesView a e.index.val ≠ some (.Extension k (.Blinded r) s))
    (hcap : a.nodes.val.length + 3 ≤ TAG) (hroot : ∀ p, ¬ ChildOf a p root.val)
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .Diverged ⦃ r =>
      (Wf r.2.1 ∧ ∃ g t', subtreeAt g r.2.1 r.2.2.2 = some t' ∧
        Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧ (Canonical t → Canonical t')) ∧
      SeekOK r.2.1 ∧ UniqParent r.2.1 ∧ ChildNodup r.2.1 ∧ ∀ p, ¬ ChildOf r.2.1 p r.2.2.2.val ⦄ := by
  subst hpath
  obtain ⟨nod, k, hn, hkind, hd1, hd2⟩ := diverged_kind hout hleafD hinnerD hguard
  obtain ⟨fe, te, hsubE⟩ := head_denotes hinv hl ht
  have hple : e.path_len.val ≤ c.path.nibbles.length := by
    obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
    have := hinv.base_le
    obtain ⟨e0, rest, h0, -, h0p⟩ := hinv.bottom
    have hc := hinv.chain
    rw [hes] at h0 hc
    cases es with
    | nil => simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0; omega
    | cons r l => exact SChain.last_pl_le l r hc
  unfold arena.ArenaParallelSparseTrie.upsert_leaf
  simp only [cursor_head_spec c e hl, core.option.Option.expect, Result.ofOption, bind_ok,
    arena.cursor.ArenaCursor.head_path_len, head_entry_spec c e hl, lift]
  rw [slice_from_spec c.path _ e.path_len.val (by rw [u8_cast_usize_val]) hple, bind_ok]
  refine spec_bind (Pₘ := fun x : Bool × Arena × Cursor × arena.node_arena.Index => (Wf x.2.1 ∧ ∃ g t',
      subtreeAt g x.2.1 x.2.2.2 = some t' ∧ Upd t t' (c.path.nibbles.drop base) (model.toBytes value.val) ∧
        (Canonical t → Canonical t')) ∧
      SeekOK x.2.1 ∧ UniqParent x.2.1 ∧ ChildNodup x.2.1 ∧ ∀ p, ¬ ChildOf x.2.1 p x.2.2.2.val)
    (split_spec a hwf hok c root e hl _ value nod hn k hkind hd1 hd2 hcap hsubE hv _ ?_) ?_
  · intro a4 nb tn flag hwf4 hsh hbl4 hnbT hchg4 hsub hu hcan
    exact spec_and
      (replace_lift a hok hU hnd root base c hinv e hl hnoE ht hsubE a4 nb tn hwf4 hbl4 hnbT hchg4 hsub hu hcan)
      (replace_inv a hok hU hnd root base c hinv e hl hroot ht hcap a4 nb hwf4 hsh hnbT hchg4)
  · rintro ⟨flag, a1, c1, r1⟩ hpost
    simp only [arena.cursor.ArenaCursor.depth, bind_ok]
    show spec (Std.bind (ite _ _ _) _) _
    split <;> simp only [bind_ok, spec_ok] <;> exact hpost

end reth_trie_sparse.spec
