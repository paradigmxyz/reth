import RethTrieSparse.Spec.WalkChildren

/-! # The hashing walk, part 5: facts for one step of the walk -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

/-! ## What the walk needs of the nodes -/

/-- What the walk needs of a node: leaf values fit the RLP length bound, extension keys are
non-empty, a subtrie's root is cached and ready, no subtrie is taken out, and a branch has one
child per set bit, none of them an empty root. -/
def NodeOK (a : Arena) (n : Node) : Prop :=
  (∀ s v k, n = .Leaf s v k → v.val.length < 2 ^ 30) ∧
  (∀ k c s, n = .Extension k c s → k.nibbles ≠ []) ∧
  (∀ s, n = .Subtrie s → ∃ rn r ep, nodesView s.arena s.root.val = some rn ∧ (∀ s', rn ≠ .Subtrie s') ∧
      (∀ st, rn ≠ .EmptyRoot st) ∧ stateOf rn = some (.Cached r ep) ∧ CacheOK s.arena ∧
      ChildReady s.arena s.root) ∧
  n ≠ .TakenSubtrie ∧
  (∀ B, n = .Branch B → (childrenOf B).length = popcount16 (maskOf B) ∧
      ∀ c ∈ childrenOf B, c.val < TAG → ∀ m, nodesView a c.val = some m → ∀ st, m ≠ .EmptyRoot st)

def NodesOK (a : Arena) : Prop := ∀ i n, nodesView a i = some n → NodeOK a n

theorem NodesOK.sameShape {a a' : Arena} (h : NodesOK a) (hs : SameShape a a') : NodesOK a' := by
  intro i n' hn'
  obtain ⟨n, hn, he⟩ := hs.nodesView_some hn'
  obtain ⟨h1, h2, h3, h4, h5⟩ := h i n hn
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · rintro s v k rfl
    cases n with
    | Leaf s0 v0 k0 => simp only [erase, arena.nodes.ArenaSparseNode.Leaf.injEq, true_and] at he; obtain ⟨rfl, rfl⟩ := he; exact h1 _ _ _ rfl
    | _ => simp [erase] at he
  · rintro k c s rfl
    cases n with
    | Extension k0 c0 s0 => simp only [erase, arena.nodes.ArenaSparseNode.Extension.injEq, and_true] at he; obtain ⟨rfl, rfl⟩ := he; exact h2 _ _ _ rfl
    | _ => simp [erase] at he
  · rintro s rfl
    cases n with
    | Subtrie s0 => simp only [erase, arena.nodes.ArenaSparseNode.Subtrie.injEq] at he; subst he; exact h3 _ rfl
    | _ => simp [erase] at he
  · rintro rfl
    cases n with
    | TakenSubtrie => exact h4 rfl
    | _ => simp [erase] at he
  · rintro B' rfl
    cases n with
    | Branch B =>
      obtain ⟨hc, hm⟩ := erase_branch he
      obtain ⟨hl, hch⟩ := h5 B rfl
      refine ⟨by simp only [childrenOf, maskOf, hc, hm] at hl ⊢; exact hl, fun c hcm hct m hm' st hst => ?_⟩
      rw [childrenOf, hc] at hcm
      obtain ⟨m0, hm0, he0⟩ := hs.nodesView_some hm'
      subst hst
      cases m0 with
      | EmptyRoot st0 => exact hch c hcm hct _ hm0 st0 rfl
      | _ => simp [erase] at he0
    | _ => simp [erase] at he

/-! ## Counting the nodes left to visit -/

/-- How many nodes still need a visit. -/
def descCount (a : Arena) : Nat :=
  ((List.range a.nodes.val.length).filter (fun i => (nodesView a i).any descendable)).length

theorem descCount_lt {a a' : Arena} (hl : a'.nodes.val.length = a.nodes.val.length)
    (hmono : ∀ i, (nodesView a' i).any descendable = true → (nodesView a i).any descendable = true)
    (i0 : Nat) (h0 : (nodesView a i0).any descendable = true) (h0' : (nodesView a' i0).any descendable = false) :
    descCount a' < descCount a := by
  unfold descCount
  rw [hl]
  have hsub : List.Sublist ((List.range a.nodes.val.length).filter (fun i => (nodesView a' i).any descendable))
      ((List.range a.nodes.val.length).filter (fun i => (nodesView a i).any descendable)) :=
    List.monotone_filter_right _ (fun i h => hmono i h)
  have hi0 : i0 < a.nodes.val.length := by
    cases hv : nodesView a i0 with
    | none => rw [hv] at h0; simp at h0
    | some n => exact (List.getElem?_eq_some_iff.mp (nodesView_some.mp hv).1).1
  refine lt_of_le_of_ne hsub.length_le fun heq => ?_
  have := hsub.eq_of_length heq
  have hm : i0 ∈ (List.range a.nodes.val.length).filter (fun i => (nodesView a i).any descendable) := by
    simp [hi0, h0]
  rw [← this] at hm
  simp [h0'] at hm

/-! ## Heights along the stack -/

theorem subtreeAt_unique {f f' : Nat} {a : Arena} {i : arena.node_arena.Index} {t t' : ATrie}
    (h : subtreeAt f a i = some t) (h' : subtreeAt f' a i = some t') : t = t' := by
  have h1 := subtreeAt_mono (Nat.le_max_left f f') h
  have h2 := subtreeAt_mono (Nat.le_max_right f f') h'
  rw [h1] at h2; exact Option.some.inj h2

/-- Node `i` denotes a trie of height `h`. -/
def HeightAt (a : Arena) (i : arena.node_arena.Index) (h : Nat) : Prop :=
  ∃ f t, subtreeAt f a i = some t ∧ height t = h

theorem HeightAt.unique {a : Arena} {i : arena.node_arena.Index} {h h' : Nat}
    (h1 : HeightAt a i h) (h2 : HeightAt a i h') : h = h' := by
  obtain ⟨f, t, ht, rfl⟩ := h1
  obtain ⟨f', t', ht', rfl⟩ := h2
  rw [subtreeAt_unique ht ht']

theorem link_height {a : Arena} (hok : NodesOK a) {x y : Entry} (hl : Link a x y)
    (hx : Entered a x) (hy : Entered a y) :
    ∃ hx' hy', HeightAt a x.index hx' ∧ HeightAt a y.index hy' ∧ hy' < hx' := by
  obtain ⟨nod, j, B, hn, -, hj, hB, -, hc, hcb, -, -⟩ := hl
  obtain ⟨f, t, nod', ht, -, -, -⟩ := hx
  obtain ⟨fy, ty, -, hty, -, -, -⟩ := hy
  obtain ⟨B', ts, hB', hts, hh⟩ := denotes_branchlike ht hn hj
  rw [hB] at hB'; cases hB'
  have hlen : x.next_dense_idx.val - 1 < (setBits (maskOf B)).length := by
    have h1 := ((hok _ _ hB).2.2.2.2 B rfl).1
    have h2 := (List.getElem?_eq_some_iff.mp hc).1
    rw [setBits_length]; omega
  obtain ⟨tc, htc, hle⟩ := denotes_child hts hlen hc hcb
  have := subtreeAt_unique htc hty
  subst this
  exact ⟨height t, height tc, ⟨_, _, ht, rfl⟩, ⟨_, _, hty, rfl⟩, by omega⟩

theorem chain_height {a : Arena} (hok : NodesOK a) :
    ∀ {es : List Entry} {e : Entry}, Chain a (es ++ [e]) → (∀ x ∈ es ++ [e], Entered a x) →
      ∀ x ∈ es, ∃ hx he, HeightAt a x.index hx ∧ HeightAt a e.index he ∧ he < hx
  | [], _, _, _, x, hx => by simp at hx
  | [y], e, hc, hent, x, hx => by
    simp at hx; subst hx
    exact link_height hok hc.1 (hent _ (by simp)) (hent _ (by simp))
  | y :: z :: rest, e, hc, hent, x, hx => by
    have ih := chain_height (es := z :: rest) hok hc.2 (fun w hw => hent w (by simp at hw ⊢; tauto))
    rcases List.mem_cons.mp hx with rfl | hx
    · obtain ⟨hy, hz, h1, h2, h3⟩ := link_height hok hc.1 (hent _ (by simp)) (hent _ (by simp))
      obtain ⟨hz', he, h4, h5, h6⟩ := ih z (by simp)
      have := h2.unique h4
      exact ⟨hy, he, h1, h5, by omega⟩
    · exact ih x hx

theorem chain_ne {a : Arena} (hok : NodesOK a) {es : List Entry} {e : Entry} (hc : Chain a (es ++ [e]))
    (hent : ∀ x ∈ es ++ [e], Entered a x) (x : Entry) (hx : x ∈ es) {i : arena.node_arena.Index} {hi : Nat}
    (hhi : HeightAt a i hi) (hle : ∀ he, HeightAt a e.index he → hi ≤ he) : x.index ≠ i := by
  obtain ⟨h1, he, hh1, hhe, hlt⟩ := chain_height hok hc hent x hx
  intro heq
  rw [heq] at hh1
  have := hh1.unique hhi
  have := hle he hhe
  omega

/-- The branch below a branch or extension is no higher than the node. -/
theorem branch_height_le {a : Arena} {f : Nat} {i j : arena.node_arena.Index} {t : ATrie} {nod : Node}
    (ht : subtreeAt (f + 1) a i = some t) (hn : nodesView a i.val = some nod) (hj : branchIdxOf nod i = some j) :
    ∃ hj', HeightAt a j hj' ∧ hj' ≤ height t := by
  obtain ⟨B, ts, hB, hts, hh⟩ := denotes_branchlike ht hn hj
  refine ⟨height (.branch ts), ⟨f + 1, _, ?_, rfl⟩, by simp [height] at hh ⊢; omega⟩
  unfold subtreeAt; rw [hB]; simp [branchTree, hts]

/-! ## Keeping the stack invariant when node states change -/

theorem Link.update {a a' : Arena} {x y : Entry} (hl : Link a x y) (hs : SameShape a a')
    (hfx : nodesView a' x.index.val = nodesView a x.index.val)
    (hmono : ∀ i n', nodesView a' i = some n' → descendable n' = true → nodesView a i = some n') :
    Link a' x y := by
  obtain ⟨nod, j, B, hn, hd, hj, hB, h1, hc, hcb, hdone, hpl⟩ := hl
  obtain ⟨n', hn', he⟩ := hs.symm.nodesView_some hB
  cases n' with
  | Branch B' =>
    obtain ⟨hcB, hmB⟩ := erase_branch he.symm
    have hch : childrenOf B' = childrenOf B := by simp [childrenOf, hcB]
    have hmk : maskOf B' = maskOf B := by simp [maskOf, hmB]
    refine ⟨nod, j, B', by rw [hfx]; exact hn, hd, hj, hn', h1, by rw [hch]; exact hc, hcb, ?_, hpl⟩
    intro d' hd' hDA
    apply hdone d' hd'
    obtain ⟨hlt, c, n, hc', hct, hnv, hdesc⟩ := hDA
    rw [hmk] at hlt; rw [hch] at hc'
    exact ⟨hlt, c, n, hc', hct, hmono _ _ hnv hdesc, hdesc⟩
  | _ => simp [erase] at he

theorem chain_update {a a' : Arena} (hs : SameShape a a')
    (hmono : ∀ i n', nodesView a' i = some n' → descendable n' = true → nodesView a i = some n') :
    ∀ {l : List Entry} {e : Entry}, Chain a (l ++ [e]) →
      (∀ x ∈ l, nodesView a' x.index.val = nodesView a x.index.val) → Chain a' (l ++ [e])
  | [], _, _, _ => trivial
  | [x], _, hc, hf => ⟨hc.1.update hs (hf x (by simp)) hmono, trivial⟩
  | x :: y :: rest, e, hc, hf =>
    ⟨hc.1.update hs (hf x (by simp)) hmono,
      chain_update hs hmono (l := y :: rest) hc.2 (fun z hz => hf z (List.mem_cons_of_mem _ hz))⟩

theorem Entered.update {a a' : Arena} {x : Entry} (h : Entered a x) (hs : SameShape a a') : Entered a' x := by
  obtain ⟨f, t, nod, ht, hn, hk, hb⟩ := h
  obtain ⟨n', hn', he⟩ := hs.symm.nodesView_some hn
  refine ⟨f, t, n', by rw [hs.subtreeAt_eq]; exact ht, hn', ?_, hb⟩
  clear hn hn' ht
  cases nod <;> cases n' <;> simp only [erase] at he <;>
    first | rfl | (simp at hk; done) | (cases he; done)

theorem Core.update {a a' : Arena} {root : arena.node_arena.Index} {base : Nat} {c : Cursor}
    {es : List Entry} {e : Entry}
    (hc : Core a root base c) (hes : c.stack.val = es ++ [e]) (hs : SameShape a a')
    (hfix : ∀ x ∈ es, nodesView a' x.index.val = nodesView a x.index.val)
    (hmono : ∀ i n', nodesView a' i = some n' → descendable n' = true → nodesView a i = some n') :
    Core a' root base c :=
  ⟨fun x hx => (hc.entered x hx).update hs, hc.path,
    by have := hc.chain; rw [hes] at this ⊢; exact chain_update hs hmono this hfix, hc.bottom⟩

/-- Changing only leaves never makes a node need a visit. -/
theorem NonLeavesSame.back {a a' : Arena} (hn : NonLeavesSame a a') (hs : SameShape a a') {i : Nat} {n' : Node}
    (h : nodesView a' i = some n') (hl : ∀ s v k, n' ≠ .Leaf s v k) : nodesView a i = some n' := by
  obtain ⟨n, hn0, he⟩ := hs.nodesView_some h
  have hl0 : ∀ s v k, n ≠ .Leaf s v k := by
    rintro s v k rfl
    cases n' with
    | Leaf s' v' k' => exact hl s' v' k' rfl
    | _ => simp [erase] at he
  rw [hn i n hn0 hl0] at h
  rw [hn0, h]

end reth_trie_sparse.spec
