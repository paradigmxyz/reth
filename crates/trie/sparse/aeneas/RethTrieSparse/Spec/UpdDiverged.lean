import RethTrieSparse.Spec.UpdSplit

/-! # Leaf updates on the arena: a diverged key

replace_lift: once the head's subtree is rebuilt at a new node, `replace_head_index` points the
parent's child slot (or the root) at it, and the update lifts to the root.
upsert_diverged_root: `upsert_leaf` after a seek that left a leaf's or an extension's key part way. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Change Upd Canonical)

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
    {k : List (Fin 16)} {v : ByteArray → Prop} (hu : Change tc tc' k v)
    (hsib : ∀ y : Nat, y < 16 → y ≠ x.val → (maskOf B).testBit y = true → ∀ c2,
      (childrenOf B)[rank (maskOf B) y]? = some c2 → c2.val < TAG → AgreeFrom a a' c2.val) :
    ∃ g t', subtreeAt g a' i = some t' ∧ Change t t' (shortKeyOf nod ++ x :: k) v ∧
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
    {P : List (Fin 16)} {v : ByteArray → Prop} {r y : Entry} (hl : SLink a P r y)
    {nb : arena.node_arena.Index} (hnbT : nb.val < TAG)
    (hkept : ∀ nod j B, nodesView a r.index.val = some nod → branchIdxOf nod r.index = some j →
      nodesView a j.val = some (.Branch B) →
      (∀ k ch s, nod = .Extension k ch s → ∃ s', nodesView a' r.index.val = some (.Extension k ch s')) ∧
      ∃ B', nodesView a' j.val = some (.Branch B') ∧ maskOf B' = maskOf B ∧
      ∀ d, (childrenOf B)[d]? = some y.index → childrenOf B' = (childrenOf B).set d nb)
    (hsib : SibAgree a a' P r y) (hne : ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    (hy : ∀ fy ty, subtreeAt fy a y.index = some ty → ∃ g ty', subtreeAt g a' nb = some ty' ∧
      Change ty ty' (P.drop y.path_len.val) v ∧ (Canonical ty → Canonical ty')) :
    ∀ f tr, subtreeAt f a r.index = some tr → ∃ g tr', subtreeAt g a' r.index = some tr' ∧
      Change tr tr' (P.drop r.path_len.val) v ∧ (Canonical tr → Canonical tr') := by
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
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) {v : ByteArray → Prop}
    {fe : Nat} {te : ATrie} (hsubE : subtreeAt fe a e.index = some te)
    (a4 : Arena) (nb : arena.node_arena.Index) (tn : ATrie) (hwf4 : Wf a4) (hbl4 : blindedView a4 = blindedView a)
    (hnbT : nb.val < TAG)
    (hchg4 : ∀ w, nodesView a4 w ≠ nodesView a w → Reach a e.index.val w ∨ nodesView a w = none)
    (hsub : ∀ a'', BlindedLe a a'' → (∀ w, (Reach a e.index.val w ∨ nodesView a w = none) →
          nodesView a'' w = nodesView a4 w) → ∃ g, subtreeAt g a'' nb = some tn)
    (hu : Change te tn (c.path.nibbles.drop e.path_len.val) v) (hcan : Canonical te → Canonical tn) :
    spec (arena.cursor.ArenaCursor.replace_head_index c a4 root nb) (fun x => Wf x.2.1 ∧
      ∃ g t', subtreeAt g x.2.1 x.2.2 = some t' ∧ Change t t' (c.path.nibbles.drop base) v ∧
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
    obtain ⟨c', a', nod, j, B, x, sv, hr, -, -, hn4, hj4, hB4, hx4, htb4, hch4, hsv, hwf', hv', hbl', -⟩ :=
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
        Change ty ty' (c.path.nibbles.drop e.path_len.val) v ∧ (Canonical ty → Canonical ty') := by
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
  rcases hcase with ⟨s, v, k, rfl, hk⟩ | ⟨k, ch, s, rfl, hk⟩ | ⟨hm, hle, -⟩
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
    rcases hA1 with ⟨_, _, _, _, h, -⟩ | ⟨_, _, _, _, _, h, -⟩ | ⟨_, _, _, _, h, -⟩ <;> exact ⟨_, h⟩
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
    obtain ⟨c', a', nod, j, B, x, sv, hr, -, -, hn4, hj4, hB4, hx4, htb4, hch4, hsv, hwf', hv', hbl', -⟩ :=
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

/-- Changing one node that is neither a branch nor above one (a leaf or an empty root) keeps
every seek link: links only read branches and the nodes above them. -/
theorem SLink.update_flat {a a' : Arena} {h : Nat} {n n' : Node}
    (hn : nodesView a h = some n) (hnb : ∀ B, n ≠ .Branch B) (hni : ∀ i, branchIdxOf n i = none)
    (hview : nodesView a' = Function.update (nodesView a) h (some n'))
    {P : List (Fin 16)} {x y : Entry} (hl : SLink a P x y) : SLink a' P x y := by
  obtain ⟨nod, j, B, xn, hnx, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  have hxh : x.index.val ≠ h := by
    rintro hxh; rw [hxh, hn] at hnx; cases hnx; rw [hni] at hj; cases hj
  have hjh : j.val ≠ h := by
    rintro hjh; rw [hjh, hn] at hB; cases hB; exact hnb B rfl
  refine ⟨nod, j, B, xn, ?_, hj, ?_, hpre, hx, htb, hch, hlt, hpl⟩
  · rw [hview, Function.update_of_ne hxh]; exact hnx
  · rw [hview, Function.update_of_ne hjh]; exact hB

theorem SChain.update_flat {a a' : Arena} {h : Nat} {n n' : Node}
    (hn : nodesView a h = some n) (hnb : ∀ B, n ≠ .Branch B) (hni : ∀ i, branchIdxOf n i = none)
    (hview : nodesView a' = Function.update (nodesView a) h (some n')) {P : List (Fin 16)} :
    ∀ l : List Entry, SChain a P l → SChain a' P l
  | [], _ => trivial
  | [_], _ => trivial
  | _ :: y :: rest, hc => ⟨SLink.update_flat hn hnb hni hview hc.1, SChain.update_flat hn hnb hni hview (y :: rest) hc.2⟩

theorem SInv.update_flat {a a' : Arena} {h : Nat} {n n' : Node}
    (hn : nodesView a h = some n) (hnb : ∀ B, n ≠ .Branch B) (hni : ∀ i, branchIdxOf n i = none)
    (hview : nodesView a' = Function.update (nodesView a) h (some n'))
    {root : arena.node_arena.Index} {base : Nat} {P : List (Fin 16)} {st : List Entry}
    (hinv : SInv a root base P st) : SInv a' root base P st where
  chain := SChain.update_flat hn hnb hni hview st hinv.chain
  bottom := hinv.bottom
  base_le := hinv.base_le
  occ := fun e he => by
    by_cases heh : e.index.val = h
    · exact ⟨n', by rw [hview, heh, Function.update_self]⟩
    · rw [hview, Function.update_of_ne heh]; exact hinv.occ e he


theorem SChain.join2 {a : Arena} {P : List (Fin 16)} {p e : Entry} :
    ∀ l : List Entry, SChain a P (l ++ [p]) → SLink a P p e → SChain a P (l ++ [p, e])
  | [], _, h => ⟨h, trivial⟩
  | [_], hc, h => ⟨hc.1, ⟨h, trivial⟩⟩
  | _ :: y :: l, hc, h => ⟨hc.1, SChain.join2 (y :: l) hc.2 h⟩

theorem SChain.occ {a : Arena} {P : List (Fin 16)} {e : Entry} :
    ∀ l : List Entry, SChain a P (l ++ [e]) → ∀ x ∈ l, ∃ n, nodesView a x.index.val = some n
  | [], _, x, hx => by simp at hx
  | [y], hc, x, hx => by
    simp only [List.mem_singleton] at hx; subst hx
    obtain ⟨nod, -, -, -, hn, -⟩ := hc.1; exact ⟨nod, hn⟩
  | y :: z :: l, hc, x, hx => by
    rcases List.mem_cons.mp hx with rfl | hx
    · obtain ⟨nod, -, -, -, hn, -⟩ := hc.1; exact ⟨nod, hn⟩
    · exact SChain.occ (z :: l) hc.2 x hx

/-- After the split, the cursor (with its head pointing at the new node) is again a seek chain
towards the same path. -/
theorem splitShape_noE {a a4 : Arena} {ei nb : arena.node_arena.Index} (h : SplitShape a a4 ei nb)
    (hne : ∀ w s, nodesView a w ≠ some (.EmptyRoot s)) : ∀ w s, nodesView a4 w ≠ some (.EmptyRoot s) := by
  obtain ⟨a1, z1, z2, lf, NB, hA1, -, -, -, -, -, ⟨s0, v0, k0, rfl⟩, -, -, h4⟩ := h
  have hws : ∀ (B : BranchData) s, withState (.Branch B) .Dirty ≠ .EmptyRoot s := by
    intro B s h; simp [withState] at h
  have h1 : ∀ w s, nodesView a1 w ≠ some (.EmptyRoot s) := by
    intro w s
    rcases hA1 with ⟨s, v, k, k', -, hv1⟩ | ⟨k, ch, s, B, k', -, -, -, hv1⟩ | ⟨k, ch, s, B, -, -, hv1⟩
    · rw [hv1]; exact noE_update (fun _ h => by cases h) hne w _
    · rw [hv1]; exact noE_update (hws B) (noE_update (fun _ h => by cases h) hne) w _
    · rw [hv1]; exact noE_update (hws B) (noE_update_none hne) w _
  intro w s
  rcases h4 with ⟨-, hv4⟩ | ⟨k, s1, -, -, -, -, hv4⟩
  · rw [hv4]; exact noE_update (fun _ h => by cases h) (noE_update (fun _ h => by cases h) h1) w s
  · rw [hv4]
    exact noE_update (fun _ h => by cases h) (noE_update (fun _ h => by cases h) (noE_update (fun _ h => by cases h) h1)) w s

/-- Replacing a logical head either changes the root or rewrites one dense child slot.
F is the view after the local edit but before redirecting the incoming edge. -/
def Repoint (a : Arena) (F : Nat → Option Node) (b : Arena)
    (root root' old new : arena.node_arena.Index) : Prop :=
  (old = root ∧ root' = new ∧ nodesView b = F) ∨
  (root' = root ∧ ∃ (j : Nat) (B : BranchData) (d : Nat) (sv : ChildVec),
    nodesView a j = some (.Branch B) ∧ F j = some (.Branch B) ∧
    (childrenOf B)[d]? = some old ∧ old.val < TAG ∧ new.val < TAG ∧
    sv.items.val = (childrenOf B).set d new ∧
    nodesView b = Function.update F j (some (.Branch { B with children := sv })))

theorem Repoint.cache {a b : Arena} {F D} {root root' new : arena.node_arena.Index}
    {e : Entry} {P : List (Fin 16)} {st st' : List Entry}
    (h : Repoint a F b root root' e.index new) (hu : UniqParent a) (hf : ∀ p, ¬ ChildOf a p root.val)
    (hEdit : Edit a e.index.val F D) (hI : CacheInv a st) (hc : SChain a P st)
    (hl : st.getLast? = some e) (hm : { e with index := new } ∈ st')
    (hd : ∃ n, F new.val = some n ∧ isDirtyB n = true) (hb : blindedView b = blindedView a) :
    CacheInv b st' := by
  rcases h with ⟨he, -, hv⟩ | ⟨-, j, B, d, sv, hB, hB', hch, ht, ht', hsv, hv⟩
  · exact hEdit.commit hI hc hl hm (by change DirtyAt b new.val; unfold DirtyAt; rwa [hv]) hb
      (.inr (fun p hp => absurd (he ▸ hp) (hf p))) (fun _ => .inl (by rw [hv]))
  · have hbj : nodesView b j = some (.Branch { B with children := sv }) := by rw [hv, Function.update_self]
    have hco : ChildOf a j e.index.val := .inr ⟨_, _, hB, List.mem_of_getElem? hch, ht, rfl⟩
    have hcn : ChildOf b j new.val := by
      refine .inr ⟨_, new, hbj, List.mem_of_getElem? (i := d) ?_, ht', rfl⟩
      show sv.items.val[d]? = _
      rw [hsv]; exact List.getElem?_set_self (List.getElem?_eq_some_iff.mp hch).1
    have hd' : DirtyAt b new.val := by
      by_cases hn : new.val = j
      · rw [hn] at hd ⊢
        obtain ⟨n, hn, hd⟩ := hd
        rw [hB'] at hn; cases hn; exact ⟨_, hbj, hd⟩
      · unfold DirtyAt; rw [hv, Function.update_of_ne hn]; exact hd
    refine hEdit.commit hI hc hl hm hd' hb (.inr ?_) ?_
    · intro p hp; rw [hu _ _ _ hp hco]; exact .single hcn
    · intro i
      by_cases he : i = j
      · subst i; exact .inr ⟨.single hcn, _, hbj⟩
      · exact .inl (by rw [hv, Function.update_of_ne he])

theorem replace_sinv (a : Arena) (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    (root : arena.node_arena.Index) (base : Nat) (c : Cursor)
    (hinv : SInv a root base c.path.nibbles c.stack.val) (e : Entry) (hl : c.stack.val.getLast? = some e)
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t)
    (a4 : Arena) (nb : arena.node_arena.Index) (hwf4 : Wf a4) (hnbT : nb.val < TAG)
    (hnb4 : nodesView a4 nb.val ≠ none)
    (hchg4 : ∀ w, nodesView a4 w ≠ nodesView a w → Reach a e.index.val w ∨ nodesView a w = none)
    (hne4 : ∀ w s, nodesView a4 w ≠ some (.EmptyRoot s)) :
    spec (arena.cursor.ArenaCursor.replace_head_index c a4 root nb) (fun x =>
      SInv x.2.1 x.2.2 base c.path.nibbles x.1.stack.val ∧ x.1.path = c.path ∧
      x.2.1.nodes.val.length = a4.nodes.val.length ∧ (∀ w s, nodesView x.2.1 w ≠ some (.EmptyRoot s)) ∧
      Repoint a (nodesView a4) x.2.1 root x.2.2 e.index nb ∧ { e with index := nb } ∈ x.1.stack.val ∧
      blindedView x.2.1 = blindedView a4) := by
  obtain ⟨e0, rest, h0, h0i, h0p⟩ := hinv.bottom
  obtain ⟨es, hes⟩ : ∃ es, c.stack.val = es ++ [e] := List.getLast?_eq_some_iff.mp hl
  rcases List.eq_nil_or_concat' es with rfl | ⟨l, p, rfl⟩
  · simp only [List.nil_append] at hes
    rw [hes] at h0; simp only [List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
    have hp : e.path_len.val ≤ c.path.nibbles.length := h0p ▸ hinv.base_le
    obtain ⟨c', hr, hst', hpath'⟩ := replace_head_root c a4 root nb e hes hp
    rw [hr, spec_ok]
    refine ⟨⟨by rw [hst']; trivial, ⟨_, [], hst', rfl, h0p⟩, hinv.base_le, fun y hy => ?_⟩, hpath', rfl, hne4,
      .inl ⟨h0i, rfl, rfl⟩, by simp [hst'], rfl⟩
    rw [hst', List.mem_singleton] at hy; subst hy
    exact Option.ne_none_iff_exists'.mp hnb4
  · have hst : c.stack.val = l ++ [p, e] := by rw [hes]; simp
    have hc := hinv.chain; rw [hst] at hc
    obtain ⟨hlA, hcp⟩ := SChain.split2 l hc
    have h0' := h0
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
    obtain ⟨c', a', nod, j, B, x, sv, hr, hst', hpath', hn4, hj4, hB4, hx4, htb4, hch4, hsv, hwf', hv', hbl', hlen'⟩ :=
      replace_head_parent c a4 hwf4 root nb l p e hst hl4 hnbT
    rw [hr, spec_ok]
    obtain ⟨nodA, jA, BA, xA, hnA, hjA, hBA, hpreA, hxA, htbA, hchA, hltA, hplA⟩ := id hlA
    obtain ⟨nod4, j4, B4, x4, hn4', hj4', hB4', hpre4, hx4', htb4', hch4', hlt4, hpl4⟩ := id hl4
    rw [hn4] at hn4'; cases hn4'
    rw [hj4] at hj4'; cases hj4'
    rw [hB4] at hB4'; cases hB4'
    rw [hx4] at hx4'; cases hx4'
    obtain ⟨nodK, BK, hnK, heK, -, -, -⟩ := hkp nodA jA BA hnA hjA hBA
    rw [hn4] at hnK; cases hnK
    have hjj : j = jA := by rw [erase_branchIdxOf heK, hjA] at hj4; exact (Option.some.inj hj4).symm
    subst hjj
    have hother : ∀ w, w ≠ j.val → nodesView a' w = nodesView a4 w := by
      intro w hw; rw [hv', Function.update_of_ne hw]
    have hrk : rank (maskOf B) x.val < (childrenOf B).length := (List.getElem?_eq_some_iff.mp hch4).1
    have hlink : SLink a' c.path.nibbles p { e with index := nb } := by
      by_cases hpj : p.index.val = j.val
      · have hnodB : nod = .Branch B := by rw [hpj, hB4] at hn4; exact (Option.some.inj hn4).symm
        subst hnodB
        have hpj' : p.index = j := UScalar.eq_of_val_eq hpj
        refine ⟨.Branch { B with children := sv }, j, { B with children := sv }, x, ?_, ?_, ?_, ?_, ?_, ?_, ?_, hnbT, ?_⟩
        · rw [hv', hpj, Function.update_self]
        · simp [branchIdxOf, hpj']
        · rw [hv', Function.update_self]
        · simp [shortKeyOf]
        · simpa [shortKeyOf] using hx4
        · exact htb4
        · show sv.items.val[_]? = _
          rw [hsv]; exact List.getElem?_set_self hrk
        · simpa [shortKeyOf] using hpl4
      · refine ⟨nod, j, { B with children := sv }, x, ?_, hj4, ?_, hpre4, hx4, htb4, ?_, hnbT, hpl4⟩
        · rw [hother _ hpj]; exact hn4
        · rw [hv', Function.update_self]
        · show sv.items.val[_]? = _
          rw [hsv]; exact List.getElem?_set_self hrk
    have hchg' : ∀ z, nodesView a' z ≠ nodesView a z → Reach a p.index.val z ∨ nodesView a z = none := by
      intro z hz
      by_cases hzj : z = j.val
      · subst hzj; left
        rcases branchIdx_step hnA hjA with h | h
        · rw [← h]; exact .refl
        · exact .single h
      · rw [hother z hzj] at hz
        rcases hchg4 z hz with h | h
        · exact Or.inl (hlA.reach.trans h)
        · exact Or.inr h
    have hpre : SChain a' c.path.nibbles (l ++ [p]) := by
      cases l with
      | nil => trivial
      | cons r l' =>
        simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
        rw [← h0i] at ht
        exact SChain.kept _ hcp (keptAlong_of_below (a' := a') hok hU hnd hchg' l' r hcp f t ht)
    have hBA' : nodesView a4 j.val = nodesView a j.val := by
      by_contra hne
      obtain ⟨gj, tj, htj⟩ := branchIdx_denotes htp hnA hjA hBA
      have hje : ChildOf a j.val e.index.val := .inr ⟨_, _, hBA, List.mem_of_getElem? hchA, hltA, rfl⟩
      rcases hchg4 _ hne with hrj | hnone
      · exact no_cycle hok _ htj (Relation.TransGen.head' hje hrj)
      · rw [hBA] at hnone; cases hnone
    have hrpt : Repoint a (nodesView a4) a' root root e.index nb :=
      .inr ⟨rfl, j.val, B, _, sv, by rw [← hBA']; exact hB4, hB4, hch4, hltA, hnbT, hsv, hv'⟩
    have hch' : SChain a' c.path.nibbles c'.stack.val := by rw [hst']; exact SChain.join2 l hpre hlink
    refine ⟨⟨hch', ?_, hinv.base_le, fun y hy => ?_⟩, hpath', hlen',
      (fun w s => by rw [hv']; exact noE_update (fun _ h => by cases h) hne4 w s), hrpt, by simp [hst'], hbl'⟩
    · rw [hst']
      cases l with
      | nil =>
        simp only [List.nil_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
        exact ⟨p, _, rfl, h0i, h0p⟩
      | cons r l' =>
        simp only [List.cons_append, List.cons.injEq] at h0; obtain ⟨rfl, -⟩ := h0
        exact ⟨r, _, rfl, h0i, h0p⟩
    · rw [hst'] at hy hch'
      rcases List.mem_append.mp hy with hy | hy
      · exact SChain.occ (l ++ [p]) (by simpa using hch') y (by simp [hy])
      · simp only [List.mem_cons, List.not_mem_nil, or_false] at hy
        rcases hy with h | h
        · rw [h]; exact SChain.occ (l ++ [p]) (by simpa using hch') p (by simp)
        · rw [h, hv']
          by_cases hnj : nb.val = j.val
          · rw [hnj, Function.update_self]; exact ⟨_, rfl⟩
          · rw [Function.update_of_ne hnj]; exact Option.ne_none_iff_exists'.mp hnb4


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
    (hneA : ∀ w s, nodesView a w ≠ some (.EmptyRoot s))
    {f : Nat} {t : ATrie} (ht : subtreeAt f a root = some t) (value : Slice U8) (hv : value.val ≠ []) :
    arena.ArenaParallelSparseTrie.upsert_leaf a c root fp value .Diverged ⦃ r =>
      (Wf r.2.1 ∧ ∃ g t', subtreeAt g r.2.1 r.2.2.2 = some t' ∧
        Upd t t' (fp.nibbles.drop base) (model.toBytes value.val) ∧ (Canonical t → Canonical t')) ∧
      SeekOK r.2.1 ∧ UniqParent r.2.1 ∧ ChildNodup r.2.1 ∧ (∀ p, ¬ ChildOf r.2.1 p r.2.2.2.val) ∧
      SInv r.2.1 r.2.2.2 base fp.nibbles r.2.2.1.stack.val ∧ r.2.2.1.path = fp ∧
      r.2.1.nodes.val.length ≤ a.nodes.val.length + 3 ∧ (∀ w s, nodesView r.2.1 w ≠ some (.EmptyRoot s)) ∧
      (CacheInv a c.stack.val → value.val.length < 2 ^ 30 → CacheInv r.2.1 r.2.2.1.stack.val) ⦄ := by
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
      SeekOK x.2.1 ∧ UniqParent x.2.1 ∧ ChildNodup x.2.1 ∧ (∀ p, ¬ ChildOf x.2.1 p x.2.2.2.val) ∧
      SInv x.2.1 x.2.2.2 base c.path.nibbles x.2.2.1.stack.val ∧ x.2.2.1.path = c.path ∧
      x.2.1.nodes.val.length ≤ a.nodes.val.length + 3 ∧ (∀ w s, nodesView x.2.1 w ≠ some (.EmptyRoot s)) ∧
      (CacheInv a c.stack.val → value.val.length < 2 ^ 30 → CacheInv x.2.1 x.2.2.1.stack.val))
    (split_spec a hwf hok c root e hl _ value nod hn k hkind hd1 hd2 hcap hsubE hv _ ?_) ?_
  · intro a4 nb tn flag hwf4 hsh hEdit4 hbl4 hnbT hchg4 hsub hu hcan hlen4
    obtain ⟨g4, hg4⟩ := hsub a4 (fun s r h => by rw [hbl4]; exact h) (fun w _ => rfl)
    refine spec_mono (spec_and (spec_and
      (replace_lift a hok hU hnd root base c hinv e hl hnoE ht hsubE a4 nb tn hwf4 hbl4 hnbT hchg4 hsub hu hcan)
      (replace_inv a hok hU hnd root base c hinv e hl hroot ht hcap a4 nb hwf4 hsh hnbT hchg4))
      (replace_sinv a hok hU hnd root base c hinv e hl ht a4 nb hwf4 hnbT (subtreeAt_ne_none hg4) hchg4
        (splitShape_noE hsh hneA))) ?_
    rintro x ⟨⟨h1, h2, h3, h4, h5⟩, h6, h7, h8, h9, hrpt, hm, hb⟩
    refine ⟨h1, h2, h3, h4, h5, h6, h7, by simp only at h8 ⊢; omega, h9, ?_⟩
    intro hI hlen
    obtain ⟨hd, D, hEdit⟩ := hEdit4 hU hI.1 hlen
    exact hrpt.cache hU hroot hEdit hI hinv.chain hl hm hd (hb.trans hbl4)
  · rintro ⟨flag, a1, c1, r1⟩ hpost
    simp only [arena.cursor.ArenaCursor.depth, bind_ok]
    show spec (Std.bind (ite _ _ _) _) _
    split <;> simp only [bind_ok, spec_ok] <;> exact hpost

end reth_trie_sparse.spec
