import RethTrieSparse.Spec.UpdSeek

/-! # Leaf updates on the arena: lifting an update up the stack

node_lift: when a child under a branch (or an extension's branch) denotes an updated trie and
every other child still denotes what it did, the node denotes the update of its trie at the key
extended by its short key and the child's nibble. -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie Change Upd Canonical)

theorem slotsTree_of_get {f : Nat} {a : Arena} {B : BranchData} :
    ∀ {k n : Nat} {ts : List ATrie}, ts.length = k → (∀ i, i < k → slotTree f a B (n + i) = ts[i]?) →
      slotsTree f a B k n = some ts
  | 0, n, ts, hl, _ => by simp at hl; subst hl; simp [slotsTree]
  | k + 1, n, ts, hl, h => by
    cases ts with
    | nil => simp at hl
    | cons t ts =>
      simp only [List.length_cons, Nat.add_right_cancel_iff] at hl
      have h0 := h 0 (by omega)
      simp only [Nat.add_zero, List.getElem?_cons_zero] at h0
      have ih := slotsTree_of_get (f := f) (a := a) (B := B) (n := n + 1) hl (fun i hi => by
        have := h (i + 1) (by omega)
        rw [show n + (i + 1) = n + 1 + i by omega] at this; simpa using this)
      simp [slotsTree, h0, ih]

theorem slots_set {a a' : Arena} (hb : BlindedLe a a') {f f' : Nat} {B B' : BranchData}
    (hch : childrenOf B' = childrenOf B) (hm : maskOf B' = maskOf B) {ts : List ATrie}
    (hts : slotsTree f a B 16 0 = some ts) {x : Fin 16} (hx : (maskOf B).testBit x.val = true)
    {c : arena.node_arena.BranchChild} (hc : (childrenOf B)[rank (maskOf B) x.val]? = some c) (hcT : c.val < TAG)
    {tc' : ATrie} (htc' : subtreeAt f' a' c = some tc')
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
    rw [hm, if_pos hx, hch, hc]
    simp only
    rw [if_neg (show ¬ TAG ≤ c.val by omega)]
    exact subtreeAt_mono (Nat.le_max_right _ _) htc'
  · rw [List.getElem?_set_ne (Ne.symm hix)]
    have hg := hget i hi
    simp only [Nat.zero_add] at hg
    rw [← hg]
    unfold slotTree
    rw [hm, hch]
    by_cases hbit : (maskOf B).testBit i = true
    · simp only [hbit, ite_true]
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

theorem slot_child {f : Nat} {a : Arena} {B : BranchData} {ts : List ATrie} (hts : slotsTree f a B 16 0 = some ts)
    {x : Fin 16} (hx : (maskOf B).testBit x.val = true) {c : arena.node_arena.BranchChild}
    (hc : (childrenOf B)[rank (maskOf B) x.val]? = some c) (hcT : c.val < TAG) {tc : ATrie}
    (htc : subtreeAt f a c = some tc) : ts[x.val]? = some tc := by
  obtain ⟨-, hget⟩ := slotsTree_get hts
  have := hget x.val x.isLt
  simp only [Nat.zero_add] at this
  rw [← this]; unfold slotTree
  rw [if_pos hx, hc]; simp only; rw [if_neg (show ¬ TAG ≤ c.val by omega)]; exact htc

theorem node_lift {a a' : Arena} (hb : BlindedLe a a') {i j : arena.node_arena.Index} {nod nod' : Node}
    {B B' : BranchData} (hn : nodesView a i.val = some nod) (hn' : nodesView a' i.val = some nod')
    (he : erase nod' = erase nod) (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B))
    (hB' : nodesView a' j.val = some (.Branch B')) (hch : childrenOf B' = childrenOf B) (hm : maskOf B' = maskOf B)
    {f : Nat} {t : ATrie} (ht : subtreeAt (f + 1) a i = some t)
    {x : Fin 16} (hx : (maskOf B).testBit x.val = true) {c : arena.node_arena.BranchChild}
    (hc : (childrenOf B)[rank (maskOf B) x.val]? = some c) (hcT : c.val < TAG)
    {tc tc' : ATrie} (htc : subtreeAt f a c = some tc) {f' : Nat} (htc' : subtreeAt f' a' c = some tc')
    {k : List (Fin 16)} {v : ByteArray → Prop} (hu : Change tc tc' k v)
    (hsib : ∀ y : Nat, y < 16 → y ≠ x.val → (maskOf B).testBit y = true → ∀ c2,
      (childrenOf B)[rank (maskOf B) y]? = some c2 → c2.val < TAG → AgreeFrom a a' c2.val) :
    ∃ g t', subtreeAt g a' i = some t' ∧ Change t t' (shortKeyOf nod ++ x :: k) v ∧
      (Canonical t → Canonical tc' → Canonical t') := by
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k0, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
    rw [hn] at hB; cases hB
    unfold subtreeAt at ht; rw [hn] at ht
    simp only [branchTree, Option.map_eq_some_iff] at ht
    obtain ⟨ts, hts, rfl⟩ := ht
    have hl := (slotsTree_get hts).1
    have hs := slots_set hb hch hm hts hx hc hcT htc' hsib
    have hx' := slot_child hts hx hc hcT htc
    refine ⟨max f f' + 1, .branch (ts.set x.val tc'), ?_, ?_, ?_⟩
    · unfold subtreeAt; rw [hB']; simp [branchTree, hs]
    · simpa [shortKeyOf] using abstract.upd_branch hl hx' hu
    · intro h1 h2; exact abstract.canonical_set h1 _ h2
  · cases ch with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j0 =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      cases nod' with
      | Extension k1 ch1 s1 =>
        simp only [erase, arena.nodes.ArenaSparseNode.Extension.injEq, and_true] at he
        obtain ⟨hk1, hc1⟩ := he
        subst hc1
        rw [hk1] at hn'
        unfold subtreeAt at ht; rw [hn] at ht; simp only [hB] at ht
        simp only [branchTree, Option.map_map, Option.map_eq_some_iff] at ht
        obtain ⟨ts, hts, rfl⟩ := ht
        have hl := (slotsTree_get hts).1
        have hs := slots_set hb hch hm hts hx hc hcT htc' hsib
        have hx' := slot_child hts hx hc hcT htc
        refine ⟨max f f' + 1, .ext k0.nibbles (.branch (ts.set x.val tc')), ?_, ?_, ?_⟩
        · unfold subtreeAt; rw [hn']; simp [hB', branchTree, hs]
        · simpa [shortKeyOf] using abstract.upd_ext (abstract.upd_branch hl hx' hu) k0.nibbles
        · intro h1 h2
          cases h1 with
          | ext hk hbr hcb => exact abstract.canonical_ext_set (.ext hk hbr hcb) (abstract.canonical_set hcb _ h2) rfl
      | _ => simp [erase] at he

/-! ## No cycles below a denoted node -/

def extBit (a : Arena) (y : Nat) : Nat := if (nodesView a y matches some (.Extension ..)) then 1 else 0

theorem child_pot {a : Arena} (hok : SeekOK a) {p c : Nat} (hpc : ChildOf a p c) {f : Nat} {pi : arena.node_arena.Index}
    (hpi : pi.val = p) {t : ATrie} (ht : subtreeAt f a pi = some t) :
    ∃ (f' : Nat) (ci : arena.node_arena.Index) (t' : ATrie), ci.val = c ∧ subtreeAt f' a ci = some t' ∧
      2 * f' + extBit a c < 2 * f + extBit a p := by
  subst hpi
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  rcases hpc with ⟨k, j, s, hn, rfl⟩ | ⟨b, j, hn, hj, hjT, rfl⟩
  · unfold subtreeAt at ht; rw [hn] at ht; simp only at ht
    cases hjn : nodesView a j.val with
    | none => rw [hjn] at ht; simp at ht
    | some m =>
      rw [hjn] at ht
      cases m with
      | Branch B =>
        simp only [Option.map_eq_some_iff] at ht
        obtain ⟨tb, htb, -⟩ := ht
        refine ⟨F + 1, j, tb, rfl, by unfold subtreeAt; rw [hjn]; exact htb, ?_⟩
        simp [extBit, hn, hjn]
      | _ => simp at ht
  · unfold subtreeAt at ht; rw [hn] at ht
    simp only [branchTree, Option.map_eq_some_iff] at ht
    obtain ⟨ts, hts, -⟩ := ht
    obtain ⟨d, hd⟩ := List.getElem?_of_mem hj
    have hcl := ((hok _ _ hn).2.2.2 b rfl).1
    have hdl : d < (setBits (maskOf b)).length := by
      rw [setBits_length, ← hcl]; exact (List.getElem?_eq_some_iff.mp hd).1
    obtain ⟨tc, htc, -⟩ := denotes_child hts hdl hd hjT
    refine ⟨F, j, tc, rfl, htc, ?_⟩
    have h1 : extBit a j.val ≤ 1 := by unfold extBit; split <;> simp
    have h2 : extBit a pi.val = 0 := by simp [extBit, hn]
    omega

theorem transGen_pot {a : Arena} (hok : SeekOK a) {p y : Nat} (h : Relation.TransGen (ChildOf a) p y) :
    ∀ {f : Nat} {pi : arena.node_arena.Index} {t : ATrie}, pi.val = p → subtreeAt f a pi = some t →
      ∃ (f' : Nat) (yi : arena.node_arena.Index) (t' : ATrie), yi.val = y ∧ subtreeAt f' a yi = some t' ∧
        2 * f' + extBit a y < 2 * f + extBit a p := by
  induction h with
  | single hc => intro f pi t hpi ht; exact child_pot hok hc hpi ht
  | tail _ hc ih =>
    intro f pi t hpi ht
    obtain ⟨f1, yi1, t1, hy1, ht1, hlt1⟩ := ih hpi ht
    obtain ⟨f2, yi2, t2, hy2, ht2, hlt2⟩ := child_pot hok hc hy1 ht1
    exact ⟨f2, yi2, t2, hy2, ht2, by omega⟩

theorem no_cycle {a : Arena} (hok : SeekOK a) : ∀ (f : Nat) {pi : arena.node_arena.Index} {t : ATrie},
    subtreeAt f a pi = some t → ¬ Relation.TransGen (ChildOf a) pi.val pi.val := by
  intro f
  induction f using Nat.strong_induction_on with
  | _ f ih =>
    intro pi t ht hc
    obtain ⟨f', yi, t', hy, ht', hlt⟩ := transGen_pot hok hc rfl ht
    have : yi = pi := UScalar.eq_of_val_eq hy
    subst this
    exact ih f' (by omega) ht' hc

/-! ## Lifting along the stack -/

theorem drop_split {P : List (Fin 16)} {pl : Nat} {sk : List (Fin 16)} {x : Fin 16}
    (hpre : (P.drop pl).take sk.length = sk) (hx : P[pl + sk.length]? = some x) :
    P.drop pl = sk ++ x :: P.drop (pl + sk.length + 1) := by
  have h1 : P.drop pl = (P.drop pl).take sk.length ++ (P.drop pl).drop sk.length := (List.take_append_drop _ _).symm
  rw [hpre] at h1
  rw [h1, List.drop_drop]
  congr 1
  have hlt : pl + sk.length < P.length := (List.getElem?_eq_some_iff.mp hx).1
  rw [List.drop_eq_getElem_cons hlt]
  rw [List.getElem?_eq_getElem hlt] at hx; cases hx
  rfl

/-- Every sibling of the next entry, under entry x's branch, still denotes what it did. -/
def SibAgree (a a' : Arena) (P : List (Fin 16)) (x y : Entry) : Prop :=
  ∀ (nod : Node) (j : arena.node_arena.Index) (B : BranchData), nodesView a x.index.val = some nod →
    branchIdxOf nod x.index = some j → nodesView a j.val = some (.Branch B) →
    ∀ z : Nat, z < 16 → (maskOf B).testBit z = true → ∀ c2, (childrenOf B)[rank (maskOf B) z]? = some c2 →
      c2.val < TAG → c2 ≠ y.index → AgreeFrom a a' c2.val

/-- Entry x keeps its shape, and so does its branch. -/
def ShapeKept (a a' : Arena) (x : Entry) : Prop :=
  ∀ (nod : Node) (j : arena.node_arena.Index) (B : BranchData), nodesView a x.index.val = some nod →
    branchIdxOf nod x.index = some j → nodesView a j.val = some (.Branch B) →
    ∃ nod' B', nodesView a' x.index.val = some nod' ∧ erase nod' = erase nod ∧
      nodesView a' j.val = some (.Branch B') ∧ childrenOf B' = childrenOf B ∧ maskOf B' = maskOf B

/-- Consecutive entries keep their shapes and the siblings on the way. -/
def KeptAlong (a a' : Arena) (P : List (Fin 16)) : List Entry → Prop
  | x :: y :: rest => ShapeKept a a' x ∧ SibAgree a a' P x y ∧ KeptAlong a a' P (y :: rest)
  | _ => True

def ChildNodup (a : Arena) : Prop :=
  ∀ (i : Nat) (B : BranchData), nodesView a i = some (.Branch B) → ∀ (d1 d2 : Nat) (c : arena.node_arena.BranchChild),
    (childrenOf B)[d1]? = some c → (childrenOf B)[d2]? = some c → c.val < TAG → d1 = d2

theorem canonical_slots {a : Arena} {F : Nat} {i j : arena.node_arena.Index} {nod : Node} {B : BranchData}
    {ts : List ATrie} {tr : ATrie} (ht : subtreeAt (F + 1) a i = some tr) (hn : nodesView a i.val = some nod)
    (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B))
    (hts : slotsTree F a B 16 0 = some ts) (hc : Canonical tr) : ∀ c ∈ ts, c ≠ .empty → Canonical c := by
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k0, ch, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
    rw [hn] at hB; cases hB
    unfold subtreeAt at ht; rw [hn] at ht
    simp only [branchTree, hts, Option.map_some, Option.some.injEq] at ht
    subst ht; cases hc with
    | branch _ _ hall => exact hall
  · cases ch with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j0 =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      unfold subtreeAt at ht; rw [hn] at ht; simp only [hB, branchTree, hts, Option.map_some,
        Option.some.injEq] at ht
      subst ht; cases hc with
      | ext _ _ hcb => cases hcb with
        | branch _ _ hall => exact hall

theorem lift_step {a a' : Arena} (hb : BlindedLe a a') (hok : SeekOK a) (hnd : ChildNodup a)
    {P : List (Fin 16)} {v : ByteArray → Prop} {r y : Entry} (hl : SLink a P r y) (hkept : ShapeKept a a' r)
    (hsib : SibAgree a a' P r y) (hne : ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st))
    (hy : ∀ fy ty, subtreeAt fy a y.index = some ty → ∃ g ty', subtreeAt g a' y.index = some ty' ∧
      Change ty ty' (P.drop y.path_len.val) v ∧ (Canonical ty → Canonical ty')) :
    ∀ f tr, subtreeAt f a r.index = some tr → ∃ g tr', subtreeAt g a' r.index = some tr' ∧
      Change tr tr' (P.drop r.path_len.val) v ∧ (Canonical tr → Canonical tr') := by
  intro f tr ht
  obtain ⟨nod, j, B, x, hn, hj, hB, hpre, hx, htb, hch, hlt, hpl⟩ := hl
  obtain ⟨nod', B', hn', he, hB', hchB, hmB⟩ := hkept nod j B hn hj hB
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
  obtain ⟨g', tr', h1, h2, h3⟩ := node_lift hb hn hn' he hj hB hB' hchB hmB ht htb hch hlt hty hty' hu hsib'
  refine ⟨g', tr', h1, ?_, fun hc => h3 hc (hcan ?_)⟩
  · rw [drop_split hpre hx, ← hpl]; exact h2
  · obtain ⟨m, hm⟩ := ((hok _ _ hB).2.2.2 B rfl).2 _ (List.mem_of_getElem? hch) hlt
    have hs := (hok _ _ hm).2.1
    exact canonical_slots ht hn hj hB hts hc _ (List.getElem_mem _)
      (subtreeAt_ne_empty hm (fun st h => hne st (h ▸ hm)) hs hty)

theorem lift_chain {a a' : Arena} (hb : BlindedLe a a') (hok : SeekOK a) (hnd : ChildNodup a)
    {P : List (Fin 16)} {v : ByteArray → Prop} {e : Entry}
    (hhead : ∀ fe te, subtreeAt fe a e.index = some te → ∃ g te', subtreeAt g a' e.index = some te' ∧
      Change te te' (P.drop e.path_len.val) v ∧ (Canonical te → Canonical te')) :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [e]) → KeptAlong a a' P (r :: l ++ [e]) →
      (∀ y ∈ l ++ [e], ∀ st, nodesView a y.index.val ≠ some (.EmptyRoot st)) →
      ∀ f tr, subtreeAt f a r.index = some tr → ∃ g tr', subtreeAt g a' r.index = some tr' ∧
        Change tr tr' (P.drop r.path_len.val) v ∧ (Canonical tr → Canonical tr')
  | [], _, hc, hk, hne => lift_step hb hok hnd hc.1 hk.1 hk.2.1 (hne e (by simp)) hhead
  | y :: l, _, hc, hk, hne => lift_step hb hok hnd hc.1 hk.1 hk.2.1 (hne y (by simp))
      (lift_chain hb hok hnd hhead l y hc.2 hk.2.2 (fun z hz => hne z (List.mem_cons_of_mem _ hz)))

/-! ## Siblings have disjoint subtrees -/

/-- Every node has at most one parent. -/
def UniqParent (a : Arena) : Prop := ∀ p q y, ChildOf a p y → ChildOf a q y → p = q

theorem disjoint_siblings {a : Arena} (hU : UniqParent a) {j c1 c2 : Nat} (h1 : ChildOf a j c1)
    (h2 : ChildOf a j c2) (hne : c1 ≠ c2) (hacyc : ¬ Relation.TransGen (ChildOf a) j j) :
    ∀ y, Reach a c2 y → Reach a c1 y → False := by
  intro y hy
  induction hy with
  | refl =>
    intro h
    rcases Relation.ReflTransGen.cases_tail h with heq | ⟨q, hq, hqc⟩
    · exact hne heq.symm
    · have := hU _ _ _ hqc h2; subst this
      exact hacyc (Relation.TransGen.head' h1 hq)
  | tail hcb hby ih =>
    intro h
    rcases Relation.ReflTransGen.cases_tail h with heq | ⟨q, hq, hqc⟩
    · subst heq
      have := hU _ _ _ hby h1; subst this
      exact hacyc (Relation.TransGen.head' h2 hcb)
    · have := hU _ _ _ hqc hby; subst this
      exact ih hq

theorem SLink.childOf {a : Arena} {P : List (Fin 16)} {x y : Entry} (h : SLink a P x y) :
    ∃ (nod : Node) (j : arena.node_arena.Index) (B : BranchData), nodesView a x.index.val = some nod ∧
      branchIdxOf nod x.index = some j ∧ nodesView a j.val = some (.Branch B) ∧ ChildOf a j.val y.index.val ∧
      Reach a x.index.val j.val := by
  obtain ⟨nod, j, B, xn, hn, hj, hB, -, -, -, hch, hlt, -⟩ := h
  refine ⟨nod, j, B, hn, hj, hB, Or.inr ⟨B, y.index, hB, List.mem_of_getElem? hch, hlt, rfl⟩, ?_⟩
  rcases branchIdxOf_kind hj with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩
  · simp only [branchIdxOf, Option.some.injEq] at hj; subst hj; exact .refl
  · cases c with
    | Blinded r => simp [branchIdxOf] at hj
    | Revealed j0 =>
      simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
      exact .single (Or.inl ⟨k, j0, s, hn, rfl⟩)

theorem SLink.reach {a : Arena} {P : List (Fin 16)} {x y : Entry} (h : SLink a P x y) :
    Reach a x.index.val y.index.val := by
  obtain ⟨nod, j, B, hn, hj, hB, hc, hr⟩ := h.childOf
  exact Relation.ReflTransGen.tail hr hc

theorem SChain.reach_last {a : Arena} {P : List (Fin 16)} {e : Entry} :
    ∀ (l : List Entry) (r : Entry), SChain a P (r :: l ++ [e]) → Reach a r.index.val e.index.val
  | [], _, hc => hc.1.reach
  | y :: l, _, hc => hc.1.reach.trans (SChain.reach_last l y hc.2)

theorem branchIdx_denotes {a : Arena} {i j : arena.node_arena.Index} {nod : Node} {B : BranchData} {f : Nat}
    {t : ATrie} (ht : subtreeAt f a i = some t) (hn : nodesView a i.val = some nod)
    (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B)) :
    ∃ g tj, subtreeAt g a j = some tj := by
  obtain ⟨F, rfl⟩ := subtreeAt_pos ht
  obtain ⟨B0, ts, hB0, hts, -⟩ := denotes_branchlike ht hn hj
  rw [hB] at hB0; cases hB0
  exact ⟨F + 1, .branch ts, by unfold subtreeAt; rw [hB]; simp [branchTree, hts]⟩

/-- When every changed node lies below y, the siblings of y keep their subtrees. -/
theorem sibAgree_of {a a' : Arena} (hok : SeekOK a) (hU : UniqParent a) (hnd : ChildNodup a)
    {P : List (Fin 16)} {x y : Entry} (hl : SLink a P x y) {f : Nat} {t : ATrie}
    (ht : subtreeAt f a x.index = some t)
    (hchg : ∀ z, nodesView a' z ≠ nodesView a z → Reach a y.index.val z) : SibAgree a a' P x y := by
  intro nod j B hn hj hB z hz hzb c2 hc2 hc2T hne w hw
  by_contra hw'
  obtain ⟨nod0, j0, B0, hn0, hj0, hB0, hcy, -⟩ := hl.childOf
  rw [hn] at hn0; cases hn0; rw [hj] at hj0; cases hj0; rw [hB] at hB0; cases hB0
  obtain ⟨g, tj, htj⟩ := branchIdx_denotes ht hn hj hB
  have hc2c : ChildOf a j.val c2.val := Or.inr ⟨B, c2, hB, List.mem_of_getElem? hc2, hc2T, rfl⟩
  exact disjoint_siblings hU hcy hc2c (fun h => hne (UScalar.eq_of_val_eq h).symm) (no_cycle hok g htj) w hw
    (hchg w hw')

end reth_trie_sparse.spec
