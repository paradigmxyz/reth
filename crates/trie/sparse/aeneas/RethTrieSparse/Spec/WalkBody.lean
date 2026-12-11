import RethTrieSparse.Spec.WalkStep

/-! # The hashing walk, part 6: one iteration of the outer loop -/

open Aeneas Aeneas.Std Aeneas.Std.WP Result
open EthLib.Base EthLib.Serialization.Rlp EthLib.Execution.Trie

namespace reth_trie_sparse.spec

open reth_trie_sparse
open reth_trie_sparse.abstract (ATrie)

theorem update_view_mono {a a' : Arena} {i : Nat} {n' : Node}
    (hv : nodesView a' = Function.update (nodesView a) i (some n')) (hd : descendable n' = false) :
    ∀ k m, nodesView a' k = some m → descendable m = true → nodesView a k = some m := by
  intro k m hm hdm
  by_cases hk : k = i
  · subst hk; rw [hv] at hm; simp at hm; subst hm; rw [hd] at hdm; cases hdm
  · rw [hv, Function.update_of_ne hk] at hm; exact hm

theorem any_mono {a a' : Arena} (h : ∀ k m, nodesView a' k = some m → descendable m = true → nodesView a k = some m) :
    ∀ i, (nodesView a' i).any descendable = true → (nodesView a i).any descendable = true := by
  intro i hi
  cases hm : nodesView a' i with
  | none => rw [hm] at hi; simp at hi
  | some m => rw [hm] at hi; simp at hi; rw [h i m hm hi]; simpa using hi

theorem SameShape.length {a a' : Arena} (h : SameShape a a') : a'.nodes.val.length = a.nodes.val.length := by
  have := congrArg List.length h.1; simpa using this

theorem nodesView_not_free {a : Arena} {i : Nat} {n : Node} (h : nodesView a i = some n) : isFree n = false :=
  (nodesView_some.mp h).2

theorem cursor_head_spec (c : Cursor) (e : Entry) (h : c.stack.val.getLast? = some e) :
    arena.cursor.ArenaCursor.head c = ok (some e) := by
  simp [arena.cursor.ArenaCursor.head, core.slice.Slice.last, alloc.vec.Vec.deref, h]

theorem u8_cast_usize_val (x : U8) : (UScalar.cast .Usize x).val = x.val := by
  rw [UScalar.cast_val_eq]; apply Nat.mod_eq_of_lt
  have := x.hBounds
  have : 2 ^ 32 ≤ 2 ^ UScalarTy.Usize.numBits :=
    Nat.pow_le_pow_right (by omega) (by rcases System.Platform.numBits_eq with h | h <;> simp [h])
  simp [U8.numBits] at *
  all_goals omega

theorem cursor_head_path_spec (c : Cursor) (e : Entry) (h : c.stack.val.getLast? = some e)
    (hp : e.path_len.val ≤ c.path.nibbles.length) :
    ∃ p, arena.cursor.ArenaCursor.head_path c = ok p := by
  unfold arena.cursor.ArenaCursor.head_path arena.cursor.ArenaCursor.head_entry arena.cursor.ArenaCursor.entry_path
  have h' : (alloc.vec.Vec.deref c.stack).val.getLast? = some e := by simpa [alloc.vec.Vec.deref] using h
  simp only [core.slice.Slice.last, h', bind_ok, core.option.Option.expect, Result.ofOption, lift,
    nybbles.nibbles.Nibbles.slice_unchecked, u8_cast_usize_val]
  simp [hp]

theorem subtreeAt_extBlinded {f : Nat} {a : Arena} {i : arena.node_arena.Index} {k : nybbles.nibbles.Nibbles}
    {r : RlpNode} {s : State} {t : ATrie} (hn : nodesView a i.val = some (.Extension k (.Blinded r) s))
    (ht : subtreeAt f a i = some t) : t = .ext k.nibbles (blindedTree r) := by
  obtain ⟨f', rfl⟩ := subtreeAt_pos ht
  unfold subtreeAt at ht; rw [hn] at ht; simp at ht; exact ht.symm

theorem blindedTree_ref (r : RlpNode) : (blindedTree r).ref = .ok (model.toBytes r.bytes) := by
  simp [ATrie.ref, blindedTree]; rfl

/-- encode_blinded_extension inside the walk: an uncached extension over a blinded branch gets its
reference cached. -/
theorem encode_blinded_ext_walk (a : Arena) (i : arena.node_arena.Index) (rb : alloc.vec.Vec U8)
    (new_epoch : traits.TrieNodeEpoch) (k : nybbles.nibbles.Nibbles) (r : RlpNode) (st : State)
    (hwf : Wf a) (hok : CacheOK a) (hn : nodesView a i.val = some (.Extension k (.Blinded r) st))
    (hst : ∀ c ep, st ≠ .Cached c ep) :
    ∃ a' rb' r' ep, arena.ArenaParallelSparseTrie.encode_blinded_extension a i rb new_epoch = ok (a', rb') ∧
      SameShape a a' ∧ Wf a' ∧ CacheOK a' ∧
      nodesView a' = Function.update (nodesView a) i.val (some (.Extension k (.Blinded r) (.Cached r' ep))) := by
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a i _ hn
  obtain ⟨r', buf, hRlp, href⟩ := ext_rlp_ref k r (blindedTree r) (blindedTree_ref r)
    (by have := r.length_le; have := usize_max_ge; omega)
  have hnew : ∀ ep, ∀ f t r'' ep'', subtreeAt f a i = some t →
      stateOf (.Extension k (.Blinded r) (.Cached r' ep)) = some (.Cached r'' ep'') → cachedRef t = some r''.bytes := by
    intro ep f t r'' ep'' ht hs
    rw [subtreeAt_extBlinded hn ht]
    simp only [stateOf, Option.some.injEq, arena.nodes.ArenaSparseNodeState.Cached.injEq] at hs
    obtain ⟨rfl, -⟩ := hs
    exact cachedRef_of_ref (by simp) href
  unfold arena.ArenaParallelSparseTrie.encode_blinded_extension
  cases st with
  | Cached c ep => exact absurd rfl (hst c ep)
  | Revealed =>
    obtain ⟨hwf', hview, -⟩ := hbackp (.Extension k (.Blinded r) (.Cached r' traits.TrieNodeEpoch.UNMODIFIED)) rfl hwf
    have hss := index_mut_sameShape a i hn hback (.Extension k (.Blinded r) (.Cached r' traits.TrieNodeEpoch.UNMODIFIED)) rfl
    refine ⟨_, buf, r', _, ?_, hss, hwf', hok.update hss hview (hnew _), hview⟩
    simp [hback, alloc.vec.Vec.clear, alloy_trie.nodes.rlp.RlpNode.Insts.CoreOpsDerefDerefSliceU8.deref,
      alloy_trie.nodes.extension.ExtensionNodeRef.new, hRlp]
  | Dirty =>
    obtain ⟨hwf', hview, -⟩ := hbackp (.Extension k (.Blinded r) (.Cached r' new_epoch)) rfl hwf
    have hss := index_mut_sameShape a i hn hback (.Extension k (.Blinded r) (.Cached r' new_epoch)) rfl
    refine ⟨_, buf, r', _, ?_, hss, hwf', hok.update hss hview (hnew _), hview⟩
    simp [hback, alloc.vec.Vec.clear, alloy_trie.nodes.rlp.RlpNode.Insts.CoreOpsDerefDerefSliceU8.deref,
      alloy_trie.nodes.extension.ExtensionNodeRef.new, hRlp]

theorem branch_data_mut_spec (a : Arena) (i j : arena.node_arena.Index) (nod : Node) (B : BranchData)
    (hn : nodesView a i.val = some nod) (hj : branchIdxOf nod i = some j) (hB : nodesView a j.val = some (.Branch B)) :
    ∃ back, arena.branch_data_mut a i = ok (B, back) ∧ ∀ B', Wf a →
      Wf (back B') ∧ nodesView (back B') = Function.update (nodesView a) j.val (some (.Branch B')) ∧
      (erase (.Branch B') = erase (.Branch B) → SameShape a (back B')) := by
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a j _ hB
  refine ⟨fun B' => back (.Branch B'), ?_, fun B' hwf => ?_⟩
  · simp [arena.branch_data_mut, branch_idx_spec a i nod hn, hj, core.option.Option.expect, Result.ofOption, hback,
      arena.nodes.ArenaSparseNode.branch_mut]
  · obtain ⟨h1, h2, -⟩ := hbackp (.Branch B') rfl hwf
    exact ⟨h1, h2, fun he => index_mut_sameShape a j hB hback _ he⟩

/-- A node with its state replaced (what ArenaSparseNode::state_mut writes back). -/
def withState : Node → State → Node
  | .EmptyRoot _, s => .EmptyRoot s
  | .Branch b, s => .Branch { b with state := s }
  | .Extension k c _, s => .Extension k c s
  | .Leaf _ v k, s => .Leaf s v k
  | n, _ => n

theorem node_state_mut_spec (a : Arena) (i : arena.node_arena.Index) (n : Node) (hn : nodesView a i.val = some n)
    (hk : (∃ b, n = .Branch b) ∨ (∃ k c s, n = .Extension k c s)) :
    ∃ st back, arena.node_state_mut a i = ok (st, back) ∧ ∀ s, Wf a →
      Wf (back s) ∧ nodesView (back s) = Function.update (nodesView a) i.val (some (withState n s)) ∧
      SameShape a (back s) := by
  obtain ⟨back, hback, hbackp⟩ := index_mut_spec a i _ hn
  rcases hk with ⟨b, rfl⟩ | ⟨k, c, s, rfl⟩
  · refine ⟨b.state, fun s => back (withState (.Branch b) s), ?_, fun s hwf => ?_⟩
    · simp [arena.node_state_mut, hback, arena.nodes.ArenaSparseNode.state_mut, withState]
    · obtain ⟨h1, h2, -⟩ := hbackp (withState (.Branch b) s) rfl hwf
      exact ⟨h1, h2, index_mut_sameShape a i hn hback _ rfl⟩
  · refine ⟨s, fun s' => back (withState (.Extension k c s) s'), ?_, fun s' hwf => ?_⟩
    · simp [arena.node_state_mut, hback, arena.nodes.ArenaSparseNode.state_mut, withState]
    · obtain ⟨h1, h2, -⟩ := hbackp (withState (.Extension k c s) s') rfl hwf
      exact ⟨h1, h2, index_mut_sameShape a i hn hback _ rfl⟩

theorem childReady_of {a : Arena} (hok : NodesOK a) {f : Nat} {c : arena.node_arena.Index} {t : ATrie}
    (ht : subtreeAt f a c = some t) (hc : ChildOK a c) : ChildReady a c := by
  obtain ⟨nod, hn, hcase⟩ := hc
  rcases hcase with ⟨s, v, k, rfl, -⟩ | ⟨r, ep, hm, hst⟩ | ⟨s, rn, r, ep, rfl, -, -, -, -, -⟩
  · exact .leaf hn
  · cases nod with
    | Branch b => exact .branch hn (by simpa [stateOf] using hst)
    | Extension k ch st =>
      cases ch with
      | Blinded r' => exact .extBlinded hn
      | Revealed j =>
        obtain ⟨f', rfl⟩ := subtreeAt_pos ht
        unfold subtreeAt at ht; rw [hn] at ht
        simp only at ht
        split at ht
        · rename_i b hb; exact .extRevealed hn hb
        · simp at ht
    | _ => simp at hm
  · exact .subtrie hn (((hok _ _ hn).2.2.1 s rfl).choose_spec.choose_spec.choose_spec.2.2.2.2.2)

theorem childOK_of {a : Arena} (hok : NodesOK a) {B : BranchData} {i : Nat} (hB : nodesView a i = some (.Branch B))
    (hnd : ∀ d, ¬ DescendAt a B d) {f : Nat} {ts : List ATrie} (hts : slotsTree f a B 16 0 = some ts) :
    ∀ d c, d < (setBits (maskOf B)).length → (childrenOf B)[d]? = some c → c.val < TAG → ChildOK a c := by
  intro d c hd hc hct
  obtain ⟨tc, htc, -⟩ := denotes_child hts hd hc hct
  obtain ⟨n, hn⟩ := subtreeAt_occ htc
  have hcm : c ∈ childrenOf B := List.mem_of_getElem? hc
  obtain ⟨h1, -, h3, h4, h5⟩ := hok _ _ hn
  have hnd' : descendable n = false := by
    cases h : descendable n
    · rfl
    · exact absurd ⟨hd, c, n, hc, hct, hn, h⟩ (hnd d)
  cases n with
  | EmptyRoot st => exact absurd rfl ((hok _ _ hB).2.2.2.2 B rfl |>.2 c hcm hct _ hn st)
  | Branch b =>
    refine ⟨_, hn, Or.inr (Or.inl ?_)⟩
    cases hs : b.state with
    | Cached r ep => exact ⟨r, ep, rfl, by simp [stateOf, hs]⟩
    | _ => simp [descendable, hs] at hnd'
  | Extension k ch st =>
    refine ⟨_, hn, Or.inr (Or.inl ?_)⟩
    cases st with
    | Cached r ep => exact ⟨r, ep, rfl, rfl⟩
    | _ => simp [descendable] at hnd'
  | Leaf s v k => exact ⟨_, hn, Or.inl ⟨s, v, k, rfl, h1 s v k rfl⟩⟩
  | Subtrie s =>
    obtain ⟨rn, r, ep, hrn, hrs, hre, hst, hokS, -⟩ := h3 s rfl
    exact ⟨_, hn, Or.inr (Or.inr ⟨s, rn, r, ep, rfl, hrn, hrs, hre, hst, hokS⟩)⟩
  | TakenSubtrie => exact absurd rfl h4
  | Free => have := nodesView_not_free hn; simp [isFree] at this




theorem descendable_withState_cached (n : Node) (r : RlpNode) (ep : traits.TrieNodeEpoch) :
    descendable (withState n (.Cached r ep)) = false := by
  cases n <;> rfl

theorem stateOf_withState {n : Node} (hk : (∃ b, n = .Branch b) ∨ (∃ k c s, n = .Extension k c s)) (s : State) :
    stateOf (withState n s) = some s := by
  rcases hk with ⟨b, rfl⟩ | ⟨k, c, s', rfl⟩ <;> rfl

/-! ## The outer loop's invariant and one iteration -/

/-- The state of the outer loop of encode_dirty_branches, for a walk from `root` (at path length
`base`) that started on arena `a0`. -/
def WalkInv (a0 : Arena) (root : arena.node_arena.Index) (base : Nat) (a : Arena) (c : Cursor) : Prop :=
  SameShape a0 a ∧ Wf a ∧ CacheOK a ∧ Inv a root base c ∧ c.stack.val ≠ []

/-- When the walk is done, the root is cached and every cached reference is right. -/
def WalkDone (a0 : Arena) (root : arena.node_arena.Index) (a : Arena) : Prop :=
  SameShape a0 a ∧ Wf a ∧ CacheOK a ∧ IsCached a root

theorem stack_split {c : Cursor} {e : Entry} (hl : c.stack.val.getLast? = some e) :
    ∃ es, c.stack.val = es ++ [e] := by
  rcases List.eq_nil_or_concat c.stack.val with h | ⟨es, e', h⟩
  · rw [h] at hl; simp at hl
  · rw [h] at hl; simp at hl; subst hl; exact ⟨es, by simpa using h⟩

theorem body_spec (a0 : Arena) (root : arena.node_arena.Index) (base : Nat) (new_epoch : traits.TrieNodeEpoch)
    (a : Arena) (c : Cursor) (rb : alloc.vec.Vec U8) (buf : alloc.vec.Vec RlpNode)
    (hok0 : NodesOK a0) (hinv : WalkInv a0 root base a c) :
    arena.ArenaParallelSparseTrie.encode_dirty_branches_loop0.body new_epoch a c rb buf none ⦃ r =>
      match r with
      | .done y => WalkDone a0 root y.1
      | .cont x' => (x'.2.2.2.2 = none ∧ WalkInv a0 root base x'.1 x'.2.1) ∧ descCount x'.1 < descCount a ⦄ := by
  obtain ⟨hss, hwf, hok, hinv', hne⟩ := hinv
  have hok1 := hok0.sameShape hss
  unfold arena.ArenaParallelSparseTrie.encode_dirty_branches_loop0.body
  apply spec_bind (next_spec a root base c hinv' hne)
  rintro ⟨res, c1, a1⟩ ⟨ha, hpost⟩
  simp only at ha; subst a1
  simp only [NextPost] at hpost
  simp only [uncurry_apply_pair]
  cases res with
  | Done =>
    obtain ⟨-, hq⟩ := hpost
    simp only [spec_ok]
    exact ⟨hss, hwf, hok, hq⟩
  | NonBranch =>
    obtain ⟨hnp, hc1, e, nod, hl, hn, hd, hj⟩ := hpost
    replace hc1 : Core a root base c1 := hc1.congr rfl rfl
    obtain ⟨k, r, st, rfl, hst⟩ : ∃ k r st, nod = .Extension k (.Blinded r) st ∧ ∀ c ep, st ≠ .Cached c ep := by
      cases nod with
      | Extension k ch st =>
        cases ch with
        | Blinded r => refine ⟨k, r, st, rfl, ?_⟩; rintro c ep rfl; simp [descendable] at hd
        | Revealed j => simp [branchIdxOf] at hj
      | Branch b => simp [branchIdxOf] at hj
      | _ => simp [descendable] at hd
    obtain ⟨a', rb', r', ep, hEnc, hss', hwf', hok', hview⟩ :=
      encode_blinded_ext_walk a e.index rb new_epoch k r st hwf hok hn hst
    simp only [cursor_head_spec _ e hl, core.option.Option.expect, Result.ofOption, bind_ok, hEnc,
      uncurry_apply_pair, spec_ok]
    have hmono := update_view_mono hview rfl
    obtain ⟨es, hes⟩ := stack_split hl
    have hent : ∀ x ∈ es ++ [e], Entered a x := fun x hx => hc1.entered x (by rw [hes]; exact hx)
    obtain ⟨f, t, nod', ht, -, -, -⟩ := hent e (by simp)
    have hH : HeightAt a e.index (height t) := ⟨_, _, ht, rfl⟩
    have hchain : Chain a (es ++ [e]) := by rw [← hes]; exact hc1.chain
    have hfix : ∀ x ∈ es, nodesView a' x.index.val = nodesView a x.index.val := by
      intro x hx
      have hne := chain_ne hok1 hchain hent x hx hH (fun he hhe => le_of_eq (hH.unique hhe))
      rw [hview, Function.update_of_ne (fun h => hne (UScalar.eq_of_val_eq h))]
    have hcore := hc1.update hes hss' hfix hmono
    refine ⟨⟨by simp, hss.trans hss', hwf', hok', ⟨hcore, fun e' he' => ?_⟩, by rw [hes]; simp⟩, ?_⟩
    · rw [hl] at he'; cases he'
      rw [if_pos hnp]
      exact ⟨.Extension k (.Blinded r) (.Cached r' ep), r', ep, by rw [hview]; simp, rfl⟩
    · exact descCount_lt hss'.length (any_mono hmono) e.index.val (by simp [hn, hd])
        (by rw [hview]; simp [descendable])
  | Branch =>
    obtain ⟨hnp, hc1, e, nod, j, B, hl, hn, hd, hj, hB, hnd⟩ := hpost
    replace hc1 : Core a root base c1 := hc1.congr rfl rfl
    obtain ⟨es, hes⟩ := stack_split hl
    have hent : ∀ x ∈ es ++ [e], Entered a x := fun x hx => hc1.entered x (by rw [hes]; exact hx)
    have hchain : Chain a (es ++ [e]) := by rw [← hes]; exact hc1.chain
    obtain ⟨f, t, nod', ht, hnd', -, hbound⟩ := hent e (by simp)
    rw [hn] at hnd'; cases hnd'
    obtain ⟨B', ts, hB', hts, hh⟩ := denotes_branchlike ht hn hj
    rw [hB] at hB'; cases hB'
    have hnl : ∀ s v k, nod ≠ .Leaf s v k := by rintro s v k rfl; simp [descendable] at hd
    have hchild := childOK_of hok1 hB hnd hts
    obtain ⟨it, hit, hat⟩ := iter_new_spec B.state_mask
    obtain ⟨hp, hhp⟩ := cursor_head_path_spec c1 e hl (hc1.path e (by rw [hes]; simp))
    obtain ⟨o1, ho1⟩ : ∃ o1, arena.nodes.ArenaSparseNodeState.cached_epoch B.state = ok o1 := by
      cases B.state <;> simp [arena.nodes.ArenaSparseNodeState.cached_epoch]
    simp only [cursor_head_spec _ e hl, core.option.Option.expect, Result.ofOption, bind_ok, hhp, alloc.vec.Vec.clear,
      branch_data_spec a e.index nod j B hn hj hB, hit, ho1, lift]
    apply spec_bind (children_spec a f e.index j nod B ts new_epoch it rb (alloc.vec.Vec.new _) _ hwf hok hn hnl hj hB
      hts rfl hchild hat)
    rintro ⟨a2, rb2, buf2, ep1⟩ ⟨hss2, hwf2, hok2, hnls2, ⟨hbl2, hrefs2⟩, hch2⟩
    simp only at hss2 hwf2 hok2 hnls2 hbl2 hrefs2 hch2
    have hn2 : nodesView a2 e.index.val = some nod := hnls2 _ _ hn hnl
    have hB2 : nodesView a2 j.val = some (.Branch B) := hnls2 _ _ hB (by intro s v k h; cases h)
    obtain ⟨sk, hsk, hskeq⟩ := short_key_spec nod
    simp only [uncurry_apply_pair, branch_data_spec a2 e.index nod j B hn2 hj hB2, index_spec a2 e.index nod hn2, bind_ok]
    rw [hskeq]
    have hnsub : ∀ s, nod ≠ .Subtrie s := by rintro s rfl; simp [descendable] at hd
    have hok2n : NodesOK a2 := hok0.sameShape (hss.trans hss2)
    have hlenB := ((hok1 _ _ hB).2.2.2.2 B rfl).1
    have hready : ChildrenReady a2 B := by
      refine ⟨hlenB, fun c hcm hct => ?_⟩
      obtain ⟨d, hd'⟩ := List.mem_iff_getElem?.mp hcm
      have hdl : d < (setBits (maskOf B)).length := by
        have := (List.getElem?_eq_some_iff.mp hd').1; rw [setBits_length]; omega
      obtain ⟨tc, htc, -⟩ := denotes_child hts hdl hd' hct
      exact childReady_of hok2n (by rw [hss2.subtreeAt_eq]; exact htc) (hch2 d c hdl hd' hct)
    obtain ⟨masks, hmasks⟩ := get_branch_masks_ok a2 B hready
    simp only [hmasks, bind_ok]
    refine spec_bind (Pₘ := fun _ => True) (by split <;> simp) ?_
    intro wd _
    refine spec_bind (Pₘ := fun _ => True) ?_ ?_
    · obtain ⟨m1, hm1⟩ := epoch_max_ok ep1 new_epoch
      split
      · simp [hm1]
      · simp only [arena.node_is_dirty, node_state_ref_plain a2 e.index nod hn2 hnsub, bind_ok]
        cases stateOf nod with
        | none => simp
        | some st => cases st <;> simp [hm1]
    intro ep2 _
    have hderef : alloc.vec.Vec.deref buf2 = Slice.from buf2.val buf2.property := rfl
    have hts16 := (slotsTree_get hts).1
    have hset : ∀ n < 16, (maskOf B).testBit n = true → ∃ t c, ts[n]? = some t ∧
        buf2.val[rank (maskOf B) n]? = some c ∧ t.ref = .ok (model.toBytes c.bytes) := by
      intro n hn hb
      obtain ⟨t', r', h1, h2, h3⟩ := hrefs2 (rank (maskOf B) n) (rank_lt_of_testBit hn hb)
      have : (setBits (maskOf B))[rank (maskOf B) n]! = n := by
        rw [List.getElem!_eq_getElem?_getD, setBits_get_rank hn hb]; rfl
      rw [this] at h1
      exact ⟨t', r', h1, h2, h3⟩
    have hunset : ∀ n < 16, (maskOf B).testBit n = false → ts[n]? = some .empty := by
      intro n hn hb
      have := (slotsTree_get hts).2 n hn
      rw [← this]; simp only [Nat.zero_add]; unfold slotTree; rw [if_neg (by simp [hb])]
    obtain ⟨rlp_node, rb3, hRlp, href⟩ := branch_rlp_ref B.state_mask (maskOf B) rfl buf2.val hbl2 buf2.property ts
      hts16 hset hunset
    simp only [alloy_trie.nodes.branch.BranchNodeRef.new, bind_ok, hderef, hRlp, uncurry_apply_pair]
    obtain ⟨back, hbdm, hbackp⟩ := branch_data_mut_spec a2 e.index j nod B hn2 hj hB2
    simp only [hbdm, alloy_trie.nodes.rlp.RlpNode.Insts.CoreCloneClone.clone, nybbles.nibbles.Nibbles.is_empty, bind_ok,
      uncurry_apply_pair]
    refine spec_bind (Pₘ := fun p => t.ref = .ok (model.toBytes p.2.bytes)) ?_ ?_
    · -- The reference of the head node: the branch's, or the extension's over it.
      cases nod with
      | Branch b =>
        simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
        rw [hn] at hB; cases hB
        have h0 : sk.nibbles = [] := by rw [hsk]; rfl
        simp only [h0, List.isEmpty_nil, ite_true, spec_ok]
        have : t = .branch ts := by
          unfold subtreeAt at ht; rw [hn] at ht; simp [branchTree, hts] at ht; exact ht.symm
        subst this; exact href
      | Extension k ch st =>
        cases ch with
        | Blinded r => simp [branchIdxOf] at hj
        | Revealed j' =>
          simp only [branchIdxOf, Option.some.injEq] at hj; subst hj
          have hk : k.nibbles ≠ [] := (hok1 _ _ hn).2.1 k _ st rfl
          have hsk' : sk.nibbles = k.nibbles := hsk
          obtain ⟨r2, rb6, hRlp2, href2⟩ := ext_rlp_ref sk rlp_node (.branch ts) href
            (by have := rlp_node.length_le; have := usize_max_ge; omega)
          have hne : sk.nibbles.isEmpty = false := by
            rw [hsk']; cases h : k.nibbles with
            | nil => exact absurd h hk
            | cons _ _ => rfl
          simp only [hne, Bool.false_eq_true, ite_false, alloy_trie.nodes.rlp.RlpNode.Insts.CoreOpsDerefDerefSliceU8.deref,
            alloy_trie.nodes.extension.ExtensionNodeRef.new, bind_ok, hRlp2, uncurry_apply_pair, spec_ok]
          have : t = .ext k.nibbles (.branch ts) := by
            unfold subtreeAt at ht; rw [hn] at ht; simp [hB, branchTree, hts] at ht; exact ht.symm
          subst this; rw [← hsk']; exact href2
      | _ => simp [branchIdxOf] at hj
    rintro ⟨rb4, rn1⟩ hrn1
    simp only at hrn1
    simp only [uncurry_apply_pair]
    -- The branch below the head gets its reference cached.
    let B3 : BranchData := ⟨.Cached rlp_node ep2, B.children, B.state_mask, masks⟩
    obtain ⟨hwf3, hview3, hss3f⟩ := hbackp B3 hwf2
    have hss3 : SameShape a2 (back B3) := hss3f rfl
    have htj : subtreeAt (f + 1) a j = some (.branch ts) := by
      unfold subtreeAt; rw [hB]; simp [branchTree, hts]
    have hok3 : CacheOK (back B3) := by
      refine hok2.update hss3 hview3 (fun f' t' r ep ht' hst => ?_)
      simp only [stateOf, Option.some.injEq, arena.nodes.ArenaSparseNodeState.Cached.injEq, B3] at hst
      obtain ⟨rfl, -⟩ := hst
      rw [hss2.subtreeAt_eq] at ht'
      rw [← subtreeAt_unique htj ht']
      exact cachedRef_of_ref (by simp) href
    -- Then the head itself.
    have hkind : (∃ b, nod = .Branch b) ∨ (∃ k c s, nod = .Extension k c s) := by
      cases nod with
      | Branch b => exact Or.inl ⟨b, rfl⟩
      | Extension k c s => exact Or.inr ⟨k, c, s, rfl⟩
      | _ => simp [descendable] at hd
    let nod3 : Node := if e.index.val = j.val then .Branch B3 else nod
    have hn3 : nodesView (back B3) e.index.val = some nod3 := by
      rw [hview3]
      by_cases hij : e.index.val = j.val
      · simp [nod3, hij]
      · simp [nod3, hij, Function.update_of_ne hij, hn2]
    have hkind3 : (∃ b, nod3 = .Branch b) ∨ (∃ k c s, nod3 = .Extension k c s) := by
      by_cases hij : e.index.val = j.val
      · exact Or.inl ⟨B3, by simp [nod3, hij]⟩
      · simp only [nod3, hij, ite_false]; exact hkind
    obtain ⟨st', back', hnsm, hback'⟩ := node_state_mut_spec (back B3) e.index nod3 hn3 hkind3
    have hnsm' := hnsm
    simp only [B3] at hnsm'
    simp only [hnsm', bind_ok, uncurry_apply_pair, core.option.Option.as_mut, spec_ok]
    obtain ⟨hwf4, hview4, hss4⟩ := hback' (.Cached rn1 ep2) hwf3
    have hssa : SameShape a (back' (.Cached rn1 ep2)) := hss2.trans (hss3.trans hss4)
    have hne_t : t ≠ .empty := subtreeAt_ne_empty hn (by rintro st rfl; simp [descendable] at hd) hnsub ht
    have hok4 : CacheOK (back' (.Cached rn1 ep2)) := by
      refine hok3.update hss4 hview4 (fun f' t' r ep ht' hst => ?_)
      rw [stateOf_withState hkind3, Option.some.injEq, arena.nodes.ArenaSparseNodeState.Cached.injEq] at hst
      obtain ⟨rfl, -⟩ := hst
      rw [(hss2.trans hss3).subtreeAt_eq] at ht'
      rw [← subtreeAt_unique ht ht']
      exact cachedRef_of_ref hne_t hrn1
    -- The stack below the head is untouched.
    have hH : HeightAt a e.index (height t) := ⟨_, _, ht, rfl⟩
    obtain ⟨hj', hHj, hjle⟩ := branch_height_le ht hn hj
    have hmono3 := update_view_mono hview3 (by simp [B3, descendable])
    have hmono4 := update_view_mono hview4 (descendable_withState_cached _ _ _)
    have hmono : ∀ i n', nodesView (back' (.Cached rn1 ep2)) i = some n' → descendable n' = true →
        nodesView a i = some n' := by
      intro i n' h1 h2
      refine NonLeavesSame.back hnls2 hss2 (hmono3 _ _ (hmono4 _ _ h1 h2) h2) ?_
      rintro s v k rfl; simp [descendable] at h2
    have hfix : ∀ x ∈ es, nodesView (back' (.Cached rn1 ep2)) x.index.val = nodesView a x.index.val := by
      intro x hx
      have hne1 := chain_ne hok1 hchain hent x hx hH (fun he hhe => le_of_eq (hH.unique hhe))
      have hne2 := chain_ne hok1 hchain hent x hx hHj (fun he hhe => by rw [← hH.unique hhe]; exact hjle)
      obtain ⟨-, -, ndx, -, hndx, hkx, -⟩ := hent x (by simp [hx])
      have hlx : ∀ s v k, ndx ≠ .Leaf s v k := by rintro s v k rfl; simp at hkx
      rw [hview4, Function.update_of_ne (fun h => hne1 (UScalar.eq_of_val_eq h)), hview3,
        Function.update_of_ne (fun h => hne2 (UScalar.eq_of_val_eq h)), hndx, hnls2 _ _ hndx hlx]
    have hcore := hc1.update hes hssa hfix hmono
    refine ⟨⟨by simp, hss.trans hssa, hwf4, hok4, ⟨hcore, fun e' he' => ?_⟩, by rw [hes]; simp⟩, ?_⟩
    · rw [hl] at he'; cases he'
      rw [if_pos hnp]
      exact ⟨withState nod3 (.Cached rn1 ep2), rn1, ep2, by rw [hview4]; simp, stateOf_withState hkind3 _⟩
    · exact descCount_lt hssa.length (any_mono hmono) e.index.val (by simp [hn, hd])
        (by rw [hview4]; simp [descendable_withState_cached])

end reth_trie_sparse.spec
